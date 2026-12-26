//! Integration tests for RVV 1.0 Milestone V3 Slice A: Vector Integer ALU,
//! Widening/Narrowing, Carry/Borrow, Compare, Merge/Move, Multiply/Divide/MACC,
//! and Fixed-Point Saturating/Averaging/Scaling/Clip (`src/ext/rvv/int_alu.rs`).

#[allow(dead_code)]
mod common;

use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::rvv::{CSR_VSTART, CSR_VXRM, CSR_VXSAT, VTYPE_VILL};
use ruscv_sim::ext::{rvv_extension, rvv_extension_128, CompositionRoute};
use ruscv_sim::machine::{IsaProfile, MachineConfig, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;

const WIDTH_8: u32 = 0b000;
const WIDTH_16: u32 = 0b101;
const WIDTH_32: u32 = 0b110;
const WIDTH_64: u32 = 0b111;

const OPIVV: u32 = 0b000;
const OPMVV: u32 = 0b010;
const OPIVI: u32 = 0b011;
const OPIVX: u32 = 0b100;
const OPMVX: u32 = 0b110;

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_opv(funct6: u32, vm: bool, vs2: u32, vs1_or_imm: u32, funct3: u32, vd: u32) -> u32 {
    ((funct6 & 0x3F) << 26)
        | ((vm as u32) << 25)
        | ((vs2 & 0x1F) << 20)
        | ((vs1_or_imm & 0x1F) << 15)
        | ((funct3 & 0x7) << 12)
        | ((vd & 0x1F) << 7)
        | 0x57
}

const fn enc_vle(vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    ((vm as u32) << 25) | (rs1 << 15) | ((width & 0x7) << 12) | (vd << 7) | 0x07
}

const fn enc_vse(vs3: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    ((vm as u32) << 25) | (rs1 << 15) | ((width & 0x7) << 12) | (vs3 << 7) | 0x27
}

const fn enc_vlm(vd: u32, rs1: u32) -> u32 {
    (1 << 25) | (0b01011 << 20) | (rs1 << 15) | (vd << 7) | 0x07
}

const fn enc_vsm(vs3: u32, rs1: u32) -> u32 {
    (1 << 25) | (0b01011 << 20) | (rs1 << 15) | (vs3 << 7) | 0x27
}

fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn enc_sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = imm as u32;
    ((u >> 5) & 0x7F) << 25 | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
}

fn enc_ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
}

fn enc_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn enc_auipc(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x17
}

fn enc_csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}

fn enc_csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}

fn enc_bne(rs1: u32, rs2: u32, offset: i32) -> u32 {
    let u = offset as u32;
    let b12 = (u >> 12) & 1;
    let b10_5 = (u >> 5) & 0x3F;
    let b4_1 = (u >> 1) & 0xF;
    let b11 = (u >> 11) & 1;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn enc_jal(rd: u32, offset: i32) -> u32 {
    let u = offset as u32;
    let b20 = (u >> 20) & 1;
    let b10_1 = (u >> 1) & 0x3FF;
    let b11 = (u >> 11) & 1;
    let b19_12 = (u >> 12) & 0xFF;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (rd << 7) | 0x6F
}

fn setup_core(
    words: &[u32],
    route: CompositionRoute,
    vlen: u32,
    ram_size: usize,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    {
        let mut m = ram.lock().unwrap();
        for (i, &w) in words.iter().enumerate() {
            m.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let port = || {
        Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), 0, ram_size),
        )))
    };
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port(), port());
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![rvv_extension(vlen).unwrap()],
        route,
    )
    .unwrap();
    core.set_ram_window(RAM_BASE, ram_size);
    core.reset(RAM_BASE, RAM_BASE);
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, (cur & !mstatus::VS) | mstatus::VS_INITIAL)
        .unwrap();
    (core, ram)
}

fn step_until_pc(core: &mut RiscvCore, target_pc: u64) {
    let mut turns = 0usize;
    while core.state().pc < target_pc {
        let res = core.step_transition(false);
        turns += 1;
        match res.outcome {
            StepOutcome::InstructionRetired(_) | StepOutcome::InstructionInProgress(_) => {}
            other => panic!("unexpected outcome at pc={:#x}: {other:?}", core.state().pc),
        }
        assert!(turns < 2000, "exceeded step limit");
    }
}

fn write_ram_bytes(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, bytes: &[u8]) {
    let mut m = ram.lock().unwrap();
    for (i, &b) in bytes.iter().enumerate() {
        m.write_byte(offset + i as u64, b).unwrap();
    }
}

fn read_ram_bytes(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, len: usize) -> Vec<u8> {
    let m = ram.lock().unwrap();
    (0..len)
        .map(|i| m.read_byte(offset + i as u64).unwrap())
        .collect()
}

fn read_vstart(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VSTART).unwrap()
}

fn write_vstart(core: &mut RiscvCore, val: u64) {
    core.write_csr(CSR_VSTART, val).unwrap();
}

fn read_vxsat(core: &RiscvCore) -> bool {
    core.read_csr_as_machine(CSR_VXSAT).unwrap() != 0
}

fn write_vxsat(core: &mut RiscvCore, val: bool) {
    core.write_csr(CSR_VXSAT, u64::from(val)).unwrap();
}

fn write_vxrm(core: &mut RiscvCore, val: u64) {
    core.write_csr(CSR_VXRM, val).unwrap();
}

/// Runs one instruction with `v0` (16 bytes), `vs2` (at `0x1000`), `vs1` (at `0x1100`),
/// optional pre-seeded `vd` (at `0x1200`), executes `op_instr`, and reads `vd` back from `0x1300`.
#[allow(clippy::too_many_arguments)]
fn run_vop_bytes(
    vsew: u32,
    vlmul: u32,
    vl: u64,
    vstart: u64,
    vxrm: u64,
    vxsat_init: bool,
    v0_mask: &[u8],
    vs2_reg: u32,
    vs2_bytes: &[u8],
    vs1_reg: u32,
    vs1_bytes: &[u8],
    vd_reg: u32,
    vd_init_bytes: &[u8],
    scalar_x13: u64,
    width: u32,
    op_instr: u32,
) -> (Vec<u8>, bool, u64, u64) {
    // Prepare register loads before switching to target vtype (if LMUL > 1, we load at target LMUL;
    // for mask v0 we always use vlm.v).
    let max_elems = 16u64
        / match width {
            WIDTH_8 => 1,
            WIDTH_16 => 2,
            WIDTH_32 => 4,
            _ => 8,
        };
    let mut code = Vec::new();
    // x10 = vl, x17 = max_elems (for seeding/reading full tail), x11 = 0x1000 (vs2), x12 = 0x1100 (vs1),
    // x13 = scalar, x14 = 0x1200 (vd_init), x15 = 0x1300 (vd_out), x16 = 0x1400 (v0)
    code.push(enc_vsetvli(0, 17, vtype_bits(false, false, vsew, vlmul))); // load full register(s)
    code.push(enc_vlm(0, 16));
    code.push(enc_vle(vs2_reg, 11, width, true));
    if vs1_reg != vs2_reg && vs1_reg != 0 {
        code.push(enc_vle(vs1_reg, 12, width, true));
    }
    if vd_reg != vs2_reg && vd_reg != vs1_reg && vd_reg != 0 {
        code.push(enc_vle(vd_reg, 14, width, true));
    }
    code.push(enc_vsetvli(0, 10, vtype_bits(false, false, vsew, vlmul))); // set target vl
    let op_pc_offset = (code.len() * 4) as u64;
    code.push(op_instr);
    let after_op_pc_offset = (code.len() * 4) as u64;
    code.push(enc_vsetvli(0, 17, vtype_bits(false, false, vsew, vlmul))); // read back full register(s)
    code.push(enc_vse(vd_reg, 15, width, true));
    let end_pc_offset = (code.len() * 4) as u64;

    let (mut core, ram) = setup_core(&code, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1400, v0_mask);
    write_ram_bytes(&ram, 0x1000, vs2_bytes);
    write_ram_bytes(&ram, 0x1100, vs1_bytes);
    write_ram_bytes(&ram, 0x1200, vd_init_bytes);

    core.state_mut().regs[10] = vl;
    core.state_mut().regs[17] = max_elems * if vlmul <= 3 { 1 << vlmul } else { 1 };
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = scalar_x13;
    core.state_mut().regs[14] = RAM_BASE + 0x1200;
    core.state_mut().regs[15] = RAM_BASE + 0x1300;
    core.state_mut().regs[16] = RAM_BASE + 0x1400;

    step_until_pc(&mut core, RAM_BASE + op_pc_offset);
    write_vxrm(&mut core, vxrm);
    write_vxsat(&mut core, vxsat_init);
    write_vstart(&mut core, vstart);
    // Reset mstatus.VS to Initial before executing op_instr to test vs_status_changed!
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, (cur & !mstatus::VS) | mstatus::VS_INITIAL)
        .unwrap();

    step_until_pc(&mut core, RAM_BASE + after_op_pc_offset);
    let sat_after = read_vxsat(&core);
    let vstart_after = read_vstart(&core);
    let vs_after = core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS;
    assert_eq!(vstart_after, 0, "op must clear vstart to 0");
    assert_eq!(
        vs_after,
        mstatus::VS_DIRTY,
        "op must mark mstatus.VS = Dirty"
    );

    step_until_pc(&mut core, RAM_BASE + end_pc_offset);
    let out = read_ram_bytes(&ram, 0x1300, vd_init_bytes.len());
    (out, sat_after, vstart_after, vs_after)
}

#[test]
fn single_width_alu_shifts_merge_and_mv_across_widths() {
    // Test SEW=8, LMUL=1 (16 elements), vl=12, vstart=2, masked/unmasked.
    // v2 = [0..16], v4 = [10, 20, ...]
    let vs2: Vec<u8> = (0..16u8).collect();
    let vs1: Vec<u8> = (0..16u8)
        .map(|i| i.wrapping_mul(3).wrapping_add(1))
        .collect();
    let vd_init = vec![0xAAu8; 16];
    let mask = [0b1010_0101u8, 0b0000_1111u8]; // bits 0,2,5,7, 8,9,10,11

    // vadd.vv v6, v2, v4, v0.t (funct6=0x00, vm=0, OPIVV) at vl=12, vstart=2
    let (out, sat, _, _) = run_vop_bytes(
        0,
        0,
        12,
        2,
        0,
        false,
        &mask,
        2,
        &vs2,
        4,
        &vs1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x00, false, 2, 4, OPIVV, 6),
    );
    assert!(!sat);
    for i in 0..16 {
        let active = (2..12).contains(&i) && (((mask[i / 8] >> (i % 8)) & 1) != 0);
        let expected = if active {
            vs2[i].wrapping_add(vs1[i])
        } else {
            0xAA
        };
        assert_eq!(out[i], expected, "vadd.vv mismatch at {i}");
    }

    // vrsub.vi v6, v2, -5 (imm = 0b11011 = 27 -> -5), unmasked, vl=16, vstart=0
    let (out, _, _, _) = run_vop_bytes(
        0,
        0,
        16,
        0,
        0,
        false,
        &mask,
        2,
        &vs2,
        4,
        &vs1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x03, true, 2, 27, OPIVI, 6),
    );
    for i in 0..16 {
        assert_eq!(out[i], (-5i8 as u8).wrapping_sub(vs2[i]));
    }

    // vsub.vx, vrsub.vx, vminu.vv, vmin.vv, vmaxu.vv, vmax.vv, vand/vor/vxor
    let s2 = [
        0x80u8, 0x7F, 0x00, 0xFF, 5, 10, 200, 250, 1, 2, 3, 4, 5, 6, 7, 8,
    ];
    let s1 = [
        0x7Fu8, 0x80, 0xFF, 0x00, 10, 5, 250, 200, 1, 2, 3, 4, 5, 6, 7, 8,
    ];
    // vmin.vv (signed: min(-128, 127) = -128 = 0x80)
    let (out_min, _, _, _) = run_vop_bytes(
        0,
        0,
        8,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &s2,
        4,
        &s1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x05, true, 2, 4, OPIVV, 6),
    );
    assert_eq!(&out_min[..4], &[0x80, 0x80, 0xFF, 0xFF]);
    // vminu.vv (unsigned: min(0x80, 0x7F) = 0x7F)
    let (out_minu, _, _, _) = run_vop_bytes(
        0,
        0,
        8,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &s2,
        4,
        &s1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x04, true, 2, 4, OPIVV, 6),
    );
    assert_eq!(&out_minu[..4], &[0x7F, 0x7F, 0x00, 0x00]);
    // vmax.vx with scalar = 0xFFFF_FFFF_FFFF_FFFE (-2 as i8)
    let (out_max, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &s2,
        4,
        &s1,
        6,
        &vd_init,
        0xFFFF_FFFF_FFFF_FFFE,
        WIDTH_8,
        enc_opv(0x07, true, 2, 13, OPIVX, 6),
    );
    assert_eq!(&out_max[..4], &[0xFE, 0x7F, 0x00, 0xFF]);
    // vmaxu.vx with scalar = 0x7E
    let (out_maxu, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &s2,
        4,
        &s1,
        6,
        &vd_init,
        0x7E,
        WIDTH_8,
        enc_opv(0x06, true, 2, 13, OPIVX, 6),
    );
    assert_eq!(&out_maxu[..4], &[0x80, 0x7F, 0x7E, 0xFF]);

    // Shift amount masking to lg2(SEW) bits: at SEW=8, imm=0x13 (19) -> 19 & 7 = 3!
    let sh_in = [0x81u8; 16];
    let (out_sll, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &sh_in,
        4,
        &s1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x25, true, 2, 19, OPIVI, 6),
    );
    assert_eq!(&out_sll[..4], &[0x81u8.wrapping_shl(3); 4]);
    let (out_srl, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &sh_in,
        4,
        &s1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x28, true, 2, 19, OPIVI, 6),
    );
    assert_eq!(&out_srl[..4], &[0x81u8 >> 3; 4]);
    let (out_sra, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &[0xFF; 2],
        2,
        &sh_in,
        4,
        &s1,
        6,
        &vd_init,
        0,
        WIDTH_8,
        enc_opv(0x29, true, 2, 19, OPIVI, 6),
    );
    assert_eq!(&out_sra[..4], &[((0x81u8 as i8) >> 3) as u8; 4]);

    // vmerge.vxm (vm=0): writes BOTH mask=1 (scalar) AND mask=0 (vs2) for i in vstart..vl!
    let (out_merge, _, _, _) = run_vop_bytes(
        0,
        0,
        8,
        1,
        0,
        false,
        &[0b0101_0101, 0],
        2,
        &vs2,
        4,
        &vs1,
        6,
        &vd_init,
        0x55,
        WIDTH_8,
        enc_opv(0x17, false, 2, 13, OPIVX, 6),
    );
    assert_eq!(out_merge[0], 0xAA); // i < vstart untouched
    for i in 1..8 {
        let m = ((0b0101_0101u8 >> i) & 1) != 0;
        assert_eq!(out_merge[i], if m { 0x55 } else { vs2[i] });
    }
    assert_eq!(out_merge[8], 0xAA); // tail untouched

    // vmv.v.i (vm=1, vs2=0) with vd=0 (legal!) and negative imm (-3 = 29)
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)), // SEW=64, LMUL=1
        enc_opv(0x17, true, 0, 29, OPIVI, 0),               // vmv.v.i v0, -3
        enc_vse(0, 11, WIDTH_64, true),
    ];
    let (mut core, ram) = setup_core(&code, CompositionRoute::Bounded, 128, 0x4000);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    step_until_pc(&mut core, RAM_BASE + 12);
    let bytes = read_ram_bytes(&ram, 0x1000, 16);
    assert_eq!(
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        (-3i64) as u64
    );
    assert_eq!(
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        (-3i64) as u64
    );
}

#[test]
fn carry_borrow_and_compares_including_vd_eq_v0_and_overlap() {
    // 1. vmadc.vvm + vadc.vvm + vmadc.vv (vm=1) + vmsbc.vvm + vsbc.vvm + vmsbc.vx (vm=1)
    // At SEW=64, LMUL=1 (2 elements), v0 carry-in bits = [1, 0] -> byte 0 = 0b01.
    let mut a_bytes = Vec::new();
    a_bytes.extend_from_slice(&u64::MAX.to_le_bytes());
    a_bytes.extend_from_slice(&10u64.to_le_bytes());
    let mut b_bytes = Vec::new();
    b_bytes.extend_from_slice(&0u64.to_le_bytes());
    b_bytes.extend_from_slice(&20u64.to_le_bytes());

    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)), // SEW=64, LMUL=1, vl=2
        enc_vlm(0, 11),                                     // v0 = mask [1, 0]
        enc_vle(2, 12, WIDTH_64, true),                     // v2 = a
        enc_vle(4, 13, WIDTH_64, true),                     // v4 = b
        // vadc.vvm v6, v2, v4, v0 -> elem0: MAX + 0 + 1 = 0, elem1: 10 + 20 + 0 = 30
        enc_opv(0x10, false, 2, 4, OPIVV, 6),
        // vmadc.vvm v0, v2, v4, v0 (vd == 0, vm == 0!) -> elem0 carry=1, elem1 carry=0
        enc_opv(0x11, false, 2, 4, OPIVV, 0),
        // vmadc.vv v8, v2, v4 (vm == 1, no carry-in) -> elem0: MAX+0 carry=0, elem1: carry=0
        enc_opv(0x11, true, 2, 4, OPIVV, 8),
        enc_vse(6, 14, WIDTH_64, true),
        enc_vsm(0, 15),
        enc_vsm(8, 16),
    ];
    let (mut core, ram) = setup_core(&code, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &[0b01u8; 1]);
    write_ram_bytes(&ram, 0x1100, &a_bytes);
    write_ram_bytes(&ram, 0x1200, &b_bytes);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    core.state_mut().regs[14] = RAM_BASE + 0x1300;
    core.state_mut().regs[15] = RAM_BASE + 0x1400;
    core.state_mut().regs[16] = RAM_BASE + 0x1500;
    step_until_pc(&mut core, RAM_BASE + (code.len() as u64) * 4);
    let sum = read_ram_bytes(&ram, 0x1300, 16);
    assert_eq!(u64::from_le_bytes(sum[0..8].try_into().unwrap()), 0);
    assert_eq!(u64::from_le_bytes(sum[8..16].try_into().unwrap()), 30);
    assert_eq!(read_ram_bytes(&ram, 0x1400, 1)[0] & 0b11, 0b01);
    assert_eq!(read_ram_bytes(&ram, 0x1500, 1)[0] & 0b11, 0b00);

    // 2. Borrow: vsbc.vvm + vmsbc.vvm + vmsbc.vx (vm=1)
    // a = [5, 5], b = [5, 6], borrow_in = [1, 0] -> diff = [MAX, MAX], borrow_out = [1, 1]
    let mut ba = Vec::new();
    ba.extend_from_slice(&5u64.to_le_bytes());
    ba.extend_from_slice(&5u64.to_le_bytes());
    let mut bb = Vec::new();
    bb.extend_from_slice(&5u64.to_le_bytes());
    bb.extend_from_slice(&6u64.to_le_bytes());
    let code2 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)),
        enc_vlm(0, 11),
        enc_vle(2, 12, WIDTH_64, true),
        enc_vle(4, 13, WIDTH_64, true),
        enc_opv(0x12, false, 2, 4, OPIVV, 6), // vsbc.vvm v6, v2, v4, v0
        enc_opv(0x13, false, 2, 4, OPIVV, 8), // vmsbc.vvm v8, v2, v4, v0
        enc_opv(0x13, true, 2, 14, OPIVX, 9), // vmsbc.vx v9, v2, x14 (x14=6 -> 5 < 6 -> [1, 1])
        enc_vse(6, 15, WIDTH_64, true),
        enc_vsm(8, 16),
        enc_vsm(9, 17),
    ];
    let (mut core, ram) = setup_core(&code2, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &[0b01u8; 1]);
    write_ram_bytes(&ram, 0x1100, &ba);
    write_ram_bytes(&ram, 0x1200, &bb);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    core.state_mut().regs[14] = 6;
    core.state_mut().regs[15] = RAM_BASE + 0x1300;
    core.state_mut().regs[16] = RAM_BASE + 0x1400;
    core.state_mut().regs[17] = RAM_BASE + 0x1500;
    step_until_pc(&mut core, RAM_BASE + (code2.len() as u64) * 4);
    let diff = read_ram_bytes(&ram, 0x1300, 16);
    assert_eq!(u64::from_le_bytes(diff[0..8].try_into().unwrap()), u64::MAX);
    assert_eq!(
        u64::from_le_bytes(diff[8..16].try_into().unwrap()),
        u64::MAX
    );
    assert_eq!(read_ram_bytes(&ram, 0x1400, 1)[0] & 0b11, 0b11);
    assert_eq!(read_ram_bytes(&ram, 0x1500, 1)[0] & 0b11, 0b11);

    // 3. Compares (vmseq, vmsne, vmsltu, vmslt, vmsleu, vmsle, vmsgtu, vmsgt) + masked vd=v0
    // SEW=8, LMUL=1, vl=6: vs2 = [-2 (0xFE), 0, 5, -1 (0xFF), 127, -128 (0x80)]
    let cmp_vs2 = [0xFEu8, 0, 5, 0xFF, 127, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let cmp_vs1 = [0xFEu8, 1, 5, 0x00, 0x80, 127, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let vd_mask_init = [0xAAu8; 16];
    let v0_init = [0b0011_1111u8; 16]; // all 6 active

    // vmslt.vv (signed): [-2<-2(0), 0<1(1), 5<5(0), -1<0(1), 127<-128(0), -128<127(1)] -> 0b10_1010 = 0x2A
    let (out_slt, _, _, _) = run_vop_bytes(
        0,
        0,
        6,
        0,
        0,
        false,
        &v0_init,
        2,
        &cmp_vs2,
        4,
        &cmp_vs1,
        6,
        &vd_mask_init,
        0,
        WIDTH_8,
        enc_opv(0x1B, true, 2, 4, OPIVV, 6),
    );
    // Tail bits 6..7 in byte 0 remain from vd_init (0xAA -> bits 6..7 are 10)
    assert_eq!(out_slt[0], (0xAA & !0x3F) | 0b10_1010);

    // vmsltu.vv (unsigned): [FE<FE(0), 0<1(1), 5<5(0), FF<0(0), 7F<80(1), 80<7F(0)] -> 0b01_0010 = 0x12
    let (out_sltu, _, _, _) = run_vop_bytes(
        0,
        0,
        6,
        0,
        0,
        false,
        &v0_init,
        2,
        &cmp_vs2,
        4,
        &cmp_vs1,
        6,
        &vd_mask_init,
        0,
        WIDTH_8,
        enc_opv(0x1A, true, 2, 4, OPIVV, 6),
    );
    assert_eq!(out_sltu[0] & 0x3F, 0b01_0010);

    // vmsgtu.vi with imm = -2 (30 -> sext to 0xFE): unsigned > 0xFE -> only 0xFF (bit 3) -> 0b00_1000
    let (out_gtu_vi, _, _, _) = run_vop_bytes(
        0,
        0,
        6,
        0,
        0,
        false,
        &v0_init,
        2,
        &cmp_vs2,
        4,
        &cmp_vs1,
        6,
        &vd_mask_init,
        0,
        WIDTH_8,
        enc_opv(0x1E, true, 2, 30, OPIVI, 6),
    );
    assert_eq!(out_gtu_vi[0] & 0x3F, 0b00_1000);

    // Masked vmseq.vi v0, v2, -1, v0.t (vd == 0, vm == 0! legal for mask-producing ops)
    // v0 starts as 0b1010_1111 (bits 0..3 and 5 enabled; bit 4 disabled; bits 6..7 tail).
    // cmp_vs2 == 0xFF (-1) only at bit 3 -> bit 3 becomes 1, bits 0..2 and 5 become 0, bit 4 & tail stay!
    let code3 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 0)),
        enc_vlm(0, 11),
        enc_vle(2, 12, WIDTH_8, true),
        enc_opv(0x18, false, 2, 31, OPIVI, 0), // vmseq.vi v0, v2, -1, v0.t
        enc_vsm(0, 13),
    ];
    let (mut core, ram) = setup_core(&code3, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &[0b1010_1111u8]);
    write_ram_bytes(&ram, 0x1100, &cmp_vs2);
    core.state_mut().regs[10] = 6;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    step_until_pc(&mut core, RAM_BASE + (code3.len() as u64) * 4);
    assert_eq!(read_ram_bytes(&ram, 0x1200, 1)[0], 0b1000_1000);
}

#[test]
fn mul_div_rem_and_macc_variants() {
    // SEW=8: test vdivu, vdiv (incl. div-by-0 and -128/-1), vremu, vrem, vmulh, vmulhu, vmulhsu
    let a = [0x80u8, 0x80, 0xFE, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let b = [0xFFu8, 0x00, 0x03, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let init = [0u8; 16];
    let m = [0xFFu8; 2];

    // vdiv.vv: (-128/-1 -> -128=0x80), (-128/0 -> -1=0xFF), (-2/3 -> 0), (16/0 -> -1=0xFF)
    let (out_div, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x21, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(&out_div[..4], &[0x80, 0xFF, 0, 0xFF]);

    // vrem.vv: (-128%-1 -> 0), (-128%0 -> -128=0x80), (-2%3 -> -2=0xFE), (16%0 -> 16)
    let (out_rem, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x23, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(&out_rem[..4], &[0, 0x80, 0xFE, 16]);

    // vdivu.vv: (128/255 -> 0), (128/0 -> 0xFF), (254/3 -> 84), (16/0 -> 0xFF)
    let (out_divu, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x20, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(&out_divu[..4], &[0, 0xFF, 84, 0xFF]);

    // vremu.vv: (128%255 -> 128), (128%0 -> 128), (254%3 -> 2), (16%0 -> 16)
    let (out_remu, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x22, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(&out_remu[..4], &[128, 128, 2, 16]);

    // vmulhsu.vv: vs2 (signed) * vs1 (unsigned) >> 8
    // elem0: (-128 * 255) >> 8 = -32640 >> 8 = -128 (0x80)
    // elem2: (-2 * 3) >> 8 = -6 >> 8 = -1 (0xFF)
    let (out_mulhsu, _, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x26, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(&out_mulhsu[..4], &[0x80, 0, 0xFF, 0]);

    // vmadd vs vmacc vs vnmsub vs vnmsac at SEW=32:
    // vs2 = [10, 20], vs1 = [3, 4], vd_init = [5, 6]
    let vs2_32 = [10u32.to_le_bytes(), 20u32.to_le_bytes()].concat();
    let vs1_32 = [3u32.to_le_bytes(), 4u32.to_le_bytes()].concat();
    let vd_32 = [5u32.to_le_bytes(), 6u32.to_le_bytes()].concat();
    let mut padded_vs2 = vs2_32.clone();
    padded_vs2.resize(16, 0);
    let mut padded_vs1 = vs1_32.clone();
    padded_vs1.resize(16, 0);
    let mut padded_vd = vd_32.clone();
    padded_vd.resize(16, 0);

    // vmacc.vv: (vs1 * vs2) + vd = [3*10+5=35, 4*20+6=86]
    let (o_macc, _, _, _) = run_vop_bytes(
        2,
        0,
        2,
        0,
        0,
        false,
        &m,
        2,
        &padded_vs2,
        4,
        &padded_vs1,
        6,
        &padded_vd,
        0,
        WIDTH_32,
        enc_opv(0x2D, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(u32::from_le_bytes(o_macc[0..4].try_into().unwrap()), 35);
    assert_eq!(u32::from_le_bytes(o_macc[4..8].try_into().unwrap()), 86);

    // vnmsac.vv: -(vs1 * vs2) + vd = [5 - 30 = -25, 6 - 80 = -74]
    let (o_nmsac, _, _, _) = run_vop_bytes(
        2,
        0,
        2,
        0,
        0,
        false,
        &m,
        2,
        &padded_vs2,
        4,
        &padded_vs1,
        6,
        &padded_vd,
        0,
        WIDTH_32,
        enc_opv(0x2F, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(
        u32::from_le_bytes(o_nmsac[0..4].try_into().unwrap()) as i32,
        -25
    );
    assert_eq!(
        u32::from_le_bytes(o_nmsac[4..8].try_into().unwrap()) as i32,
        -74
    );

    // vmadd.vv: (vs1 * vd) + vs2 = [3*5+10=25, 4*6+20=44]
    let (o_madd, _, _, _) = run_vop_bytes(
        2,
        0,
        2,
        0,
        0,
        false,
        &m,
        2,
        &padded_vs2,
        4,
        &padded_vs1,
        6,
        &padded_vd,
        0,
        WIDTH_32,
        enc_opv(0x29, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(u32::from_le_bytes(o_madd[0..4].try_into().unwrap()), 25);
    assert_eq!(u32::from_le_bytes(o_madd[4..8].try_into().unwrap()), 44);

    // vnmsub.vv: -(vs1 * vd) + vs2 = [10 - 15 = -5, 20 - 24 = -4]
    let (o_nmsub, _, _, _) = run_vop_bytes(
        2,
        0,
        2,
        0,
        0,
        false,
        &m,
        2,
        &padded_vs2,
        4,
        &padded_vs1,
        6,
        &padded_vd,
        0,
        WIDTH_32,
        enc_opv(0x2B, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(
        u32::from_le_bytes(o_nmsub[0..4].try_into().unwrap()) as i32,
        -5
    );
    assert_eq!(
        u32::from_le_bytes(o_nmsub[4..8].try_into().unwrap()) as i32,
        -4
    );
}

#[test]
fn widening_and_integer_extensions() {
    // SEW=16, LMUL=1 -> widening destination LMUL=2 (SEW=32, 8 elements across 2 registers)
    // Test vwaddu.vv, vwadd.wv, vwmulsu.vx, vwmaccus.vx, vwmaccsu.vx
    let s2_16: Vec<u8> = [0xFFF0u16, 100, 0x8000, 3, 4, 5, 6, 7]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let s1_16: Vec<u8> = [20u16, 0xFFFF, 2, 3, 4, 5, 6, 7]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let vd_32_init: Vec<u8> = [1000u32; 8].iter().flat_map(|x| x.to_le_bytes()).collect();

    // Note: for widening, vd=v8..v9 (SEW=32, LMUL=2) so we need a custom small harness.
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=8
        enc_vle(2, 11, WIDTH_16, true),
        enc_vle(4, 12, WIDTH_16, true),
        // vwaddu.vv v8, v2, v4
        enc_opv(0x30, true, 2, 4, OPMVV, 8),
        // vwmulsu.vx v10, v2, x13 (vs2 signed * x13 unsigned): x13 = 0x8000 (32768u)
        enc_opv(0x3A, true, 2, 13, OPMVX, 10),
        // Switch to SEW=32, LMUL=2 to seed v12..v13, then back to SEW=16, LMUL=1 for vwmaccus.vx
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vle(12, 14, WIDTH_32, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)),
        // vwmaccus.vx v12, x13, v2 -> v12[i] += unsigned(x13) * signed(v2[i])
        enc_opv(0x3E, true, 2, 13, OPMVX, 12),
        // vwmaccsu.vx v14, x15, v2 -> first copy v12 -> wait: seed v14 via SEW=32, LMUL=2
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vle(14, 14, WIDTH_32, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)),
        // vwmaccsu.vx v14, x15 (=-2), v2 -> v14[i] += signed(-2) * unsigned(v2[i])
        enc_opv(0x3F, true, 2, 15, OPMVX, 14),
        // Store wide results at SEW=32, LMUL=2
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vse(8, 16, WIDTH_32, true),
        enc_vse(10, 17, WIDTH_32, true),
        enc_vse(12, 18, WIDTH_32, true),
        enc_vse(14, 19, WIDTH_32, true),
    ];
    let (mut core, ram) = setup_core(&code, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &s2_16);
    write_ram_bytes(&ram, 0x1100, &s1_16);
    write_ram_bytes(&ram, 0x1200, &vd_32_init);
    core.state_mut().regs[10] = 8;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = 0x8000;
    core.state_mut().regs[14] = RAM_BASE + 0x1200;
    core.state_mut().regs[15] = (-2i64) as u64;
    core.state_mut().regs[16] = RAM_BASE + 0x1300;
    core.state_mut().regs[17] = RAM_BASE + 0x1400;
    core.state_mut().regs[18] = RAM_BASE + 0x1500;
    core.state_mut().regs[19] = RAM_BASE + 0x1600;
    step_until_pc(&mut core, RAM_BASE + (code.len() as u64) * 4);

    let w_addu = read_ram_bytes(&ram, 0x1300, 32);
    assert_eq!(
        u32::from_le_bytes(w_addu[0..4].try_into().unwrap()),
        0xFFF0 + 20
    );
    assert_eq!(
        u32::from_le_bytes(w_addu[4..8].try_into().unwrap()),
        100 + 0xFFFF
    );

    let w_mulsu = read_ram_bytes(&ram, 0x1400, 32);
    // elem0: (-16i32) * (32768u32) = -524288
    assert_eq!(
        u32::from_le_bytes(w_mulsu[0..4].try_into().unwrap()) as i32,
        -16 * 0x8000
    );

    let w_maccus = read_ram_bytes(&ram, 0x1500, 32);
    // elem0: 1000 + 32768 * (-16) = 1000 - 524288 = -523288
    assert_eq!(
        u32::from_le_bytes(w_maccus[0..4].try_into().unwrap()) as i32,
        1000 - 16 * 0x8000
    );

    let w_maccsu = read_ram_bytes(&ram, 0x1600, 32);
    // elem0: 1000 + (-2) * 0xFFF0 = 1000 - 131040 = -130040
    assert_eq!(
        u32::from_le_bytes(w_maccsu[0..4].try_into().unwrap()) as i32,
        1000 - 2 * 0xFFF0
    );

    // Widening legal overlap: LMUL=1, vd=v8..v9, vs2=v9 (highest part of vd!)
    let code_ov = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=8
        enc_vle(9, 11, WIDTH_16, true),
        enc_vle(4, 12, WIDTH_16, true),
        enc_opv(0x31, true, 9, 4, OPMVV, 8), // vwadd.vv v8, v9, v4
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vse(8, 13, WIDTH_32, true),
    ];
    let (mut core, ram) = setup_core(&code_ov, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &s2_16);
    write_ram_bytes(&ram, 0x1100, &s1_16);
    core.state_mut().regs[10] = 8;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    step_until_pc(&mut core, RAM_BASE + (code_ov.len() as u64) * 4);
    let ov_out = read_ram_bytes(&ram, 0x1200, 32);
    assert_eq!(
        u32::from_le_bytes(ov_out[0..4].try_into().unwrap()) as i32,
        -16 + 20
    );
    assert_eq!(
        u32::from_le_bytes(ov_out[4..8].try_into().unwrap()) as i32,
        100 - 1
    );

    // Integer extensions: vzext.vf8 (vs1=2), vsext.vf8 (vs1=3), vzext.vf4 (4), vsext.vf4 (5), vzext.vf2 (6), vsext.vf2 (7)
    // At SEW=64, LMUL=1 (vl=2): vf8 reads 8-bit elements from vs2!
    let ext_src = [0x81u8, 0x7Fu8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let code_ext = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)), // SEW=64, LMUL=1, vl=2
        enc_vle(2, 11, WIDTH_8, true), // note: loads 2 bytes into v2 under SEW=8? Wait: load at SEW=8 first!
    ];
    let _ = code_ext;
    let code_ext2 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 0)), // SEW=8, vl=2
        enc_vle(2, 11, WIDTH_8, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)), // SEW=64, LMUL=1, vl=2
        enc_opv(0x12, true, 2, 2, OPMVV, 4),                // vzext.vf8 v4, v2
        enc_opv(0x12, true, 2, 3, OPMVV, 6),                // vsext.vf8 v6, v2
        enc_vse(4, 12, WIDTH_64, true),
        enc_vse(6, 13, WIDTH_64, true),
    ];
    let (mut core, ram) = setup_core(&code_ext2, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &ext_src);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    step_until_pc(&mut core, RAM_BASE + (code_ext2.len() as u64) * 4);
    let z_out = read_ram_bytes(&ram, 0x1100, 16);
    let s_out = read_ram_bytes(&ram, 0x1200, 16);
    assert_eq!(u64::from_le_bytes(z_out[0..8].try_into().unwrap()), 0x81);
    assert_eq!(u64::from_le_bytes(z_out[8..16].try_into().unwrap()), 0x7F);
    assert_eq!(
        u64::from_le_bytes(s_out[0..8].try_into().unwrap()) as i64,
        -127
    );
    assert_eq!(u64::from_le_bytes(s_out[8..16].try_into().unwrap()), 0x7F);
}

#[test]
fn fixed_point_all_vxrm_modes_sticky_vxsat_and_narrowing() {
    let m = [0xFFu8; 2];
    let init = [0u8; 16];

    // 1. vsaddu / vsadd / vssubu / vssub + sticky vxsat + masked-out non-saturation
    let a = [250u8, 120, 10, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let b = [10u8, 10, 20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    // vsaddu.vv: elem0 saturates to 255 -> sat=true
    let (out, sat, _, _) = run_vop_bytes(
        0,
        0,
        2,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x20, true, 2, 4, OPIVV, 6),
    );
    assert!(sat);
    assert_eq!(&out[..2], &[255, 130]);

    // Masked-out saturation: mask bit 0 = 0, bit 1 = 1 -> elem 0 skipped -> sat stays false!
    let (out_m, sat_m, _, _) = run_vop_bytes(
        0,
        0,
        2,
        0,
        0,
        false,
        &[0b10, 0],
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x20, false, 2, 4, OPIVV, 6),
    );
    assert!(!sat_m, "masked-off element must NOT set vxsat");
    assert_eq!(&out_m[..2], &[0, 130]);

    // Sticky vxsat: initialized true, no element saturates -> stays true!
    let (_, sat_sticky, _, _) = run_vop_bytes(
        0,
        0,
        1,
        1,
        0,
        true,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x20, true, 2, 4, OPIVV, 6),
    );
    assert!(sat_sticky, "vxsat must remain sticky when vstart >= vl");

    // vsadd.vv: -6 + 10 = 4, 120 + 10 = 127 (sat), 10 + 20 = 30, -128 + 1 = -127 (0x81)
    let (out_s, sat_s, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x21, true, 2, 4, OPIVV, 6),
    );
    assert!(sat_s);
    assert_eq!(&out_s[..4], &[4, 127, 30, 0x81]);

    // vssubu.vv: 10 - 20 -> saturates to 0
    let (out_su, sat_su, _, _) = run_vop_bytes(
        0,
        0,
        3,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x22, true, 2, 4, OPIVV, 6),
    );
    assert!(sat_su);
    assert_eq!(&out_su[..3], &[240, 110, 0]);

    // vssub.vv: -128 (0x80) - 1 -> saturates to -128 (0x80)
    let (out_ss, sat_ss, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a,
        4,
        &b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x23, true, 2, 4, OPIVV, 6),
    );
    assert!(sat_ss);
    assert_eq!(out_ss[3], 0x80);

    // 2. vaaddu / vaadd / vasubu / vasub across all 4 vxrm modes!
    // vaaddu: (0 + 1) / 2 = 0.5, (1 + 2) / 2 = 1.5, (0 + 2) / 2 = 1.0, (255 + 255) / 2 = 255
    let va_a = [0u8, 1, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let va_b = [1u8, 2, 2, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let expected_vaaddu: [[u8; 4]; 4] = [
        [1, 2, 1, 255], // 0: RNU (+0.5 rounds up -> 0.5->1, 1.5->2)
        [0, 2, 1, 255], // 1: RNE (0.5->0 even, 1.5->2 even)
        [0, 1, 1, 255], // 2: RDN (truncate)
        [1, 1, 1, 255], // 3: ROD (0.5->1 odd, 1.5->1 odd)
    ];
    for (vxrm, exp) in expected_vaaddu.iter().enumerate() {
        let (o, s, _, _) = run_vop_bytes(
            0,
            0,
            4,
            0,
            vxrm as u64,
            false,
            &m,
            2,
            &va_a,
            4,
            &va_b,
            6,
            &init,
            0,
            WIDTH_8,
            enc_opv(0x08, true, 2, 4, OPMVV, 6),
        );
        assert!(!s, "vaaddu must never set vxsat");
        assert_eq!(&o[..4], exp, "vaaddu mismatch for vxrm={vxrm}");
    }

    // vasubu: 0 - 1 = -1 -> (-1)/2 = -0.5: RNU->0, RNE->0, RDN->0xFF (-1), ROD->0xFF (-1)
    let expected_vasubu = [0u8, 0u8, 0xFFu8, 0xFFu8];
    for (vxrm, &exp) in expected_vasubu.iter().enumerate() {
        let (o, s, _, _) = run_vop_bytes(
            0,
            0,
            1,
            0,
            vxrm as u64,
            false,
            &m,
            2,
            &va_a,
            4,
            &va_b,
            6,
            &init,
            0,
            WIDTH_8,
            enc_opv(0x0A, true, 2, 4, OPMVV, 6),
        );
        assert!(!s);
        assert_eq!(o[0], exp, "vasubu mismatch for vxrm={vxrm}");
    }

    // 3. vsmul.vv: (-128 * -128) saturates to 127 + vxsat=1; (-64 * -64) >> 7 = 32
    let sm_a = [0x80u8, 0xC0, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let sm_b = [0x80u8, 0xC0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    // elem2: (-1 * 1) = -1, d=7 -> (-1)/128: RNU rounds to 0, RDN rounds to -1 (0xFF)!
    let (o_sm_rnu, sat_sm, _, _) = run_vop_bytes(
        0,
        0,
        3,
        0,
        0,
        false,
        &m,
        2,
        &sm_a,
        4,
        &sm_b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x27, true, 2, 4, OPIVV, 6),
    );
    assert!(sat_sm);
    assert_eq!(&o_sm_rnu[..3], &[127, 32, 0]);
    let (o_sm_rdn, _, _, _) = run_vop_bytes(
        0,
        0,
        3,
        0,
        2,
        false,
        &m,
        2,
        &sm_a,
        4,
        &sm_b,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x27, true, 2, 4, OPIVV, 6),
    );
    assert_eq!(&o_sm_rdn[..3], &[127, 32, 0xFF]);

    // 4. vssrl.vi & vssra.vi (d=2): 5 (1.25), 6 (1.5), 7 (1.75), -5 (-1.25 = 0xFB)
    let ss_in = [5u8, 6, 7, 0xFB, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let (o_ssrl, s_ssrl, _, _) = run_vop_bytes(
        0,
        0,
        3,
        0,
        3,
        false,
        &m,
        2,
        &ss_in,
        0,
        &init,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x2A, true, 2, 2, OPIVI, 6), // vssrl.vi (ROD): 5->1, 6->1, 7->1
    );
    assert!(!s_ssrl);
    assert_eq!(&o_ssrl[..3], &[1, 1, 1]);

    // vssra.vi (RNE, d=2): -5 = -1.25 -> -1 (0xFF); 6 = 1.5 -> 2
    let (o_ssra, s_ssra, _, _) = run_vop_bytes(
        0,
        0,
        4,
        0,
        1,
        false,
        &m,
        2,
        &ss_in,
        0,
        &init,
        6,
        &init,
        0,
        WIDTH_8,
        enc_opv(0x2B, true, 2, 2, OPIVI, 6),
    );
    assert!(!s_ssra);
    assert_eq!(&o_ssra[..4], &[1, 2, 2, 0xFF]);

    // 5. Narrowing: vnsrl.wi, vnsra.wi, vnclipu.wi, vnclip.wi at SEW=8, LMUL=1/2 (vs2 SEW=16, LMUL=1)
    // Legal overlap: vd == vs2 (e.g. v2)!
    let wide_src: Vec<u8> = [
        0x8002u16, 0x01FF, 0xFF00, 0x0016, 0, 0, 0, 0, // 8 u16s = 16 bytes
    ]
    .iter()
    .flat_map(|x| x.to_le_bytes())
    .collect();

    let code_n = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=4 -> load wide
        enc_vle(2, 11, WIDTH_16, true),
        enc_vle(4, 11, WIDTH_16, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 7)), // SEW=8, LMUL=1/2, vl=4
        // vnsra.wi v2, v2, 8 (vd == vs2 legal narrowing overlap!) -> [0x80, 0x01, 0xFF, 0x00]
        enc_opv(0x2D, true, 2, 8, OPIVI, 2),
        // vnclip.wi v6, v4, 2 (RNU, vxrm=0):
        // 0x8002 as i16 = -32766 >> 2 = -8192 -> clamp -128 (0x80), sat=1
        // 0x01FF = 511 >> 2 = 128 -> clamp 127 (0x7F), sat=1
        // 0xFF00 as i16 = -256 >> 2 = -64 (0xC0)
        // 0x0016 = 22 >> 2 = 5.5 -> RNU rounds to 6!
        enc_opv(0x2F, true, 4, 2, OPIVI, 6),
        enc_vse(2, 12, WIDTH_8, true),
        enc_vse(6, 13, WIDTH_8, true),
    ];
    let (mut core, ram) = setup_core(&code_n, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &wide_src);
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = RAM_BASE + 0x1200;
    step_until_pc(&mut core, RAM_BASE + (code_n.len() as u64) * 4);
    assert!(read_vxsat(&core));
    assert_eq!(
        read_ram_bytes(&ram, 0x1100, 4),
        vec![0x80, 0x01, 0xFF, 0x00]
    );
    assert_eq!(read_ram_bytes(&ram, 0x1200, 4), vec![0x80, 0x7F, 0xC0, 6]);
}

#[test]
fn legality_and_overlap_negative_tests_preserve_vstart_and_vxsat() {
    let probe_illegal = |vtype_val: u64, vl_val: u64, vs_off: bool, instr: u32| {
        let code = if (vtype_val & VTYPE_VILL) == 0 && !vs_off {
            vec![enc_vsetvli(0, 10, vtype_val as u32), instr]
        } else {
            vec![instr]
        };
        let (mut c, _) = setup_core(&code, CompositionRoute::Bounded, 128, 0x4000);
        c.state_mut().regs[10] = vl_val;
        if (vtype_val & VTYPE_VILL) == 0 && !vs_off {
            step_until_pc(&mut c, RAM_BASE + 4);
        }
        if vs_off {
            let cur = c.state().csr.read(machine::MSTATUS).unwrap();
            c.state_mut()
                .csr
                .write(machine::MSTATUS, cur & !mstatus::VS)
                .unwrap();
        } else {
            write_vstart(&mut c, 3);
            write_vxsat(&mut c, false);
        }
        let t = c.step_transition(true);
        let StepOutcome::TrapEntered(trap) = t.outcome else {
            panic!(
                "expected IllegalInstruction for {instr:#010x}, got {:?}",
                t.outcome
            );
        };
        assert_eq!(
            trap.cause,
            Trap::Exception(ExceptionCause::IllegalInstruction)
        );
        assert_eq!(trap.mtval, u64::from(instr));
        if !vs_off {
            assert_eq!(read_vstart(&c), 3, "illegal trap must preserve vstart");
            assert!(!read_vxsat(&c), "illegal trap must preserve vxsat");
        }
    };

    let vtype_sew8_lmul1 = u64::from(vtype_bits(false, false, 0, 0));
    let vtype_sew16_lmul1 = u64::from(vtype_bits(false, false, 1, 0));
    let vtype_sew32_lmul2 = u64::from(vtype_bits(false, false, 2, 1));
    let vtype_sew32_lmul8 = u64::from(vtype_bits(false, false, 2, 3));
    let vtype_sew32_lmul_half = u64::from(vtype_bits(false, false, 2, 7));
    let vtype_sew64_lmul1 = u64::from(vtype_bits(false, false, 3, 0));

    // vill == 1
    probe_illegal(VTYPE_VILL, 0, false, enc_opv(0x00, true, 2, 4, OPIVV, 6));
    // mstatus.VS == Off
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        true,
        enc_opv(0x00, true, 2, 4, OPIVV, 6),
    );
    // Alignment at LMUL=2
    probe_illegal(
        vtype_sew32_lmul2,
        4,
        false,
        enc_opv(0x00, true, 2, 4, OPIVV, 7),
    );
    probe_illegal(
        vtype_sew32_lmul2,
        4,
        false,
        enc_opv(0x00, true, 3, 4, OPIVV, 6),
    );
    probe_illegal(
        vtype_sew32_lmul2,
        4,
        false,
        enc_opv(0x00, true, 2, 5, OPIVV, 6),
    );
    // Masked vd == 0 illegal for non-mask ops
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x00, false, 2, 4, OPIVV, 0),
    );
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x17, false, 2, 4, OPIVV, 0),
    ); // vmerge
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x10, false, 2, 4, OPIVV, 0),
    ); // vadc
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x12, false, 2, 4, OPIVV, 0),
    ); // vsbc
       // vadc/vsbc vm == 1 reserved
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x10, true, 2, 4, OPIVV, 6),
    );
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x12, true, 2, 4, OPIVV, 6),
    );
    // vmv.v.v with vs2 != 0 reserved
    probe_illegal(
        vtype_sew8_lmul1,
        4,
        false,
        enc_opv(0x17, true, 2, 4, OPIVV, 6),
    );
    // Mask-producing vd overlap with non-lowest register of source at LMUL=2
    probe_illegal(
        vtype_sew32_lmul2,
        4,
        false,
        enc_opv(0x18, true, 4, 6, OPIVV, 5),
    );
    probe_illegal(
        vtype_sew32_lmul2,
        4,
        false,
        enc_opv(0x11, true, 4, 6, OPIVV, 7),
    );
    // Widening / narrowing 2*SEW > 64 or 2*LMUL > 8
    probe_illegal(
        vtype_sew64_lmul1,
        2,
        false,
        enc_opv(0x30, true, 2, 4, OPMVV, 8),
    );
    probe_illegal(
        vtype_sew32_lmul8,
        4,
        false,
        enc_opv(0x30, true, 8, 16, OPMVV, 8),
    );
    probe_illegal(
        vtype_sew64_lmul1,
        2,
        false,
        enc_opv(0x2C, true, 2, 4, OPIVV, 8),
    );
    probe_illegal(
        vtype_sew32_lmul8,
        4,
        false,
        enc_opv(0x2C, true, 8, 4, OPIVV, 8),
    );
    // Widening overlap: lowest part at LMUL=1 illegal; fractional LMUL=1/2 overlap illegal
    probe_illegal(
        vtype_sew16_lmul1,
        4,
        false,
        enc_opv(0x30, true, 8, 4, OPMVV, 8),
    );
    probe_illegal(
        vtype_sew32_lmul_half,
        2,
        false,
        enc_opv(0x30, true, 8, 4, OPMVV, 8),
    );
    // Narrowing overlap: upper half of vs2 illegal
    probe_illegal(
        vtype_sew16_lmul1,
        4,
        false,
        enc_opv(0x2C, true, 8, 4, OPIVV, 9),
    );
    // Integer extension legality & overlap
    probe_illegal(
        vtype_sew16_lmul1,
        4,
        false,
        enc_opv(0x12, true, 2, 4, OPMVV, 6),
    ); // vf4 at SEW=16 -> 4 < 8
    probe_illegal(
        vtype_sew64_lmul1,
        2,
        false,
        enc_opv(0x12, true, 2, 2, OPMVV, 2),
    ); // vd == vs2
    probe_illegal(
        vtype_sew64_lmul1,
        2,
        false,
        enc_opv(0x12, true, 2, 0, OPMVV, 6),
    ); // invalid vs1=0
       // vwmaccus.vv (OPMVV, 0x3E) does not exist
    probe_illegal(
        vtype_sew16_lmul1,
        4,
        false,
        enc_opv(0x3E, true, 2, 4, OPMVV, 8),
    );
}

#[test]
fn sew16_32_64_lmul2_vl0_and_remaining_op_variants() {
    let m = [0xFFu8; 4];

    // 1. LMUL=2, SEW=64 (4 elements across 2 registers: v2..v3, v4..v5, v6..v7)
    let a64: Vec<u8> = [0x8000_0000_0000_0000u64, 100, u64::MAX, 0]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let b64: Vec<u8> = [u64::MAX, 0, 2, 7]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let init64 = vec![0x11u8; 32];

    // vdiv.vv at SEW=64, LMUL=2: (-2^63 / -1 = -2^63), (100 / 0 = -1), (-1 / 2 = 0), (0 / 7 = 0)
    let (o_div64, _, _, _) = run_vop_bytes(
        3,
        1,
        4,
        0,
        0,
        false,
        &m,
        2,
        &a64,
        4,
        &b64,
        6,
        &init64,
        0,
        WIDTH_64,
        enc_opv(0x21, true, 2, 4, OPMVV, 6),
    );
    assert_eq!(
        u64::from_le_bytes(o_div64[0..8].try_into().unwrap()),
        0x8000_0000_0000_0000
    );
    assert_eq!(
        u64::from_le_bytes(o_div64[8..16].try_into().unwrap()),
        u64::MAX
    );
    assert_eq!(u64::from_le_bytes(o_div64[16..24].try_into().unwrap()), 0);
    assert_eq!(u64::from_le_bytes(o_div64[24..32].try_into().unwrap()), 0);

    // vsmul.vv at SEW=64, LMUL=2: (-2^63 * -2^63) saturates to i64::MAX and sets vxsat!
    let (o_sm64, sat64, _, _) = run_vop_bytes(
        3,
        1,
        1,
        0,
        0,
        false,
        &m,
        2,
        &a64,
        4,
        &a64,
        6,
        &init64,
        0,
        WIDTH_64,
        enc_opv(0x27, true, 2, 4, OPIVV, 6),
    );
    assert!(sat64);
    assert_eq!(
        u64::from_le_bytes(o_sm64[0..8].try_into().unwrap()),
        i64::MAX as u64
    );
    assert_eq!(&o_sm64[8..32], &init64[8..32]);

    // vl == 0: must clear vstart, keep vxsat/vd untouched, mark mstatus.VS = Dirty
    let (o_vl0, sat_vl0, _, _) = run_vop_bytes(
        3,
        1,
        0,
        2,
        0,
        false,
        &m,
        2,
        &a64,
        4,
        &a64,
        6,
        &init64,
        0,
        WIDTH_64,
        enc_opv(0x27, true, 2, 4, OPIVV, 6),
    );
    assert!(!sat_vl0);
    assert_eq!(o_vl0, init64);

    // 2. Widening .wv/.wx (vwaddu.wx, vwadd.wx, vwsubu.wv, vwsub.wv), vnsrl.wx, vnclipu.wi, vzext.vf2/vf4, vsext.vf2/vf4
    let wide_32: Vec<u8> = [1000u32, 0xFFFF_FFFE, 0x8000_0000, 10]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let narrow_16: Vec<u8> = [500u16, 0xFFFF, 1, 2, 0, 0, 0, 0]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let code_w = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)), // SEW=32, LMUL=2, vl=4
        enc_vle(2, 11, WIDTH_32, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=4
        enc_vle(4, 12, WIDTH_16, true),
        // vwadd.wx v6, v2, x13 (x13 = -10 as i16): v2[0]=1000-10=990, v2[1]=-2-10=-12
        enc_opv(0x35, true, 2, 13, OPMVX, 6),
        // vwsubu.wv v8, v2, v4: v2[0]-500=500, v2[1]-65535=0xFFFF_FFFE-0xFFFF=0xFFFF_0000? Wait: 0xFFFF_FFFE - 0xFFFF = 0xFFFF_0000 - 1 = 0xFFFE_FFFF!
        enc_opv(0x36, true, 2, 4, OPMVV, 8),
        // vnclipu.wi v10, v2, 1 (SEW=16, LMUL=1): v2[0]=1000>>1=500, v2[1]=0xFFFF_FFFE>>1=0x7FFF_FFFF -> sat 0xFFFF!
        enc_opv(0x2E, true, 2, 1, OPIVI, 10),
        // vzext.vf2 v12, v4 (SEW=16 -> vf2 is 8-bit!) at SEW=32: vzext.vf2 reads 16-bit elements!
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)), // SEW=32, LMUL=2
        enc_opv(0x12, true, 4, 6, OPMVV, 12), // vzext.vf2 v12, v4 (0xFFFF -> 0x0000_FFFF)
        enc_opv(0x12, true, 4, 7, OPMVV, 14), // vsext.vf2 v14, v4 (0xFFFF -> 0xFFFF_FFFF)
        enc_vse(6, 14, WIDTH_32, true),
        enc_vse(8, 15, WIDTH_32, true),
        enc_vse(12, 16, WIDTH_32, true),
        enc_vse(14, 17, WIDTH_32, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)),
        enc_vse(10, 18, WIDTH_16, true),
    ];
    let (mut core, ram) = setup_core(&code_w, CompositionRoute::Bounded, 128, 0x4000);
    write_ram_bytes(&ram, 0x1000, &wide_32);
    write_ram_bytes(&ram, 0x1100, &narrow_16);
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[13] = 0xFFFF_FFFF_FFFF_FFF6; // -10
    core.state_mut().regs[14] = RAM_BASE + 0x1200;
    core.state_mut().regs[15] = RAM_BASE + 0x1300;
    core.state_mut().regs[16] = RAM_BASE + 0x1400;
    core.state_mut().regs[17] = RAM_BASE + 0x1500;
    core.state_mut().regs[18] = RAM_BASE + 0x1600;
    step_until_pc(&mut core, RAM_BASE + (code_w.len() as u64) * 4);
    assert!(read_vxsat(&core));

    let out_wx = read_ram_bytes(&ram, 0x1200, 16);
    assert_eq!(u32::from_le_bytes(out_wx[0..4].try_into().unwrap()), 990);
    assert_eq!(
        u32::from_le_bytes(out_wx[4..8].try_into().unwrap()) as i32,
        -12
    );

    let out_subuw = read_ram_bytes(&ram, 0x1300, 16);
    assert_eq!(u32::from_le_bytes(out_subuw[0..4].try_into().unwrap()), 500);
    assert_eq!(
        u32::from_le_bytes(out_subuw[4..8].try_into().unwrap()),
        0xFFFF_FFFE - 0xFFFF
    );

    let out_zf2 = read_ram_bytes(&ram, 0x1400, 16);
    assert_eq!(
        u32::from_le_bytes(out_zf2[4..8].try_into().unwrap()),
        0x0000_FFFF
    );
    let out_sf2 = read_ram_bytes(&ram, 0x1500, 16);
    assert_eq!(
        u32::from_le_bytes(out_sf2[4..8].try_into().unwrap()),
        0xFFFF_FFFF
    );

    let out_clipu = read_ram_bytes(&ram, 0x1600, 8);
    assert_eq!(u16::from_le_bytes(out_clipu[0..2].try_into().unwrap()), 500);
    assert_eq!(
        u16::from_le_bytes(out_clipu[2..4].try_into().unwrap()),
        0xFFFF
    );
}

#[test]
fn public_elf_rvv_int_fixed_alu_guest_passes() {
    // Guest computes at SEW=32, LMUL=1 (4 elements):
    // v2 = [10, 20, 30, 40], v4 = [1, 2, 3, 4]
    // v6 = vadd.vv v2, v4 = [11, 22, 33, 44]
    // vmacc.vx v6, x13 (=10), v4 -> [21, 42, 63, 84]
    // vsadd.vv v8, v2, v4 (with v2[0]=0x7FFF_FFFF, v4[0]=1 -> saturates & sets vxsat!)
    // Store v6 to memory, check scalar words & vxsat == 1, exit 0 via .tohost!
    let mut guest = Vec::new();
    // x11 = BASE + 0x1000 (.tohost + 0x1000? Let's put data at BASE + 0x2000!)
    guest.push(enc_auipc(11, 0)); // BASE
    guest.push(enc_lui(12, 2)); // 0x2000
    guest.push(0x00C5_8633); // add x12, x11, x12 (BASE + 0x2000)

    // Store input arrays at BASE+0x2000 and BASE+0x2010
    for (idx, val) in [10i32, 20, 30, 40].iter().enumerate() {
        guest.push(enc_addi(13, 0, *val));
        guest.push(enc_sd(13, 12, (idx * 8) as i32)); // wait: use 32-bit words via sw? Use sd or sw!
    }
    // Actually let's use sw (`0x23` with funct3=2) so 4x 32-bit elements sit contiguously at 0x2000!
    guest.truncate(3);
    let enc_sw = |rs2: u32, rs1: u32, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1F) << 7) | 0x23
    };
    let enc_lw = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
    };

    for (idx, val) in [10i32, 20, 30, 40].iter().enumerate() {
        guest.push(enc_addi(13, 0, *val));
        guest.push(enc_sw(13, 12, (idx * 4) as i32));
    }
    for (idx, val) in [1i32, 2, 3, 4].iter().enumerate() {
        guest.push(enc_addi(13, 0, *val));
        guest.push(enc_sw(13, 12, 16 + (idx * 4) as i32));
    }
    // Put 0x7FFF_FFFF at 0x2020
    guest.push(enc_lui(13, 0x80000));
    guest.push(enc_addi(13, 13, -1));
    guest.push(enc_sw(13, 12, 32));

    // Enable mstatus.VS = Initial
    guest.push(enc_lui(13, 1)); // 0x1000 -> wait VS_INITIAL = 1 << 9 = 0x200
    guest.pop();
    guest.push(enc_addi(13, 0, 0x200));
    guest.push(enc_csrrs(0, machine::MSTATUS, 13));

    guest.push(enc_addi(10, 0, 4));
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0))); // SEW=32, LMUL=1, vl=4
    guest.push(enc_vle(2, 12, WIDTH_32, true)); // v2 = [10,20,30,40]
    guest.push(enc_addi(14, 12, 16));
    guest.push(enc_vle(4, 14, WIDTH_32, true)); // v4 = [1,2,3,4]
    guest.push(enc_opv(0x00, true, 2, 4, OPIVV, 6)); // vadd.vv v6, v2, v4
    guest.push(enc_addi(13, 0, 10));
    guest.push(enc_opv(0x2D, true, 4, 13, OPMVX, 6)); // vmacc.vx v6, x13, v4 -> [21,42,63,84]
    guest.push(enc_addi(15, 12, 48));
    guest.push(enc_vse(6, 15, WIDTH_32, true));

    // Saturating add test: v8 = 0x7FFF_FFFF, vsadd.vi v8, v8, 1 -> saturates & sets vxsat!
    guest.push(enc_addi(16, 12, 32));
    guest.push(enc_vle(8, 16, WIDTH_32, true));
    guest.push(enc_opv(0x21, true, 8, 1, OPIVI, 8)); // vsadd.vi v8, v8, 1

    let mut bne_fixups = Vec::new();
    for (idx, exp) in [21i32, 42, 63, 84].iter().enumerate() {
        guest.push(enc_lw(3, 15, (idx * 4) as i32));
        guest.push(enc_addi(4, 0, *exp));
        bne_fixups.push(guest.len());
        guest.push(0);
    }
    // Check vxsat == 1
    guest.push(enc_csrrw(3, CSR_VXSAT, 0));
    guest.push(enc_addi(4, 0, 1));
    bne_fixups.push(guest.len());
    guest.push(0);

    // Pass: write 1 to .tohost (BASE + 0x1000)
    guest.push(enc_lui(14, 1)); // 0x1000
    guest.push(0x00E5_8733); // add x14, x11, x14
    guest.push(enc_addi(15, 0, 1));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    let fail_idx = guest.len();
    guest.push(enc_lui(14, 1));
    guest.push(0x00E5_8733);
    guest.push(enc_addi(15, 0, 3));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    for idx in bne_fixups {
        let disp = ((fail_idx as i32) - (idx as i32)) * 4;
        guest[idx] = enc_bne(3, 4, disp);
    }
    let _ = (enc_ld, enc_auipc);

    let elf_bytes = common::public_elf::elf_with_signature(
        &guest,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x4000,
    );
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.extensions = vec![rvv_extension_128()];
    let res =
        load_and_run_image_with_config_and_rx(image, cfg, Some(500), None, None, false, None, None)
            .unwrap();
    assert!(!res.timed_out && res.error.is_none());
    assert_eq!(
        res.exit_code, 0,
        "public ELF RVV V3 Slice A guest must pass"
    );
}

#[test]
fn ext_legal_highest_part_overlap_and_illegal_lower_overlap() {
    // RVV 1.0 §5.2 example: at e32, m8, `vzext.vf4 v0, v6` reads v6..v7 (EMUL_src = 2 >= 1)
    // and writes v0..v7 (EMUL_dst = 8), so the source occupies the highest-numbered part of vd.
    let src_bytes: Vec<u8> = (0u8..32)
        .map(|i| 0x80u8.wrapping_add(i.wrapping_mul(3)))
        .collect();
    let prog = [
        enc_addi(10, 0, 32),
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 1)), // e8, m2, vl = 32
        enc_vle(6, 11, WIDTH_8, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 3)), // e32, m8, vl = 32
        enc_opv(0x12, true, 6, 4, OPMVV, 0),                // vzext.vf4 v0, v6 (legal overlap!)
        enc_vse(0, 12, WIDTH_32, true),                     // store 32 x u32 to [x12]
        enc_opv(0x12, true, 4, 4, OPMVV, 0),                // vzext.vf4 v0, v4 (illegal overlap!)
    ];
    let (mut core, ram) = setup_core(&prog, CompositionRoute::Bounded, 128, 0x10000);
    write_ram_bytes(&ram, 0x2000, &src_bytes);
    core.state_mut().regs[11] = RAM_BASE + 0x2000;
    core.state_mut().regs[12] = RAM_BASE + 0x2100;

    step_until_pc(&mut core, RAM_BASE + 6 * 4);
    let out_bytes = read_ram_bytes(&ram, 0x2100, 32 * 4);
    for (idx, b) in src_bytes.iter().enumerate() {
        let got = u32::from_le_bytes(out_bytes[idx * 4..idx * 4 + 4].try_into().unwrap());
        assert_eq!(got, u32::from(*b), "vzext.vf4 v0, v6 lane {idx}");
    }

    // `vzext.vf4 v0, v4` overlaps a non-highest part of v0..v7 and must trap.
    let trap_res = core.step_transition(false);
    assert!(matches!(
        trap_res.outcome,
        StepOutcome::TrapEntered(info) if info.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
}

#[test]
fn int_alu_descriptor_claims_exclude_reserved_selectors_and_fixed_bits() {
    let ext = rvv_extension_128();
    let claims = &ext.descriptor().encodings;
    let is_claimed = |word: u32| claims.iter().any(|c| c.matches(word));

    // Integer extensions (funct6 = 0x12, OPMVV): only vs1 in 2..=7 are claimed.
    for vs1 in 2u32..=7 {
        assert!(
            is_claimed(enc_opv(0x12, true, 4, vs1, OPMVV, 2)),
            "vs1={vs1} must be claimed"
        );
    }
    for vs1 in [0u32, 1, 8, 15, 31] {
        assert!(
            !is_claimed(enc_opv(0x12, true, 4, vs1, OPMVV, 2)),
            "reserved VXUNARY0 vs1={vs1} must NOT be claimed"
        );
    }

    // vadc/vsbc require vm = 0; vm = 1 is reserved.
    assert!(is_claimed(enc_opv(0x10, false, 2, 1, OPIVV, 3)));
    assert!(!is_claimed(enc_opv(0x10, true, 2, 1, OPIVV, 3)));
    assert!(is_claimed(enc_opv(0x12, false, 2, 1, OPIVX, 3)));
    assert!(!is_claimed(enc_opv(0x12, true, 2, 1, OPIVX, 3)));

    // vmerge uses vm = 0 (any vs2); vmv.v.* uses vm = 1, vs2 = 0 (vm = 1, vs2 != 0 is reserved).
    assert!(is_claimed(enc_opv(0x17, false, 5, 1, OPIVV, 3)));
    assert!(is_claimed(enc_opv(0x17, true, 0, 1, OPIVI, 3)));
    assert!(!is_claimed(enc_opv(0x17, true, 5, 1, OPIVI, 3)));
}

#[test]
fn cross_compiled_rvv_v3_guest_runs_on_public_elf_path() {
    use std::process::Command;

    // Real RVV 1.0 assembly mnemonics (no local Rust instruction encoders).
    // Computes a checksum across V3 integer ALU, fixed-point saturation, mask ops,
    // reductions, slides, and scalar extraction, writing 1 to tohost (0x8000_1000) iff exact.
    // Expected result:
    //   v1 = [1, 2, 3, 4] via vid.v + vadd.vi(1)
    //   v2 = v1 * 3 = [3, 6, 9, 12] via vmul.vx
    //   v3 = vslide1up.vx v2, 5 = [5, 3, 6, 9]
    //   v4 = vadd.vv v2, v3 = [8, 9, 15, 21]
    //   v0 = vmsgt.vi v4, 8 -> mask bits [0, 1, 1, 1] -> vcpop.m = 3
    //   v5 = vredsum.vs v4, v1[0]=1 -> lane 0 = 1 + 8 + 9 + 15 + 21 = 54
    //   v6 = vsaddu.vi [0xFFFF_FFFF, ...], 1 (via vmv.v.i -1 + vsaddu.vi 1) -> saturates, vxsat = 1
    //   checksum = (54 << 4) | (3 << 1) | 1 = 871
    let asm_src = r#"
.section .text
.globl _start
_start:
    # Enable mstatus.VS = Initial (0x600)
    csrr t0, mstatus
    li t1, 0x600
    or t0, t0, t1
    csrw mstatus, t0

    vsetivli t0, 4, e32, m1, ta, ma
    vid.v v1
    vadd.vi v1, v1, 1

    li a1, 3
    vmul.vx v2, v1, a1

    li a2, 5
    vslide1up.vx v3, v2, a2

    vadd.vv v4, v2, v3

    vmsgt.vi v0, v4, 8
    vcpop.m s1, v0

    vredsum.vs v5, v4, v1
    vmv.x.s s2, v5

    vmv.v.i v6, -1
    vsaddu.vi v6, v6, 1
    csrr s3, vxsat

    slli s4, s2, 4
    slli s5, s1, 1
    or s4, s4, s5
    or s4, s4, s3

    li s6, 871
    li t2, 0x80001000
    bne s4, s6, 1f
    li t3, 1
    sd t3, 0(t2)
2:  j 2b
1:  li t3, 3
    sd t3, 0(t2)
3:  j 3b
"#;

    let tmp_dir =
        std::env::temp_dir().join(format!("ruscv_sim_rvv_v3_cross_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let src_path = tmp_dir.join("guest.S");
    let obj_path = tmp_dir.join("guest.o");
    let bin_path = tmp_dir.join("guest.bin");
    std::fs::write(&src_path, asm_src).unwrap();

    let prefix = std::env::var("RISCV_PREFIX").unwrap_or_else(|_| "riscv64-unknown-elf-".into());
    let gnu_ok = Command::new(format!("{prefix}as"))
        .args(["-march=rv64gcv", "-mabi=lp64d"])
        .arg(&src_path)
        .arg("-o")
        .arg(&obj_path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && Command::new(format!("{prefix}objcopy"))
            .args(["-O", "binary", "-j", ".text"])
            .arg(&obj_path)
            .arg(&bin_path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    let assembled = gnu_ok
        || (Command::new("llvm-mc")
            .args(["--triple=riscv64", "--mattr=+v", "--filetype=obj"])
            .arg(&src_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            && Command::new("llvm-objcopy")
                .args(["-O", "binary", "-j", ".text"])
                .arg(&obj_path)
                .arg(&bin_path)
                .status()
                .map(|s| s.success())
                .unwrap_or(false));

    if !assembled {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        if std::env::var_os("CI").is_some() {
            panic!("neither {prefix}as+objcopy nor llvm-mc+llvm-objcopy available in CI");
        }
        return;
    }

    let text_bytes = std::fs::read(&bin_path).unwrap();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    assert!(
        !text_bytes.is_empty() && text_bytes.len().is_multiple_of(4),
        "assembled RVV guest .text must be non-empty 32-bit instructions"
    );
    let words: Vec<u32> = text_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();

    let elf_bytes = common::public_elf::elf_with_signature(
        &words,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x4000,
    );
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.extensions = vec![rvv_extension_128()];
    let res =
        load_and_run_image_with_config_and_rx(image, cfg, Some(500), None, None, false, None, None)
            .unwrap();
    assert!(!res.timed_out && res.error.is_none());
    assert_eq!(
        res.exit_code, 0,
        "cross-compiled RVV 1.0 assembly guest must pass"
    );
}

#[test]
fn multi_eew_source_overlaps_trap_and_same_eew_controls() {
    let (mut core, ram) = setup_core(&[], CompositionRoute::Bounded, 128, 0x8000);
    core.state_mut().regs[10] = 4;

    let set_vtype = |core: &mut RiscvCore, ram: &Arc<Mutex<SimpleMemory>>, vtype: u32| {
        let pc = RAM_BASE + 0x100;
        core.state_mut().pc = pc;
        ram.lock()
            .unwrap()
            .write_word(0x100, enc_vsetvli(0, 10, vtype))
            .unwrap();
        let res = core.step_transition(false);
        assert!(matches!(res.outcome, StepOutcome::InstructionRetired(_)));
    };

    let mut probe = |vtype: u32, insn: u32, expect_illegal: bool, label: &str| {
        set_vtype(&mut core, &ram, vtype);
        let vstart_in = if expect_illegal { 2 } else { 0 };
        write_vstart(&mut core, vstart_in);
        let pc = RAM_BASE + 0x104;
        core.state_mut().pc = pc;
        ram.lock().unwrap().write_word(0x104, insn).unwrap();
        let res = core.step_transition(false);
        if expect_illegal {
            assert!(
                matches!(
                    res.outcome,
                    StepOutcome::TrapEntered(info)
                        if info.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                            && info.mtval == u64::from(insn)
                ),
                "{label} ({insn:#010x}) must trap IllegalInstruction, got {:?}",
                res.outcome
            );
            assert_eq!(
                read_vstart(&core),
                vstart_in,
                "{label} must preserve vstart"
            );
        } else {
            assert!(
                matches!(res.outcome, StepOutcome::InstructionRetired(_)),
                "{label} ({insn:#010x}) must retire, got {:?}",
                res.outcome
            );
        }
    };

    let vt_e16_m1 = vtype_bits(false, false, 1, 0);
    let vt_e32_m1 = vtype_bits(false, false, 2, 0);
    let vt_e32_m2 = vtype_bits(false, false, 2, 1);

    // Illegal multi-EEW source overlaps (RVV 1.0 §5.2)
    for (vt, insn, label) in [
        // Widening .wv: vs2 (2*SEW) overlaps vs1 (SEW)
        (
            vt_e32_m1,
            enc_opv(0x35, true, 4, 5, OPMVV, 8),
            "vwadd.wv v8, v4, v5",
        ),
        (
            vt_e32_m1,
            enc_opv(0x37, true, 4, 4, OPMVV, 8),
            "vwsub.wv v8, v4, v4",
        ),
        (
            vt_e32_m2,
            enc_opv(0x34, true, 4, 6, OPMVV, 8),
            "vwaddu.wv v8, v4, v6",
        ),
        // Narrowing .wv: vs2 (2*SEW) overlaps vs1 (SEW)
        (
            vt_e16_m1,
            enc_opv(0x2C, true, 4, 5, OPIVV, 8),
            "vnsrl.wv v8, v4, v5",
        ),
        (
            vt_e16_m1,
            enc_opv(0x2F, true, 4, 4, OPIVV, 8),
            "vnclip.wv v8, v4, v4",
        ),
        // Widening MACs: vd (2*SEW source) overlaps vs2/vs1 (SEW source), even at highest part
        (
            vt_e16_m1,
            enc_opv(0x3D, true, 4, 6, OPMVV, 4),
            "vwmacc.vv v4, v4, v6",
        ),
        (
            vt_e16_m1,
            enc_opv(0x3D, true, 5, 6, OPMVV, 4),
            "vwmacc.vv v4, v5, v6 (highest part vs2)",
        ),
        (
            vt_e16_m1,
            enc_opv(0x3C, true, 6, 5, OPMVV, 4),
            "vwmaccu.vv v4, v6, v5 (highest part vs1)",
        ),
        (
            vt_e16_m1,
            enc_opv(0x3F, true, 5, 10, OPMVX, 4),
            "vwmaccsu.vx v4, x10, v5 (highest part vs2)",
        ),
        (
            vt_e16_m1,
            enc_opv(0x3E, true, 5, 10, OPMVX, 4),
            "vwmaccus.vx v4, x10, v5 (highest part vs2)",
        ),
        // Masked ops reading v0 at both EEW=1 and EEW=SEW (or 2*SEW / ext_src_sew)
        (
            vt_e32_m1,
            enc_opv(0x00, false, 0, 2, OPIVV, 4),
            "vadd.vv v4, v0, v2, v0.t",
        ),
        (
            vt_e32_m1,
            enc_opv(0x00, false, 2, 0, OPIVV, 4),
            "vadd.vv v4, v2, v0, v0.t",
        ),
        (
            vt_e32_m1,
            enc_opv(0x18, false, 0, 4, OPIVV, 2),
            "vmseq.vv v2, v0, v4, v0.t",
        ),
        (
            vt_e32_m1,
            enc_opv(0x17, false, 0, 2, OPIVV, 4),
            "vmerge.vvm v4, v0, v2, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x17, false, 0, 10, OPIVX, 4),
            "vmerge.vxm v4, v0, x10, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x17, false, 0, 1, OPIVI, 4),
            "vmerge.vim v4, v0, 1, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x10, false, 0, 2, OPIVV, 4),
            "vadc.vvm v4, v0, v2, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x12, false, 2, 0, OPIVV, 4),
            "vsbc.vvm v4, v2, v0, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x11, false, 0, 2, OPIVV, 0),
            "vmadc.vvm v0, v0, v2, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x13, false, 0, 4, OPIVV, 2),
            "vmsbc.vvm v2, v0, v4, v0",
        ),
        (
            vt_e16_m1,
            enc_opv(0x2C, false, 0, 1, OPIVI, 4),
            "vnsrl.wi v4, v0, 1, v0.t",
        ),
        (
            vt_e16_m1,
            enc_opv(0x12, false, 0, 6, OPMVV, 4),
            "vzext.vf2 v4, v0, v0.t",
        ),
        (
            vt_e16_m1,
            enc_opv(0x31, false, 0, 2, OPMVV, 4),
            "vwadd.vv v4, v0, v2, v0.t",
        ),
        (
            vt_e16_m1,
            enc_opv(0x3D, false, 0, 2, OPMVV, 4),
            "vwmacc.vv v4, v0, v2, v0.t",
        ),
    ] {
        probe(vt, insn, true, label);
    }

    // Positive controls that must remain legal
    for (vt, insn, label) in [
        (
            vt_e32_m1,
            enc_opv(0x17, true, 0, 0, OPIVV, 4),
            "vmv.v.v v4, v0",
        ),
        (
            vt_e32_m1,
            enc_opv(0x18, false, 2, 4, OPIVV, 0),
            "vmseq.vv v0, v2, v4, v0.t",
        ),
        (
            vt_e32_m1,
            enc_opv(0x11, true, 0, 2, OPIVV, 0),
            "vmadc.vv v0, v0, v2",
        ),
        (
            vt_e32_m1,
            enc_opv(0x35, true, 8, 4, OPMVV, 8),
            "vwadd.wv v8, v8, v4",
        ),
        (
            vt_e16_m1,
            enc_opv(0x2C, true, 4, 6, OPIVV, 4),
            "vnsrl.wv v4, v4, v6",
        ),
        (
            vt_e16_m1,
            enc_opv(0x31, true, 5, 6, OPMVV, 4),
            "vwadd.vv v4, v5, v6 (non-MAC highest part)",
        ),
    ] {
        probe(vt, insn, false, label);
    }
}

#[test]
fn public_elf_rva23u64_int_alu_multi_eew_source_overlaps_trap() {
    let enc_addi = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    };
    let enc_auipc = |rd: u32, imm20: u32| -> u32 { (imm20 << 12) | (rd << 7) | 0x17 };
    let enc_csrrs = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
    };
    let enc_csrrw = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
    };
    let enc_sd = |rs2: u32, rs1: u32, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (0b011 << 12)
            | ((u & 0x1F) << 7)
            | 0x23
    };
    let enc_bne = |rs1: u32, rs2: u32, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 12) & 1) << 31)
            | (((u >> 5) & 0x3F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (0b001 << 12)
            | (((u >> 1) & 0xF) << 8)
            | (((u >> 11) & 1) << 7)
            | 0x63
    };
    let enc_jal = |rd: u32, off: i32| -> u32 {
        let u = off as u32;
        (((u >> 20) & 1) << 31)
            | (((u >> 1) & 0x3FF) << 21)
            | (((u >> 11) & 1) << 20)
            | (((u >> 12) & 0xFF) << 12)
            | (rd << 7)
            | 0x6F
    };
    let mut guest = Vec::<u32>::new();
    let mut fail_branches = Vec::<(usize, u32, u32)>::new();

    // Trap handler at BASE + 0x300 enforces exact mcause == 2 and mepc == x25,
    // clears x25 = 0, increments x20, and advances mepc by 4.
    let trap_off = 0x300u32;
    guest.push(enc_auipc(11, 0)); // x11 = BASE
    guest.push(enc_addi(1, 11, trap_off as i32));
    guest.push(enc_csrrw(0, machine::MTVEC, 1));
    guest.push(enc_addi(1, 0, 0x200)); // mstatus.VS = Initial
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_addi(20, 0, 0));
    guest.push(enc_addi(25, 0, 0));
    guest.push(enc_addi(10, 0, 4));

    let mut emit_expect_trap = |guest: &mut Vec<u32>, insn: u32| {
        guest.push(enc_auipc(25, 0)); // x25 = PC of this auipc
        guest.push(enc_addi(25, 25, 8)); // x25 = exact PC of faulting insn
        guest.push(insn);
        fail_branches.push((guest.len(), 25, 0)); // missed trap leaves x25 != 0
        guest.push(0);
    };

    // SEW=32, LMUL=1
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)));
    emit_expect_trap(&mut guest, enc_opv(0x35, true, 4, 5, OPMVV, 8)); // vwadd.wv v8, v4, v5 (trap #1)
    emit_expect_trap(&mut guest, enc_opv(0x00, false, 0, 2, OPIVV, 4)); // vadd.vv v4, v0, v2, v0.t (trap #2)
    emit_expect_trap(&mut guest, enc_opv(0x18, false, 0, 4, OPIVV, 2)); // vmseq.vv v2, v0, v4, v0.t (trap #3)
    guest.push(enc_opv(0x18, false, 2, 4, OPIVV, 0)); // vmseq.vv v0, v2, v4, v0.t (legal!)

    // SEW=16, LMUL=1
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)));
    emit_expect_trap(&mut guest, enc_opv(0x2C, true, 4, 5, OPIVV, 8)); // vnsrl.wv v8, v4, v5 (trap #4)
    emit_expect_trap(&mut guest, enc_opv(0x3D, true, 5, 6, OPMVV, 4)); // vwmacc.vv v4, v5, v6 (trap #5)

    // Expect exactly 5 IllegalInstruction traps
    guest.push(enc_addi(21, 0, 5));
    fail_branches.push((guest.len(), 20, 21));
    guest.push(0);

    // Pass: write 1 to TOHOST
    let enc_lui = |rd: u32, imm20: u32| -> u32 { (imm20 << 12) | (rd << 7) | 0x37 };
    guest.push(enc_lui(14, 1));
    guest.push(0x00E5_8733); // add x14, x11, x14
    guest.push(enc_addi(15, 0, 1));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    let fail_idx = guest.len();
    guest.push(enc_lui(14, 1));
    guest.push(0x00E5_8733);
    guest.push(enc_addi(15, 0, 3));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    for (idx, r1, r2) in fail_branches {
        let disp = ((fail_idx as i32) - (idx as i32)) * 4;
        guest[idx] = enc_bne(r1, r2, disp);
    }

    assert!(guest.len() * 4 <= trap_off as usize);
    guest.resize((trap_off / 4) as usize, 0x0000_0013);
    // Handler: require mcause == 2 (else tohost = 5) and mepc == x25 (else tohost = 7).
    guest.push(enc_csrrs(22, machine::MCAUSE, 0));
    guest.push(enc_addi(23, 0, 2));
    let br_bad_cause = guest.len();
    guest.push(0);
    guest.push(enc_csrrs(24, machine::MEPC, 0));
    let br_bad_mepc = guest.len();
    guest.push(0);
    guest.push(enc_addi(25, 0, 0));
    guest.push(enc_addi(20, 20, 1));
    guest.push(enc_addi(24, 24, 4));
    guest.push(enc_csrrw(0, machine::MEPC, 24));
    guest.push(0x3020_0073); // mret
    let bad_cause_idx = guest.len();
    guest.push(enc_lui(24, 1));
    guest.push(0x0185_8C33); // add x24, x11, x24
    guest.push(enc_addi(23, 0, 5));
    guest.push(enc_sd(23, 24, 0));
    guest.push(enc_jal(0, 0));
    let bad_mepc_idx = guest.len();
    guest.push(enc_lui(24, 1));
    guest.push(0x0185_8C33); // add x24, x11, x24
    guest.push(enc_addi(23, 0, 7));
    guest.push(enc_sd(23, 24, 0));
    guest.push(enc_jal(0, 0));
    guest[br_bad_cause] = enc_bne(22, 23, ((bad_cause_idx as i32) - (br_bad_cause as i32)) * 4);
    guest[br_bad_mepc] = enc_bne(24, 25, ((bad_mepc_idx as i32) - (br_bad_mepc as i32)) * 4);

    let elf_bytes = common::public_elf::elf_with_signature(
        &guest,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x4000,
    );
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23U64;
    let res =
        load_and_run_image_with_config_and_rx(image, cfg, Some(500), None, None, false, None, None)
            .unwrap();
    assert!(!res.timed_out && res.error.is_none());
    assert_eq!(
        res.exit_code, 0,
        "public ELF RVA23U64 int_alu multi-EEW overlap guest must pass"
    );

    let target_dir = std::path::Path::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .parent()
        .expect("ruscv-sim binary parent dir");
    let tmp = tempfile::tempdir_in(target_dir).unwrap();
    let elf_path = tmp.path().join("int_alu_overlap.elf");
    std::fs::write(&elf_path, &elf_bytes).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .arg("run")
        .arg(&elf_path)
        .args(["--isa", "rva23u64"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "CLI `--isa rva23u64` int_alu overlap guest failed: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
