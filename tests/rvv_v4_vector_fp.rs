//! Integration tests for RVV 1.0 Milestone V4:
//! Vector floating-point operations (`OPFVV = 0b001` & `OPFVF = 0b101` under `OP-V = 0x57`).

#[allow(dead_code)]
mod common;

use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::rvv::{CSR_VL, CSR_VSTART, VTYPE_VILL};
use ruscv_sim::ext::{rvv_extension, rvv_extension_128, CompositionRoute};
use ruscv_sim::fpu::nan_boxing::{CANONICAL_NAN_F32, CANONICAL_NAN_F64, NAN_BOX_MASK};
use ruscv_sim::fpu::Fpr;
use ruscv_sim::machine::{IsaProfile, MachineConfig, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::process::Command;
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;

const WIDTH_16: u32 = 0b101;
const WIDTH_32: u32 = 0b110;
const WIDTH_64: u32 = 0b111;

const FUNCT3_OPFVV: u32 = 0b001;
const FUNCT3_OPFVF: u32 = 0b101;

const NX: u8 = 1 << 0;
const UF: u8 = 1 << 1;
const OF: u8 = 1 << 2;
const DZ: u8 = 1 << 3;
const NV: u8 = 1 << 4;

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_opv(funct6: u32, vm: bool, vs2: u32, vs1_rs1: u32, funct3: u32, vd: u32) -> u32 {
    ((funct6 & 0x3F) << 26)
        | ((vm as u32) << 25)
        | ((vs2 & 0x1F) << 20)
        | ((vs1_rs1 & 0x1F) << 15)
        | ((funct3 & 0x7) << 12)
        | ((vd & 0x1F) << 7)
        | 0x57
}

const fn enc_vle(vd: u32, rs1: u32, width: u32) -> u32 {
    (1 << 25) | (rs1 << 15) | (width << 12) | (vd << 7) | 0x07
}

const fn enc_vse(vs3: u32, rs1: u32, width: u32) -> u32 {
    (1 << 25) | (rs1 << 15) | (width << 12) | (vs3 << 7) | 0x27
}

const fn enc_vlm(vd: u32, rs1: u32) -> u32 {
    (1 << 25) | (0b01011 << 20) | (rs1 << 15) | (vd << 7) | 0x07
}

const fn enc_vsm(vs3: u32, rs1: u32) -> u32 {
    (1 << 25) | (0b01011 << 20) | (rs1 << 15) | (vs3 << 7) | 0x27
}

fn setup_core(
    words: &[u32],
    isa: IsaProfile,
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
    core.compose_isa(isa, vec![rvv_extension(vlen).unwrap()], route)
        .unwrap();
    core.set_ram_window(RAM_BASE, ram_size);
    core.reset(RAM_BASE, RAM_BASE);
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(
            machine::MSTATUS,
            (cur & !(mstatus::VS | mstatus::FS)) | mstatus::VS_INITIAL | mstatus::FS_INITIAL,
        )
        .unwrap();
    (core, ram)
}

fn step_n(core: &mut RiscvCore, count: usize) {
    let mut retired = 0usize;
    let mut turns = 0usize;
    while retired < count {
        let res = core.step_transition(false);
        turns += 1;
        match res.outcome {
            StepOutcome::InstructionRetired(_) => retired += 1,
            StepOutcome::InstructionInProgress(_) => {}
            other => panic!(
                "expected retirement at pc={:#x}, got {other:?}",
                core.state().pc
            ),
        }
        assert!(turns < 4000, "exceeded step limit");
    }
}

fn write_f32_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, vals: &[u32]) {
    let mut m = ram.lock().unwrap();
    for (idx, &v) in vals.iter().enumerate() {
        m.write_word(offset + (idx as u64) * 4, v).unwrap();
    }
}

fn write_f64_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, vals: &[u64]) {
    let mut m = ram.lock().unwrap();
    for (idx, &v) in vals.iter().enumerate() {
        let addr = offset + (idx as u64) * 8;
        m.write_word(addr, v as u32).unwrap();
        m.write_word(addr + 4, (v >> 32) as u32).unwrap();
    }
}

fn read_u16_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, len: usize) -> Vec<u16> {
    let m = ram.lock().unwrap();
    (0..len)
        .map(|idx| m.read_half(offset + (idx as u64) * 2).unwrap())
        .collect()
}

fn read_u32_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, len: usize) -> Vec<u32> {
    let m = ram.lock().unwrap();
    (0..len)
        .map(|idx| m.read_word(offset + (idx as u64) * 4).unwrap())
        .collect()
}

fn read_u64_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, len: usize) -> Vec<u64> {
    let m = ram.lock().unwrap();
    (0..len)
        .map(|idx| {
            let addr = offset + (idx as u64) * 8;
            let lo = u64::from(m.read_word(addr).unwrap());
            let hi = u64::from(m.read_word(addr + 4).unwrap());
            lo | (hi << 32)
        })
        .collect()
}

fn mstatus_fs(core: &RiscvCore) -> u64 {
    core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS
}

fn mstatus_vs(core: &RiscvCore) -> u64 {
    core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS
}

fn set_mstatus_fs_vs(core: &mut RiscvCore, fs: u64, vs: u64) {
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(
            machine::MSTATUS,
            (cur & !(mstatus::FS | mstatus::VS)) | fs | vs,
        )
        .unwrap();
}

fn read_vstart(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VSTART).unwrap()
}

fn write_vstart(core: &mut RiscvCore, val: u64) {
    core.write_csr(CSR_VSTART, val).unwrap();
}

fn read_vl(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VL).unwrap()
}

#[test]
fn single_width_fp_alu_and_fma_sew32_and_sew64() {
    // Test SEW=32 (vl=4): vfadd.{vv,vf}, vfsub.{vv,vf}, vfrsub.vf, vfmul.{vv,vf},
    // vfdiv.{vv,vf}, vfrdiv.vf, vfmin.{vv,vf}, vfmax.{vv,vf}, vfsgnj*/vfsgnjn*/vfsgnjx*,
    // and all 8 FMAs verifying vfmadd vs vfmacc operand-order distinction!
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1
        enc_vle(1, 11, WIDTH_32),                           // v1 = [2.0, 3.0, -0.0, qNaN_payload]
        enc_vle(2, 12, WIDTH_32),                           // v2 = [4.0, -5.0, +0.0, 7.0]
        enc_vle(3, 13, WIDTH_32),                           // v3 = [5.0, 6.0, 1.0, 2.0]
        // 0..1: vfadd.vv v4, v2, v1 ; vfrsub.vf v5, v2, f1 (f1=10.0)
        enc_opv(0x00, true, 2, 1, FUNCT3_OPFVV, 4),
        enc_opv(0x27, true, 2, 1, FUNCT3_OPFVF, 5),
        // 2..3: vfrdiv.vf v6, v1, f1 (10.0 / v1) ; vfmin.vv v7, v2, v1
        enc_opv(0x21, true, 1, 1, FUNCT3_OPFVF, 6),
        enc_opv(0x04, true, 2, 1, FUNCT3_OPFVV, 7),
        // 4..6: vfsgnj.vv v8, v2, v1 ; vfsgnjn.vf v9, v2, f2 (-3.0) ; vfsgnjx.vv v10, v2, v1
        enc_opv(0x08, true, 2, 1, FUNCT3_OPFVV, 8),
        enc_opv(0x09, true, 2, 2, FUNCT3_OPFVF, 9),
        enc_opv(0x0A, true, 2, 1, FUNCT3_OPFVV, 10),
        // FMA operand-order distinction with src1=v1([2,3..]), vs2=v2([4,-5..]), init vd=[5,6..]
        // v11 = vfmadd.vv (src1 * vd + vs2) => [2*5+4 = 14, 3*6+(-5) = 13, ...]
        // v12 = vfmacc.vv (src1 * vs2 + vd) => [2*4+5 = 13, 3*(-5)+6 = -9, ...]
        enc_vle(11, 13, WIDTH_32),
        enc_opv(0x28, true, 2, 1, FUNCT3_OPFVV, 11),
        enc_vle(12, 13, WIDTH_32),
        enc_opv(0x2C, true, 2, 1, FUNCT3_OPFVV, 12),
        // vfnmadd.vf / vfmsub.vv / vfnmsub.vf / vfnmacc.vv / vfmsac.vf / vfnmsac.vv
        enc_vle(13, 13, WIDTH_32),
        enc_opv(0x29, true, 2, 1, FUNCT3_OPFVF, 13), // -(10*5)-4 = -54
        enc_vle(14, 13, WIDTH_32),
        enc_opv(0x2A, true, 2, 1, FUNCT3_OPFVV, 14), // +(2*5)-4 = 6
        enc_vle(15, 13, WIDTH_32),
        enc_opv(0x2B, true, 2, 1, FUNCT3_OPFVF, 15), // -(10*5)+4 = -46
        enc_vle(16, 13, WIDTH_32),
        enc_opv(0x2D, true, 2, 1, FUNCT3_OPFVV, 16), // -(2*4)-5 = -13
        enc_vle(17, 13, WIDTH_32),
        enc_opv(0x2E, true, 2, 1, FUNCT3_OPFVF, 17), // +(10*4)-5 = 35
        enc_vle(18, 13, WIDTH_32),
        enc_opv(0x2F, true, 2, 1, FUNCT3_OPFVV, 18), // -(2*4)+5 = -3
        // Store outputs
        enc_vse(4, 14, WIDTH_32),
        enc_vse(5, 15, WIDTH_32),
        enc_vse(6, 16, WIDTH_32),
        enc_vse(7, 17, WIDTH_32),
        enc_vse(8, 18, WIDTH_32),
        enc_vse(9, 19, WIDTH_32),
        enc_vse(10, 20, WIDTH_32),
        enc_vse(11, 21, WIDTH_32),
        enc_vse(12, 22, WIDTH_32),
        enc_vse(13, 23, WIDTH_32),
        enc_vse(14, 24, WIDTH_32),
        enc_vse(15, 25, WIDTH_32),
        enc_vse(16, 26, WIDTH_32),
        enc_vse(17, 27, WIDTH_32),
        enc_vse(18, 28, WIDTH_32),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    let qnan_payload = 0x7FC0_1234u32;
    let neg_zero = 0x8000_0000u32;
    let pos_zero = 0x0000_0000u32;
    write_f32_slice(
        &ram,
        0x1000,
        &[2.0f32.to_bits(), 3.0f32.to_bits(), neg_zero, qnan_payload],
    );
    write_f32_slice(
        &ram,
        0x1020,
        &[
            4.0f32.to_bits(),
            (-5.0f32).to_bits(),
            pos_zero,
            7.0f32.to_bits(),
        ],
    );
    write_f32_slice(
        &ram,
        0x1040,
        &[
            5.0f32.to_bits(),
            6.0f32.to_bits(),
            1.0f32.to_bits(),
            2.0f32.to_bits(),
        ],
    );
    core.state_mut().fpr.write_u32(1, 10.0f32.to_bits());
    core.state_mut().fpr.write_u32(2, (-3.0f32).to_bits());
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..15u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 16;
    }

    step_n(&mut core, code.len());
    assert_eq!(
        core.state().fcsr.flags_bits(),
        DZ | NX,
        "10/3 (NX) and 10/-0.0 (DZ)"
    );
    assert_eq!(mstatus_fs(&core), mstatus::FS_DIRTY);

    let out_add = read_u32_slice(&ram, 0x2000, 4);
    assert_eq!(
        out_add,
        vec![
            6.0f32.to_bits(),
            (-2.0f32).to_bits(),
            pos_zero, // -0.0 + +0.0 under RNE = +0.0
            CANONICAL_NAN_F32,
        ]
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2010, 2),
        vec![6.0f32.to_bits(), 15.0f32.to_bits()]
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2020, 3),
        vec![5.0f32.to_bits(), (10.0f32 / 3.0f32).to_bits(), 0xFF80_0000]
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2030, 4),
        vec![
            2.0f32.to_bits(),
            (-5.0f32).to_bits(),
            neg_zero,
            7.0f32.to_bits()
        ] // vfmin: -0.0 < +0.0, one NaN -> 7.0
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2040, 4),
        vec![
            4.0f32.to_bits(),
            5.0f32.to_bits(),
            neg_zero,
            7.0f32.to_bits()
        ] // vfsgnj
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2050, 2),
        vec![4.0f32.to_bits(), 5.0f32.to_bits()] // vfsgnjn with -3.0 (+sign)
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2060, 4),
        vec![
            4.0f32.to_bits(),
            (-5.0f32).to_bits(),
            neg_zero,
            7.0f32.to_bits()
        ] // vfsgnjx
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2070, 2),
        vec![14.0f32.to_bits(), 13.0f32.to_bits()]
    ); // vfmadd
    assert_eq!(
        read_u32_slice(&ram, 0x2080, 2),
        vec![13.0f32.to_bits(), (-9.0f32).to_bits()]
    ); // vfmacc
    assert_eq!(read_u32_slice(&ram, 0x2090, 1), vec![(-54.0f32).to_bits()]); // vfnmadd
    assert_eq!(read_u32_slice(&ram, 0x20A0, 1), vec![6.0f32.to_bits()]); // vfmsub
    assert_eq!(read_u32_slice(&ram, 0x20B0, 1), vec![(-46.0f32).to_bits()]); // vfnmsub
    assert_eq!(read_u32_slice(&ram, 0x20C0, 1), vec![(-13.0f32).to_bits()]); // vfnmacc
    assert_eq!(read_u32_slice(&ram, 0x20D0, 1), vec![35.0f32.to_bits()]); // vfmsac
    assert_eq!(read_u32_slice(&ram, 0x20E0, 1), vec![(-3.0f32).to_bits()]); // vfnmsac

    // Now test SEW=64 (vl=2) for vfadd.vv, vfsub.vf, vfmax.vv, vfmadd.vv, vfmacc.vf
    let code64 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)), // SEW=64, LMUL=1
        enc_vle(1, 11, WIDTH_64),
        enc_vle(2, 12, WIDTH_64),
        enc_vle(3, 13, WIDTH_64),
        enc_opv(0x00, true, 2, 1, FUNCT3_OPFVV, 4), // vfadd
        enc_opv(0x02, true, 2, 1, FUNCT3_OPFVF, 5), // vfsub.vf
        enc_opv(0x06, true, 2, 1, FUNCT3_OPFVV, 6), // vfmax
        enc_vle(7, 13, WIDTH_64),
        enc_opv(0x28, true, 2, 1, FUNCT3_OPFVV, 7), // vfmadd.vv
        enc_vle(8, 13, WIDTH_64),
        enc_opv(0x2C, true, 2, 1, FUNCT3_OPFVF, 8), // vfmacc.vf
        enc_vse(4, 14, WIDTH_64),
        enc_vse(5, 15, WIDTH_64),
        enc_vse(6, 16, WIDTH_64),
        enc_vse(7, 17, WIDTH_64),
        enc_vse(8, 18, WIDTH_64),
    ];
    let (mut core64, ram64) = setup_core(
        &code64,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f64_slice(&ram64, 0x1000, &[2.5f64.to_bits(), 0x8000_0000_0000_0000]);
    write_f64_slice(&ram64, 0x1020, &[10.0f64.to_bits(), 0]);
    write_f64_slice(&ram64, 0x1040, &[4.0f64.to_bits(), 1.0f64.to_bits()]);
    core64
        .state_mut()
        .fpr
        .write(1, Fpr::from_bits(3.0f64.to_bits()));
    core64.state_mut().regs[10] = 2;
    core64.state_mut().regs[11] = RAM_BASE + 0x1000;
    core64.state_mut().regs[12] = RAM_BASE + 0x1020;
    core64.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..5u64 {
        core64.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 16;
    }
    step_n(&mut core64, code64.len());
    assert_eq!(
        read_u64_slice(&ram64, 0x2000, 2),
        vec![12.5f64.to_bits(), 0]
    );
    assert_eq!(
        read_u64_slice(&ram64, 0x2010, 2),
        vec![7.0f64.to_bits(), (-3.0f64).to_bits()]
    );
    assert_eq!(
        read_u64_slice(&ram64, 0x2020, 2),
        vec![10.0f64.to_bits(), 0]
    ); // vfmax(-0.0, +0.0) = +0.0
    assert_eq!(read_u64_slice(&ram64, 0x2030, 1), vec![20.0f64.to_bits()]); // 2.5*4 + 10 = 20
    assert_eq!(read_u64_slice(&ram64, 0x2040, 1), vec![34.0f64.to_bits()]); // 3*10 + 4 = 34
}

#[test]
fn widening_fp_alu_fma_and_highest_part_overlap() {
    // VLEN=128, SEW=32, LMUL=1 => vl=4 (widening destination uses 2 registers).
    let code = vec![
        // Load wide accumulator v12..v13 at SEW=64, LMUL=2, vl=4
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 1)),
        enc_vle(12, 13, WIDTH_64),
        enc_vle(14, 13, WIDTH_64),
        enc_vle(16, 13, WIDTH_64),
        enc_vle(18, 13, WIDTH_64),
        // Switch to SEW=32, LMUL=1, vl=4
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vle(1, 11, WIDTH_32), // v1 = [1.5, 2.5, -3.0, 4.0]
        enc_vle(3, 12, WIDTH_32), // v3 = [10.0, 20.0, 30.0, 40.0] (also test highest-part overlap v2..v3 with v3!)
        // vfwadd.vv v4, v3, v1
        enc_opv(0x30, true, 3, 1, FUNCT3_OPFVV, 4),
        // vfwsub.wf v6, v14, f1 (f1 = 2.0f32)
        enc_opv(0x36, true, 14, 1, FUNCT3_OPFVF, 6),
        // vfwmul.vv v8, v3, v1
        enc_opv(0x38, true, 3, 1, FUNCT3_OPFVV, 8),
        // vfwmacc.vv v12, v1, v3 -> v1*v3 + v12
        enc_opv(0x3C, true, 3, 1, FUNCT3_OPFVV, 12),
        // vfwnmsac.vf v16, f1, v3 -> -(f1*v3) + v16
        enc_opv(0x3F, true, 3, 1, FUNCT3_OPFVF, 16),
        // Legal highest-part overlap: vfwadd.vv v2, v3, v1 (vd=v2..v3, vs2=v3)
        enc_opv(0x30, true, 3, 1, FUNCT3_OPFVV, 2),
        // Store at SEW=64, LMUL=2
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 1)),
        enc_vse(4, 14, WIDTH_64),
        enc_vse(6, 15, WIDTH_64),
        enc_vse(8, 16, WIDTH_64),
        enc_vse(12, 17, WIDTH_64),
        enc_vse(16, 18, WIDTH_64),
        enc_vse(2, 19, WIDTH_64),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f32_slice(
        &ram,
        0x1000,
        &[
            1.5f32.to_bits(),
            2.5f32.to_bits(),
            (-3.0f32).to_bits(),
            4.0f32.to_bits(),
        ],
    );
    write_f32_slice(
        &ram,
        0x1020,
        &[
            10.0f32.to_bits(),
            20.0f32.to_bits(),
            30.0f32.to_bits(),
            40.0f32.to_bits(),
        ],
    );
    write_f64_slice(
        &ram,
        0x1040,
        &[
            1.0f64.to_bits(),
            2.0f64.to_bits(),
            3.0f64.to_bits(),
            4.0f64.to_bits(),
        ],
    );
    core.state_mut().fpr.write_u32(1, 2.0f32.to_bits());
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..6u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 32;
    }

    step_n(&mut core, code.len());
    let exp_add = vec![
        11.5f64.to_bits(),
        22.5f64.to_bits(),
        27.0f64.to_bits(),
        44.0f64.to_bits(),
    ];
    assert_eq!(read_u64_slice(&ram, 0x2000, 4), exp_add);
    assert_eq!(
        read_u64_slice(&ram, 0x2020, 4),
        vec![
            (-1.0f64).to_bits(),
            0.0f64.to_bits(),
            1.0f64.to_bits(),
            2.0f64.to_bits()
        ]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x2040, 4),
        vec![
            15.0f64.to_bits(),
            50.0f64.to_bits(),
            (-90.0f64).to_bits(),
            160.0f64.to_bits()
        ]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x2060, 4),
        vec![
            16.0f64.to_bits(),
            52.0f64.to_bits(),
            (-87.0f64).to_bits(),
            164.0f64.to_bits()
        ]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x2080, 4),
        vec![
            (-19.0f64).to_bits(),
            (-38.0f64).to_bits(),
            (-57.0f64).to_bits(),
            (-76.0f64).to_bits()
        ]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x20A0, 4),
        exp_add,
        "legal highest-part overlap must not corrupt elements 2..4"
    );
}

#[test]
fn unary_sqrt_rsqrt7_rec7_and_classify() {
    // Test vfsqrt.v, vfrsqrt7.v, vfrec7.v (including special cases + frm-dependent overflow + subnormal), vfclass.v
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1, vl=4
        enc_vle(1, 11, WIDTH_32),                           // [4.0, 2.0, -0.0, -1.0]
        enc_opv(0x13, true, 1, 0, FUNCT3_OPFVV, 2),         // vfsqrt.v
        enc_opv(0x13, true, 1, 4, FUNCT3_OPFVV, 3),         // vfrsqrt7.v
        enc_opv(0x13, true, 1, 5, FUNCT3_OPFVV, 4),         // vfrec7.v
        enc_opv(0x13, true, 1, 16, FUNCT3_OPFVV, 5),        // vfclass.v
        enc_vse(2, 12, WIDTH_32),
        enc_vse(3, 13, WIDTH_32),
        enc_vse(4, 14, WIDTH_32),
        enc_vse(5, 15, WIDTH_32),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f32_slice(
        &ram,
        0x1000,
        &[
            4.0f32.to_bits(),
            2.0f32.to_bits(),
            0x8000_0000, // -0.0
            (-1.0f32).to_bits(),
        ],
    );
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;
    core.state_mut().regs[13] = RAM_BASE + 0x2010;
    core.state_mut().regs[14] = RAM_BASE + 0x2020;
    core.state_mut().regs[15] = RAM_BASE + 0x2030;

    // Step through vle + vfsqrt
    step_n(&mut core, 3);
    assert_eq!(
        core.state().fcsr.flags_bits(),
        NV | NX,
        "vfsqrt(-1.0) raises NV and sqrt(2.0) raises NX"
    );
    core.state_mut().fcsr.clear_flags();

    // vfrsqrt7.v: -0.0 -> -inf (DZ), -1.0 -> canonical NaN (NV)
    step_n(&mut core, 1);
    assert_eq!(
        core.state().fcsr.flags_bits(),
        DZ | NV,
        "vfrsqrt7(-0.0, -1.0) raises DZ | NV"
    );
    core.state_mut().fcsr.clear_flags();

    // vfrec7.v: -0.0 -> -inf (DZ), finite non-zero -> no flags
    step_n(&mut core, 1);
    assert_eq!(core.state().fcsr.flags_bits(), DZ);
    core.state_mut().fcsr.clear_flags();

    // vfclass.v + stores
    step_n(&mut core, 5);
    assert_eq!(core.state().fcsr.flags_bits(), 0);

    let sqrt_out = read_u32_slice(&ram, 0x2000, 4);
    assert_eq!(
        sqrt_out,
        vec![
            2.0f32.to_bits(),
            2.0f32.sqrt().to_bits(),
            0x8000_0000,
            CANONICAL_NAN_F32
        ]
    );

    let rsqrt7_out = read_u32_slice(&ram, 0x2010, 4);
    let rsqrt_4 = f32::from_bits(rsqrt7_out[0]);
    assert!(((rsqrt_4 - 0.5) / 0.5).abs() < (1.0 / 128.0));
    let rsqrt_2 = f32::from_bits(rsqrt7_out[1]);
    let exact_rsqrt_2 = 1.0f32 / 2.0f32.sqrt();
    assert!(((rsqrt_2 - exact_rsqrt_2) / exact_rsqrt_2).abs() < (1.0 / 128.0));
    assert_eq!(rsqrt7_out[2], 0xFF80_0000); // -inf
    assert_eq!(rsqrt7_out[3], CANONICAL_NAN_F32);

    let rec7_out = read_u32_slice(&ram, 0x2020, 4);
    let rec_4 = f32::from_bits(rec7_out[0]);
    assert!(((rec_4 - 0.25) / 0.25).abs() < (1.0 / 128.0));
    let rec_2 = f32::from_bits(rec7_out[1]);
    assert!(((rec_2 - 0.5) / 0.5).abs() < (1.0 / 128.0));
    assert_eq!(rec7_out[2], 0xFF80_0000); // -inf
    let rec_neg1 = f32::from_bits(rec7_out[3]);
    assert!(((rec_neg1 - (-1.0)) / (-1.0)).abs() < (1.0 / 128.0));

    let class_out = read_u32_slice(&ram, 0x2030, 4);
    assert_eq!(class_out, vec![1 << 6, 1 << 6, 1 << 3, 1 << 1]);

    // Test vfrec7.v frm-dependent overflow (subnormal < 2^-128) & subnormal output (exp >= 253)
    // and SEW=64 vfclass + vfrsqrt7 + vfrec7
    let code_rec7_ovf = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, vl=4
        enc_vle(1, 11, WIDTH_32),
        enc_opv(0x13, true, 1, 5, FUNCT3_OPFVV, 2), // vfrec7.v (RTZ)
        enc_opv(0x13, true, 1, 5, FUNCT3_OPFVV, 3), // vfrec7.v (RNE)
        enc_opv(0x13, true, 1, 5, FUNCT3_OPFVV, 4), // vfrec7.v (RDN)
        enc_vse(2, 12, WIDTH_32),
        enc_vse(3, 13, WIDTH_32),
        enc_vse(4, 14, WIDTH_32),
    ];
    let (mut core2, ram2) = setup_core(
        &code_rec7_ovf,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f32_slice(
        &ram2,
        0x1000,
        &[
            0x0010_0000, // +subnormal (2^-129) -> overflow!
            0x8010_0000, // -subnormal (-2^-129) -> overflow!
            0x7E80_0000, // +2^126 (exp=253) -> exact subnormal 0x007F_8000, zero flags
            0x7F80_0000, // +inf -> +0.0
        ],
    );
    core2.state_mut().regs[10] = 4;
    core2.state_mut().regs[11] = RAM_BASE + 0x1000;
    core2.state_mut().regs[12] = RAM_BASE + 0x2000;
    core2.state_mut().regs[13] = RAM_BASE + 0x2010;
    core2.state_mut().regs[14] = RAM_BASE + 0x2020;

    step_n(&mut core2, 2);
    core2.state_mut().fcsr.write_frm_bits(1); // RTZ
    step_n(&mut core2, 1);
    assert_eq!(core2.state().fcsr.flags_bits(), OF | NX);

    core2.state_mut().fcsr.clear_flags();
    core2.state_mut().fcsr.write_frm_bits(0); // RNE
    step_n(&mut core2, 1);

    core2.state_mut().fcsr.write_frm_bits(2); // RDN
    step_n(&mut core2, 4);

    assert_eq!(
        read_u32_slice(&ram2, 0x2000, 4),
        vec![0x7F7F_FFFF, 0xFF7F_FFFF, 0x007F_8000, 0x0000_0000] // RTZ -> ±FLT_MAX, subnormal 0x007F_8000
    );
    assert_eq!(
        read_u32_slice(&ram2, 0x2010, 2),
        vec![0x7F80_0000, 0xFF80_0000] // RNE -> ±inf
    );
    assert_eq!(
        read_u32_slice(&ram2, 0x2020, 2),
        vec![0x7F7F_FFFF, 0xFF80_0000] // RDN -> +FLT_MAX, -inf
    );

    // SEW=64 vfclass.v (all 10 classes), vfrsqrt7.v, vfrec7.v (including subnormal/overflow)
    let code64 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 2)), // SEW=64, LMUL=4, vl=8
        enc_vle(4, 11, WIDTH_64),
        enc_opv(0x13, true, 4, 16, FUNCT3_OPFVV, 8), // vfclass.v
        enc_opv(0x13, true, 4, 4, FUNCT3_OPFVV, 12), // vfrsqrt7.v
        enc_opv(0x13, true, 4, 5, FUNCT3_OPFVV, 16), // vfrec7.v
        enc_vse(8, 12, WIDTH_64),
        enc_vse(12, 13, WIDTH_64),
        enc_vse(16, 14, WIDTH_64),
    ];
    let (mut core64, ram64) = setup_core(
        &code64,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f64_slice(
        &ram64,
        0x1000,
        &[
            0xFFF0_0000_0000_0000, // -inf (bit 0)
            0x8000_0000_0000_0001, // -subnormal (bit 2)
            0x0000_0000_0000_0000, // +0.0 (bit 4)
            0x0000_0000_0000_0001, // +subnormal (bit 5)
            4.0f64.to_bits(),      // +normal (bit 6)
            0x7FF0_0000_0000_0000, // +inf (bit 7)
            0x7FF0_0000_0000_0001, // sNaN (bit 8)
            CANONICAL_NAN_F64,     // qNaN (bit 9)
        ],
    );
    core64.state_mut().regs[10] = 8;
    core64.state_mut().regs[11] = RAM_BASE + 0x1000;
    core64.state_mut().regs[12] = RAM_BASE + 0x2000;
    core64.state_mut().regs[13] = RAM_BASE + 0x2100;
    core64.state_mut().regs[14] = RAM_BASE + 0x2200;
    step_n(&mut core64, code64.len());

    assert_eq!(
        read_u64_slice(&ram64, 0x2000, 8),
        vec![
            1 << 0,
            1 << 2,
            1 << 4,
            1 << 5,
            1 << 6,
            1 << 7,
            1 << 8,
            1 << 9
        ]
    );
    let rsqrt64 = read_u64_slice(&ram64, 0x2100, 8);
    assert_eq!(rsqrt64[0], CANONICAL_NAN_F64);
    assert_eq!(rsqrt64[1], CANONICAL_NAN_F64);
    assert_eq!(rsqrt64[2], 0x7FF0_0000_0000_0000);
    assert!(f64::from_bits(rsqrt64[3]).is_finite() && f64::from_bits(rsqrt64[3]) > 0.0);
    assert!(((f64::from_bits(rsqrt64[4]) - 0.5) / 0.5).abs() < (1.0 / 128.0));
    assert_eq!(rsqrt64[5], 0);
    assert_eq!(rsqrt64[6], CANONICAL_NAN_F64);
    assert_eq!(rsqrt64[7], CANONICAL_NAN_F64);

    let rec64 = read_u64_slice(&ram64, 0x2200, 8);
    assert_eq!(rec64[0], 0x8000_0000_0000_0000); // -inf -> -0.0
    assert_eq!(rec64[1], 0xFFF0_0000_0000_0000); // -subnormal overflow (RNE) -> -inf
    assert_eq!(rec64[2], 0x7FF0_0000_0000_0000); // +0.0 -> +inf
    assert_eq!(rec64[3], 0x7FF0_0000_0000_0000); // +subnormal overflow (RNE) -> +inf
    assert!(((f64::from_bits(rec64[4]) - 0.25) / 0.25).abs() < (1.0 / 128.0));
    assert_eq!(rec64[5], 0);
    assert_eq!(rec64[6], CANONICAL_NAN_F64);
    assert_eq!(rec64[7], CANONICAL_NAN_F64);
}

#[test]
fn fp_compares_qnan_vs_snan_merge_moves_and_slides() {
    // Compares (vmfeq..vmfge), vfmerge.vfm, vfmv.v.f, vfmv.f.s, vfmv.s.f, vfslide1up/down
    // including NaN-boxing check on OPFVF at SEW=32 and vfmv.f.s NaN-boxing output!
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1, vl=4
        enc_vle(1, 11, WIDTH_32),                           // v1 = [1.0, -0.0, qNaN, sNaN]
        enc_vle(2, 12, WIDTH_32),                           // v2 = [1.0, +0.0, 2.0, 3.0]
        enc_vlm(0, 13),                                     // v0 = mask 0b0111 (lane 3 masked off!)
        // Masked compares: lane 3 (sNaN) is masked off -> NO NV from lane 3!
        // vmfeq.vv v0, v1, v2 (masked! vd == v0 is legal!) -> bits 0,1 = 1, bit 2 = 0 (qNaN, no NV!), bit 3 undisturbed
        enc_opv(0x18, false, 2, 1, FUNCT3_OPFVV, 0),
        // Unmasked vmflt.vv v4, v2, v1 (lane 2 has qNaN -> raises NV, returns 0; lane 3 has sNaN -> raises NV)
        enc_opv(0x1B, true, 1, 2, FUNCT3_OPFVV, 4),
        // vmfne.vf v5, v2, f1 (f1 is unboxed 0x0000_0000_3F80_0000 => treated as canonical NaN!)
        enc_opv(0x1C, true, 2, 1, FUNCT3_OPFVF, 5),
        // vmfgt.vf v6, v2, f2 (f2 is NaN-boxed 2.0) -> [0, 0, 0, 1]
        enc_opv(0x1D, true, 2, 2, FUNCT3_OPFVF, 6),
        // vmfge.vf v7, v2, f2 (f2 is NaN-boxed 2.0) -> [0, 0, 1, 1]
        enc_opv(0x1F, true, 2, 2, FUNCT3_OPFVF, 7),
        // vfmerge.vfm v8, v2, f1 (unboxed -> canonical NaN), v0
        enc_opv(0x17, false, 2, 1, FUNCT3_OPFVF, 8),
        // vfmv.v.f v9, f2 (NaN-boxed 2.0)
        enc_opv(0x17, true, 0, 2, FUNCT3_OPFVF, 9),
        // vfslide1up.vf v10, v2, f2
        enc_opv(0x0E, true, 2, 2, FUNCT3_OPFVF, 10),
        // vfslide1down.vf v2, v2, f2 (vd == vs2 legal!)
        enc_opv(0x0F, true, 2, 2, FUNCT3_OPFVF, 2),
        // vfmv.f.s f3, v1 -> writes NAN_BOX_MASK | 1.0f32.to_bits()
        enc_opv(0x10, true, 1, 0, FUNCT3_OPFVV, 3),
        // vfmv.s.f v11, f1 (unboxed -> writes canonical NaN to elem 0)
        enc_opv(0x10, true, 0, 1, FUNCT3_OPFVF, 11),
        enc_vsm(0, 14),
        enc_vsm(4, 15),
        enc_vsm(5, 16),
        enc_vsm(6, 17),
        enc_vsm(7, 18),
        enc_vse(8, 19, WIDTH_32),
        enc_vse(9, 20, WIDTH_32),
        enc_vse(10, 21, WIDTH_32),
        enc_vse(2, 22, WIDTH_32),
        enc_vse(11, 23, WIDTH_32),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    let qnan = 0x7FC0_0001u32;
    let snan = 0x7F80_0001u32;
    write_f32_slice(&ram, 0x1000, &[1.0f32.to_bits(), 0x8000_0000, qnan, snan]);
    write_f32_slice(
        &ram,
        0x1020,
        &[1.0f32.to_bits(), 0, 2.0f32.to_bits(), 3.0f32.to_bits()],
    );
    ram.lock().unwrap().write_byte(0x1040, 0b1000_0111).unwrap(); // bit 7=1 (tail), bit 3=0 (masked off), bits 0..2=1

    // f1: unboxed (upper 32 bits != 0xFFFF_FFFF) -> unbox_single_bits returns CANONICAL_NAN_F32!
    core.state_mut()
        .fpr
        .write(1, Fpr::from_bits(0x0000_0000_3F80_0000));
    core.state_mut().fpr.write_u32(2, 2.0f32.to_bits());
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..10u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 16;
    }

    // Load + mask + vmfeq.vv (masked, lane 3 sNaN masked off, lane 2 qNaN)
    step_n(&mut core, 5);
    assert_eq!(
        core.state().fcsr.flags_bits(),
        0,
        "vmfeq with qNaN and masked sNaN raises no NV"
    );
    assert_eq!(mstatus_fs(&core), mstatus::FS_INITIAL);

    // Unmasked vmflt.vv (raises NV on qNaN!)
    step_n(&mut core, 1);
    assert_eq!(
        core.state().fcsr.flags_bits(),
        NV,
        "vmflt raises NV on qNaN"
    );
    core.state_mut().fcsr.clear_flags();

    // vmfne.vf (unboxed scalar = canonical qNaN -> raises no NV, returns all 1s!)
    step_n(&mut core, 1);
    assert_eq!(core.state().fcsr.flags_bits(), 0);

    // vmfgt.vf, vmfge.vf, vfmerge.vfm, vfmv.v.f, vfslide1up.vf, vfslide1down.vf
    step_n(&mut core, 6);
    assert_eq!(mstatus_fs(&core), mstatus::FS_DIRTY); // dirty from earlier vmflt NV

    // Reset FS=Initial, VS=Initial to verify vfmv.f.s sets FS=Dirty and keeps VS=Initial when vstart=0!
    set_mstatus_fs_vs(&mut core, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core, 1); // vfmv.f.s f3, v1
    assert_eq!(
        core.state().fpr.read(3).bits(),
        NAN_BOX_MASK | u64::from(1.0f32.to_bits())
    );
    assert_eq!(mstatus_fs(&core), mstatus::FS_DIRTY);
    assert_eq!(mstatus_vs(&core), mstatus::VS_INITIAL);

    // Rest of instructions
    step_n(&mut core, code.len() - 14);

    assert_eq!(ram.lock().unwrap().read_byte(0x2000).unwrap(), 0b1000_0011); // vmfeq masked into v0
    assert_eq!(ram.lock().unwrap().read_byte(0x2010).unwrap() & 0xF, 0b0000); // vmflt
    assert_eq!(ram.lock().unwrap().read_byte(0x2020).unwrap() & 0xF, 0b1111); // vmfne vs NaN
    assert_eq!(ram.lock().unwrap().read_byte(0x2030).unwrap() & 0xF, 0b1000); // vmfgt vs 2.0
    assert_eq!(ram.lock().unwrap().read_byte(0x2040).unwrap() & 0xF, 0b1100); // vmfge vs 2.0
    assert_eq!(
        read_u32_slice(&ram, 0x2050, 4),
        vec![
            CANONICAL_NAN_F32,
            CANONICAL_NAN_F32,
            2.0f32.to_bits(),
            3.0f32.to_bits()
        ]
    ); // vfmerge (v0 was updated by vmfeq to 0b1000_0011, so lane 2 kept v2[2] = 2.0)
    assert_eq!(read_u32_slice(&ram, 0x2060, 4), vec![2.0f32.to_bits(); 4]); // vfmv.v.f
    assert_eq!(
        read_u32_slice(&ram, 0x2070, 4),
        vec![2.0f32.to_bits(), 1.0f32.to_bits(), 0, 2.0f32.to_bits()]
    ); // vfslide1up
    assert_eq!(
        read_u32_slice(&ram, 0x2080, 4),
        vec![0, 2.0f32.to_bits(), 3.0f32.to_bits(), 2.0f32.to_bits()]
    ); // vfslide1down (vd == vs2)
    assert_eq!(read_u32_slice(&ram, 0x2090, 1), vec![CANONICAL_NAN_F32]); // vfmv.s.f unboxed

    // Verify vfmv.s.f skips elem 0 for any vstart > 0 (RVV 1.0 §16.2), writes only for
    // vstart == 0 && vl > 0, does not dirty VS for vstart == 0 && vl == 0, and vfmv.f.s clears vstart.
    let code_mv = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vle(1, 11, WIDTH_32),
        enc_opv(0x10, true, 0, 2, FUNCT3_OPFVF, 1), // vfmv.s.f v1, f2 (vstart = 1 < vl=4 -> NO write!)
        enc_opv(0x10, true, 0, 3, FUNCT3_OPFVF, 1), // vfmv.s.f v1, f3 (vstart = 4 >= vl=4 -> NO write!)
        enc_opv(0x10, true, 1, 0, FUNCT3_OPFVV, 4), // vfmv.f.s f4, v1 (vstart = 2 -> clears vstart, reads 1.0!)
        enc_opv(0x10, true, 0, 2, FUNCT3_OPFVF, 1), // vfmv.s.f v1, f2 (vstart = 0, vl=4 -> writes 9.0!)
        enc_opv(0x10, true, 1, 0, FUNCT3_OPFVV, 5), // vfmv.f.s f5, v1 -> reads 9.0
        (0b11 << 30) | ((vtype_bits(false, false, 2, 0) & 0x3FF) << 20) | (0b111 << 12) | 0x57, // vsetivli x0, 0 -> vl = 0
        enc_opv(0x10, true, 0, 3, FUNCT3_OPFVF, 1), // vfmv.s.f v1, f3 (vstart = 0, vl=0 -> NO write, VS clean!)
        enc_opv(0x10, true, 1, 0, FUNCT3_OPFVV, 6), // vfmv.f.s f6, v1 -> still reads 9.0
    ];
    let (mut core_mv, ram_mv) = setup_core(
        &code_mv,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    write_f32_slice(
        &ram_mv,
        0x1000,
        &[
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            3.0f32.to_bits(),
            4.0f32.to_bits(),
        ],
    );
    core_mv.state_mut().fpr.write_u32(2, 9.0f32.to_bits());
    core_mv.state_mut().fpr.write_u32(3, 99.0f32.to_bits());
    core_mv.state_mut().regs[10] = 4;
    core_mv.state_mut().regs[11] = RAM_BASE + 0x1000;
    step_n(&mut core_mv, 2);

    write_vstart(&mut core_mv, 1);
    set_mstatus_fs_vs(&mut core_mv, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core_mv, 1);
    assert_eq!(read_vstart(&core_mv), 0);
    assert_eq!(
        mstatus_vs(&core_mv),
        mstatus::VS_DIRTY,
        "vfmv.s.f vstart=1 must dirty mstatus.VS when resetting vstart"
    );

    write_vstart(&mut core_mv, 4);
    set_mstatus_fs_vs(&mut core_mv, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core_mv, 1);
    assert_eq!(read_vstart(&core_mv), 0);
    assert_eq!(mstatus_vs(&core_mv), mstatus::VS_DIRTY);

    write_vstart(&mut core_mv, 2);
    set_mstatus_fs_vs(&mut core_mv, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core_mv, 1);
    assert_eq!(read_vstart(&core_mv), 0);
    assert_eq!(mstatus_vs(&core_mv), mstatus::VS_DIRTY);
    assert_eq!(mstatus_fs(&core_mv), mstatus::FS_DIRTY);
    assert_eq!(
        core_mv.state().fpr.read(4).bits(),
        NAN_BOX_MASK | u64::from(1.0f32.to_bits()),
        "vfmv.s.f with 0 < vstart < vl must NOT overwrite v1[0]"
    );

    // Positive control: vstart == 0, vl == 4 writes v1[0] = 9.0 and dirties VS.
    set_mstatus_fs_vs(&mut core_mv, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core_mv, 1);
    assert_eq!(mstatus_vs(&core_mv), mstatus::VS_DIRTY);
    step_n(&mut core_mv, 1);
    assert_eq!(
        core_mv.state().fpr.read(5).bits(),
        NAN_BOX_MASK | u64::from(9.0f32.to_bits())
    );

    // Positive control: vstart == 0, vl == 0 leaves v1[0] = 9.0 and VS Clean.
    step_n(&mut core_mv, 1); // vsetvli vl=0
    set_mstatus_fs_vs(&mut core_mv, mstatus::FS_INITIAL, mstatus::VS_CLEAN);
    step_n(&mut core_mv, 1); // vfmv.s.f v1, f3
    assert_eq!(mstatus_vs(&core_mv), mstatus::VS_CLEAN);
    step_n(&mut core_mv, 1); // vfmv.f.s f6, v1
    assert_eq!(
        core_mv.state().fpr.read(6).bits(),
        NAN_BOX_MASK | u64::from(9.0f32.to_bits())
    );
}

#[test]
fn fp_conversions_single_widening_narrowing_rod_rtz_and_overlaps() {
    // 1. Single-width vfcvt at SEW=32, widening vfwcvt at SEW=32 & SEW=16, narrowing vfncvt at SEW=32 & SEW=16
    let code = vec![
        // SEW=32, LMUL=1, vl=4
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vle(1, 11, WIDTH_32), // [2.6, -2.6, 1e20, NaN]
        enc_vle(2, 12, WIDTH_32), // [0, 1, 4294967295, 100] (u32/i32)
        // vfcvt.xu.f.v v3, v1 (under RDN -> [2, 0(NV), u32::MAX(NV), u32::MAX(NV)])
        enc_opv(0x12, true, 1, 0, FUNCT3_OPFVV, 3),
        // vfcvt.rtz.x.f.v v4, v1 (always RTZ -> [2, -2, i32::MAX(NV), i32::MAX(NV)])
        enc_opv(0x12, true, 1, 7, FUNCT3_OPFVV, 4),
        // vfcvt.f.x.v v5, v2
        enc_opv(0x12, true, 2, 3, FUNCT3_OPFVV, 5),
        // vfwcvt.f.f.v v6, v1 (widens f32 -> f64 in v6..v7)
        enc_opv(0x12, true, 1, 12, FUNCT3_OPFVV, 6),
        // vfwcvt.x.f.v v8, v1 (widens f32 -> i64 in v8..v9)
        enc_opv(0x12, true, 1, 9, FUNCT3_OPFVV, 8),
        // vfwcvt.f.xu.v v10, v2 (widens u32 -> f64 in v10..v11)
        enc_opv(0x12, true, 2, 10, FUNCT3_OPFVV, 10),
        enc_vse(3, 14, WIDTH_32),
        enc_vse(4, 15, WIDTH_32),
        enc_vse(5, 16, WIDTH_32),
        // Load f64 values into v12..v13 for narrowing tests (including ROD double-rounding immunity & tiny/overflow)
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 1)), // SEW=64, LMUL=2, vl=4
        enc_vle(12, 13, WIDTH_64),
        enc_vse(6, 17, WIDTH_64),
        enc_vse(8, 18, WIDTH_64),
        enc_vse(10, 19, WIDTH_64),
        // Narrowing at SEW=32, LMUL=1, vl=4
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        // vfncvt.f.f.w v20, v12 (RNE)
        enc_opv(0x12, true, 12, 20, FUNCT3_OPFVV, 20),
        // vfncvt.rod.f.f.w v12, v12 (legal lowest-part overlap vd == vs2!)
        enc_opv(0x12, true, 12, 21, FUNCT3_OPFVV, 12),
        enc_vse(20, 20, WIDTH_32),
        enc_vse(12, 21, WIDTH_32),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    core.state_mut().fcsr.write_frm_bits(2); // RDN
    write_f32_slice(
        &ram,
        0x1000,
        &[
            2.6f32.to_bits(),
            (-2.6f32).to_bits(),
            1e20f32.to_bits(),
            CANONICAL_NAN_F32,
        ],
    );
    write_f32_slice(&ram, 0x1020, &[0, 1, 0xFFFF_FFFF, 100]);
    // f64 inputs for narrowing:
    // 0: 1.0 + 2^-24 (exact halfway between 1.0f32 (even) and 1.0+2^-23 (odd)) -> RNE: 1.0, ROD: 1.0+2^-23 (0x3F80_0001)
    // 1: 2^-150 (smaller than f32 min subnormal) -> RNE: 0.0, ROD: smallest subnormal 0x0000_0001 (UF|NX)
    // 2: 2^128 (overflow f32) -> RNE: +inf (OF|NX), ROD: +FLT_MAX 0x7F7F_FFFF (OF|NX)
    // 3: 1.0 (exact) -> RNE: 1.0, ROD: 1.0 (no flags)
    write_f64_slice(
        &ram,
        0x1040,
        &[
            (1.0f64 + 2.0f64.powi(-24)).to_bits(),
            2.0f64.powi(-150).to_bits(),
            2.0f64.powi(128).to_bits(),
            1.0f64.to_bits(),
        ],
    );
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..8u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 32;
    }

    // Run through vfncvt.f.f.w under RNE (switch frm to 0 right before narrowing)
    step_n(&mut core, 18);
    core.state_mut().fcsr.write_frm_bits(0); // RNE
    core.state_mut().fcsr.clear_flags();
    step_n(&mut core, 1); // vfncvt.f.f.w
    assert_eq!(core.state().fcsr.flags_bits(), OF | UF | NX);
    core.state_mut().fcsr.clear_flags();

    // Run vfncvt.rod.f.f.w with frm = 6 (invalid frm must NOT trap on .rod!)
    core.state_mut().fcsr.write_frm_bits(6);
    step_n(&mut core, 1);
    assert_eq!(core.state().fcsr.flags_bits(), OF | UF | NX);
    step_n(&mut core, code.len() - 20);

    assert_eq!(
        read_u32_slice(&ram, 0x2000, 4),
        vec![2, 0, u32::MAX, u32::MAX] // vfcvt.xu.f.v under RDN
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2020, 4),
        vec![2, (-2i32) as u32, i32::MAX as u32, i32::MAX as u32] // vfcvt.rtz.x.f.v
    );
    assert_eq!(
        read_u32_slice(&ram, 0x2040, 4),
        vec![0, 1.0f32.to_bits(), (-1.0f32).to_bits(), 100.0f32.to_bits()]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x2060, 4),
        vec![
            (2.6f32 as f64).to_bits(),
            ((-2.6f32) as f64).to_bits(),
            (1e20f32 as f64).to_bits(),
            CANONICAL_NAN_F64,
        ]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x2080, 4),
        vec![2, (-3i64) as u64, i64::MAX as u64, i64::MAX as u64]
    );
    assert_eq!(
        read_u64_slice(&ram, 0x20A0, 4),
        vec![
            0,
            1.0f64.to_bits(),
            (u32::MAX as f64).to_bits(),
            100.0f64.to_bits()
        ]
    );
    assert_eq!(
        read_u32_slice(&ram, 0x20C0, 4),
        vec![1.0f32.to_bits(), 0, 0x7F80_0000, 1.0f32.to_bits()] // vfncvt.f.f.w RNE
    );
    assert_eq!(
        read_u32_slice(&ram, 0x20E0, 4),
        vec![0x3F80_0001, 0x0000_0001, 0x7F7F_FFFF, 1.0f32.to_bits()] // vfncvt.rod.f.f.w
    );

    // 2. SEW=16 integer <-> f32 widening/narrowing conversions:
    // vfwcvt.f.x.v (SEW=16 -> f32), vfwcvt.f.xu.v (SEW=16 -> f32),
    // vfncvt.x.f.w (f32 -> i16), vfncvt.rtz.xu.f.w (f32 -> u16)
    let code16 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=4
        enc_vle(1, 11, WIDTH_16),                           // [-32768, -1, 100, 32767]
        enc_opv(0x12, true, 1, 11, FUNCT3_OPFVV, 2),        // vfwcvt.f.x.v v2..v3, v1
        enc_opv(0x12, true, 1, 10, FUNCT3_OPFVV, 4),        // vfwcvt.f.xu.v v4..v5, v1
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)), // SEW=32, LMUL=2, vl=4
        enc_vle(6, 12, WIDTH_32),                           // [32767.6, -32768.6, -0.5, 65535.9]
        enc_vse(2, 13, WIDTH_32),
        enc_vse(4, 14, WIDTH_32),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)), // SEW=16, LMUL=1, vl=4
        enc_opv(0x12, true, 6, 17, FUNCT3_OPFVV, 8),        // vfncvt.x.f.w v8, v6 (RNE)
        enc_opv(0x12, true, 6, 22, FUNCT3_OPFVV, 9),        // vfncvt.rtz.xu.f.w v9, v6 (RTZ)
        enc_vse(8, 15, WIDTH_16),
        enc_vse(9, 16, WIDTH_16),
    ];
    let (mut core16, ram16) = setup_core(
        &code16,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    {
        let mut m = ram16.lock().unwrap();
        for (idx, val) in [0x8000u16, 0xFFFF, 100, 0x7FFF].iter().enumerate() {
            m.write_half(0x1000 + (idx as u64) * 2, *val).unwrap();
        }
    }
    write_f32_slice(
        &ram16,
        0x1020,
        &[
            32767.6f32.to_bits(),
            (-32768.6f32).to_bits(),
            (-0.5f32).to_bits(),
            65535.9f32.to_bits(),
        ],
    );
    core16.state_mut().regs[10] = 4;
    core16.state_mut().regs[11] = RAM_BASE + 0x1000;
    core16.state_mut().regs[12] = RAM_BASE + 0x1020;
    core16.state_mut().regs[13] = RAM_BASE + 0x2000;
    core16.state_mut().regs[14] = RAM_BASE + 0x2020;
    core16.state_mut().regs[15] = RAM_BASE + 0x2040;
    core16.state_mut().regs[16] = RAM_BASE + 0x2060;

    step_n(&mut core16, code16.len());
    assert_eq!(core16.state().fcsr.flags_bits(), NV | NX);
    assert_eq!(
        read_u32_slice(&ram16, 0x2000, 4),
        vec![
            (-32768.0f32).to_bits(),
            (-1.0f32).to_bits(),
            100.0f32.to_bits(),
            32767.0f32.to_bits()
        ]
    );
    assert_eq!(
        read_u32_slice(&ram16, 0x2020, 4),
        vec![
            32768.0f32.to_bits(),
            65535.0f32.to_bits(),
            100.0f32.to_bits(),
            32767.0f32.to_bits()
        ]
    );
    assert_eq!(
        read_u16_slice(&ram16, 0x2040, 4),
        vec![0x7FFF, 0x8000, 0, 0x7FFF] // RNE: 32767.6->32768 (NV->0x7FFF), -32768.6->-32769 (NV->0x8000), -0.5->0, 65535.9->0x7FFF
    );
    assert_eq!(
        read_u16_slice(&ram16, 0x2060, 4),
        vec![32767, 0, 0, 65535] // RTZ u16: -32768.6->0(NV), -0.5->0(NX), 65535.9->65535(NX)
    );
}

#[test]
fn fp_reductions_single_widening_vl0_all_masked_and_vstart_trap() {
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1, vl=4
        enc_vle(2, 11, WIDTH_32),                           // v2 = [1e16, -1e16, 1.0, 2.5]
        enc_vle(1, 12, WIDTH_32),                           // v1 = [0.0, ...]
        enc_vlm(0, 13),                                     // v0 = 0b0000 (all masked off!)
        // 1) Masked vfredosum.vs v0, v2, v1, v0.t (vd == 0 legal; all masked off => copies v1[0] bit-for-bit, no flags!)
        enc_opv(0x03, false, 2, 1, FUNCT3_OPFVV, 0),
        // 2) Unmasked vfredosum.vs v3, v2, v1 => (((0.0 + 1e16) + -1e16) + 1.0) + 2.5 = 3.5!
        enc_opv(0x03, true, 2, 1, FUNCT3_OPFVV, 3),
        // 3) Unmasked vfredusum.vs v4, v2, v1 => 3.5
        enc_opv(0x01, true, 2, 1, FUNCT3_OPFVV, 4),
        // 4) Unmasked vfredmin.vs v5, v2, v1 => -1e16
        enc_opv(0x05, true, 2, 1, FUNCT3_OPFVV, 5),
        // 5) Unmasked vfredmax.vs v6, v2, v1 => 1e16
        enc_opv(0x07, true, 2, 1, FUNCT3_OPFVV, 6),
        // 6) Widening vfwredosum.vs v7, v2, v8 (v8[0] = 0.0f64)
        enc_opv(0x33, true, 2, 8, FUNCT3_OPFVV, 7),
        // 7) vl == 0 test: vsetvli x0, x20 (x20=0 -> vl=0) -> vfredosum.vs v6, v2, v1 preserves v6[0] = 1e16!
        enc_vsetvli(0, 20, vtype_bits(false, false, 2, 0)),
        enc_opv(0x03, true, 2, 1, FUNCT3_OPFVV, 6),
        // Store results
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vse(0, 14, WIDTH_32),
        enc_vse(3, 15, WIDTH_32),
        enc_vse(4, 16, WIDTH_32),
        enc_vse(5, 17, WIDTH_32),
        enc_vse(6, 18, WIDTH_32),
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)),
        enc_vse(7, 19, WIDTH_64),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    write_f32_slice(
        &ram,
        0x1000,
        &[
            1e16f32.to_bits(),
            (-1e16f32).to_bits(),
            1.0f32.to_bits(),
            2.5f32.to_bits(),
        ],
    );
    // Use a non-canonical qNaN payload in v1[0] initially? Actually test bit-for-bit copy when all masked off:
    // Use -0.0 in v1[0] so unmasked addition with +1e16 produces +something, while all-masked-off preserves -0.0!
    write_f32_slice(&ram, 0x1020, &[0x8000_0000, 0, 0, 0]);
    ram.lock().unwrap().write_byte(0x1040, 0x00).unwrap();
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..6u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 16;
    }

    // Through masked vfredosum (all masked off)
    step_n(&mut core, 5);
    assert_eq!(core.state().fcsr.flags_bits(), 0);
    assert_eq!(mstatus_fs(&core), mstatus::FS_INITIAL);

    // Unmasked vfredosum, vfredusum, vfredmin, vfredmax, vfwredosum
    step_n(&mut core, 5);
    assert_eq!(core.state().fcsr.flags_bits(), 0);
    core.state_mut().fcsr.clear_flags();

    // vl == 0 test: reset VS=Initial, FS=Initial and check vfredosum with vl=0 preserves VS=Initial, FS=Initial, v6[0]
    step_n(&mut core, 1); // vsetvli vl=0
    assert_eq!(read_vl(&core), 0);
    set_mstatus_fs_vs(&mut core, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core, 1); // vfredosum with vl=0
    assert_eq!(mstatus_fs(&core), mstatus::FS_INITIAL);
    assert_eq!(mstatus_vs(&core), mstatus::VS_INITIAL);
    assert_eq!(core.state().fcsr.flags_bits(), 0);

    step_n(&mut core, code.len() - 12);

    assert_eq!(read_u32_slice(&ram, 0x2000, 1), vec![0x8000_0000]); // all-masked-off preserved -0.0 bit-for-bit!
    assert_eq!(read_u32_slice(&ram, 0x2010, 1), vec![3.5f32.to_bits()]); // (0 + 1e16 - 1e16) + 1.0 + 2.5 = 3.5!
    assert_eq!(read_u32_slice(&ram, 0x2020, 1), vec![3.5f32.to_bits()]);
    assert_eq!(read_u32_slice(&ram, 0x2030, 1), vec![(-1e16f32).to_bits()]);
    assert_eq!(read_u32_slice(&ram, 0x2040, 1), vec![1e16f32.to_bits()]);
    assert_eq!(read_u64_slice(&ram, 0x2050, 1), vec![3.5f64.to_bits()]);

    // Widening reduction with LMUL=8 is legal (vs2 = v8..v15, non-LMUL-aligned vd=v1, vs1=v2)
    let code_lmul8 = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 3)), // SEW=32, LMUL=8
        enc_opv(0x33, true, 8, 2, FUNCT3_OPFVV, 1),         // vfwredosum.vs v1, v8, v2
    ];
    let (mut core_l8, _) = setup_core(
        &code_lmul8,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    core_l8.state_mut().regs[10] = 32;
    step_n(&mut core_l8, 2);

    // vstart != 0 traps IllegalInstruction on FP reductions
    let code_trap = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_opv(0x03, true, 2, 1, FUNCT3_OPFVV, 3),
    ];
    let (mut core_t, _) = setup_core(
        &code_trap,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    core_t.state_mut().regs[10] = 4;
    step_n(&mut core_t, 1);
    write_vstart(&mut core_t, 1);
    let t = core_t.step_transition(false);
    let StepOutcome::TrapEntered(trap) = t.outcome else {
        panic!("expected trap for vstart != 0 on FP reduction");
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::IllegalInstruction)
    );
    assert_eq!(read_vstart(&core_t), 1);
}

#[test]
fn gating_frm_validation_active_fflags_and_descriptor_claims() {
    let assert_illegal = |fs: u64, vs: u64, frm: u8, vtype_val: u64, instr: u32| {
        let code = if (vtype_val & VTYPE_VILL) == 0 {
            vec![enc_vsetvli(0, 10, vtype_val as u32), instr]
        } else {
            vec![instr]
        };
        let (mut c, _) = setup_core(
            &code,
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            128,
            0x4000,
        );
        c.state_mut().regs[10] = 4;
        if (vtype_val & VTYPE_VILL) == 0 {
            step_n(&mut c, 1);
        }
        set_mstatus_fs_vs(&mut c, fs, vs);
        c.state_mut().fcsr.write_frm_bits(frm);
        c.state_mut().fcsr.write_flags_bits(NX);
        if vs != mstatus::VS_OFF {
            write_vstart(&mut c, 1);
        }
        let t = c.step_transition(false);
        let StepOutcome::TrapEntered(trap) = t.outcome else {
            panic!("expected IllegalInstruction for {instr:#010x} (fs={fs:#x}, vs={vs:#x}, frm={frm}), got {:?}", t.outcome);
        };
        assert_eq!(
            trap.cause,
            Trap::Exception(ExceptionCause::IllegalInstruction)
        );
        assert_eq!(trap.mtval, u64::from(instr));
        assert_eq!(c.state().fcsr.flags_bits(), NX, "trap must preserve fflags");
        if vs != mstatus::VS_OFF {
            assert_eq!(read_vstart(&c), 1, "trap must preserve vstart");
        }
    };

    let vtype32 = u64::from(vtype_bits(false, false, 2, 0));
    let vtype16 = u64::from(vtype_bits(false, false, 1, 0));
    let vtype64 = u64::from(vtype_bits(false, false, 3, 0));

    // Dual mstatus.FS == Off and mstatus.VS == Off gating on FP instructions including moves/sign/classify/slide
    for instr in [
        enc_opv(0x00, true, 2, 1, FUNCT3_OPFVV, 3),  // vfadd.vv
        enc_opv(0x08, true, 2, 1, FUNCT3_OPFVV, 3),  // vfsgnj.vv
        enc_opv(0x13, true, 2, 16, FUNCT3_OPFVV, 3), // vfclass.v
        enc_opv(0x10, true, 2, 0, FUNCT3_OPFVV, 3),  // vfmv.f.s
        enc_opv(0x10, true, 0, 1, FUNCT3_OPFVF, 3),  // vfmv.s.f
        enc_opv(0x17, false, 2, 1, FUNCT3_OPFVF, 3), // vfmerge.vfm
        enc_opv(0x17, true, 0, 1, FUNCT3_OPFVF, 3),  // vfmv.v.f
        enc_opv(0x0E, true, 2, 1, FUNCT3_OPFVF, 3),  // vfslide1up.vf
    ] {
        assert_illegal(mstatus::FS_OFF, mstatus::VS_INITIAL, 0, vtype32, instr);
        assert_illegal(mstatus::FS_INITIAL, mstatus::VS_OFF, 0, vtype32, instr);
    }

    // Invalid frm >= 5 traps on rounding instructions (including vfrec7.v!)
    for instr in [
        enc_opv(0x00, true, 2, 1, FUNCT3_OPFVV, 3), // vfadd.vv
        enc_opv(0x28, true, 2, 1, FUNCT3_OPFVV, 3), // vfmadd.vv
        enc_opv(0x13, true, 2, 0, FUNCT3_OPFVV, 3), // vfsqrt.v
        enc_opv(0x13, true, 2, 5, FUNCT3_OPFVV, 3), // vfrec7.v
        enc_opv(0x12, true, 2, 1, FUNCT3_OPFVV, 3), // vfcvt.x.f.v
        enc_opv(0x30, true, 2, 1, FUNCT3_OPFVV, 4), // vfwadd.vv
    ] {
        assert_illegal(mstatus::FS_INITIAL, mstatus::VS_INITIAL, 5, vtype32, instr);
        assert_illegal(mstatus::FS_INITIAL, mstatus::VS_INITIAL, 7, vtype32, instr);
    }

    // Non-rounding instructions MUST NOT trap on frm >= 5!
    let non_rounding = vec![
        enc_vsetvli(0, 10, vtype32 as u32),
        enc_opv(0x08, true, 2, 1, FUNCT3_OPFVV, 3), // vfsgnj.vv
        enc_opv(0x04, true, 2, 1, FUNCT3_OPFVV, 3), // vfmin.vv
        enc_opv(0x06, true, 2, 1, FUNCT3_OPFVV, 3), // vfmax.vv
        enc_opv(0x18, true, 2, 1, FUNCT3_OPFVV, 0), // vmfeq.vv
        enc_opv(0x1B, true, 2, 1, FUNCT3_OPFVV, 0), // vmflt.vv
        enc_opv(0x13, true, 2, 16, FUNCT3_OPFVV, 3), // vfclass.v
        enc_opv(0x13, true, 2, 4, FUNCT3_OPFVV, 3), // vfrsqrt7.v
        enc_opv(0x17, false, 2, 1, FUNCT3_OPFVF, 3), // vfmerge.vfm
        enc_opv(0x17, true, 0, 1, FUNCT3_OPFVF, 3), // vfmv.v.f
        enc_opv(0x10, true, 2, 0, FUNCT3_OPFVV, 3), // vfmv.f.s
        enc_opv(0x10, true, 0, 1, FUNCT3_OPFVF, 3), // vfmv.s.f
        enc_opv(0x0E, true, 2, 1, FUNCT3_OPFVF, 3), // vfslide1up.vf
        enc_opv(0x0F, true, 2, 1, FUNCT3_OPFVF, 3), // vfslide1down.vf
        enc_opv(0x05, true, 2, 1, FUNCT3_OPFVV, 3), // vfredmin.vs
        enc_opv(0x07, true, 2, 1, FUNCT3_OPFVV, 3), // vfredmax.vs
        enc_opv(0x12, true, 2, 7, FUNCT3_OPFVV, 3), // vfcvt.rtz.x.f.v
        enc_opv(0x12, true, 2, 15, FUNCT3_OPFVV, 4), // vfwcvt.rtz.x.f.v
        enc_opv(0x12, true, 2, 23, FUNCT3_OPFVV, 6), // vfncvt.rtz.x.f.w
        enc_opv(0x12, true, 2, 21, FUNCT3_OPFVV, 6), // vfncvt.rod.f.f.w
    ];
    let (mut core_nr, _) = setup_core(
        &non_rounding,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    core_nr.state_mut().regs[10] = 4;
    core_nr.state_mut().fcsr.write_frm_bits(6);
    step_n(&mut core_nr, non_rounding.len());

    // Illegal SEW=16 for vfadd / vfwadd / vfwcvt.f.f.v, illegal SEW=64 for widening, illegal overlaps
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype16,
        enc_opv(0x00, true, 2, 1, FUNCT3_OPFVV, 3),
    );
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype16,
        enc_opv(0x12, true, 2, 12, FUNCT3_OPFVV, 4),
    );
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype64,
        enc_opv(0x30, true, 2, 1, FUNCT3_OPFVV, 4),
    );
    // Widening lowest-part overlap illegal at LMUL=1 (`vd=v2`, `vs2=v2`)
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype32,
        enc_opv(0x30, true, 2, 1, FUNCT3_OPFVV, 2),
    );
    // vfslide1up.vf `vd == vs2` illegal; masked `vd == 0` illegal
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype32,
        enc_opv(0x0E, true, 2, 1, FUNCT3_OPFVF, 2),
    );
    assert_illegal(
        mstatus::FS_INITIAL,
        mstatus::VS_INITIAL,
        0,
        vtype32,
        enc_opv(0x00, false, 2, 1, FUNCT3_OPFVV, 0),
    );

    // Prestart, masked-off, and tail sNaN / div-by-zero MUST NOT accrue fflags or dirty FS!
    let code_flags = vec![
        enc_vsetvli(0, 10, vtype32 as u32), // vl=2 (elements 2,3 are tail!)
        enc_vle(1, 11, WIDTH_32),           // [1.0, 2.0, sNaN, 1.0]
        enc_vle(2, 12, WIDTH_32),           // [1.0, 4.0, 1.0, 0.0]
        enc_vlm(0, 13),                     // v0 = 0b0010 (lane 0 masked off, lane 1 active!)
        enc_opv(0x20, false, 1, 2, FUNCT3_OPFVV, 3), // vfdiv.vv v3, v1, v2, v0.t (lane 1 = 2.0/4.0 = 0.5 exact!)
    ];
    let (mut core_fl, ram_fl) = setup_core(
        &code_flags,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    write_f32_slice(
        &ram_fl,
        0x1000,
        &[
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            0x7F80_0001,
            1.0f32.to_bits(),
        ],
    );
    write_f32_slice(
        &ram_fl,
        0x1020,
        &[1.0f32.to_bits(), 4.0f32.to_bits(), 1.0f32.to_bits(), 0],
    );
    ram_fl.lock().unwrap().write_byte(0x1040, 0b0010).unwrap();
    core_fl.state_mut().regs[10] = 2; // vl = 2
    core_fl.state_mut().regs[11] = RAM_BASE + 0x1000;
    core_fl.state_mut().regs[12] = RAM_BASE + 0x1020;
    core_fl.state_mut().regs[13] = RAM_BASE + 0x1040;
    step_n(&mut core_fl, 4);
    write_vstart(&mut core_fl, 1); // prestart lane 0 (plus lane 0 is masked off), tail lanes 2..4 have sNaN and 1/0!
    set_mstatus_fs_vs(&mut core_fl, mstatus::FS_INITIAL, mstatus::VS_INITIAL);
    step_n(&mut core_fl, 1);
    assert_eq!(core_fl.state().fcsr.flags_bits(), 0);
    assert_eq!(mstatus_fs(&core_fl), mstatus::FS_INITIAL);

    // Direct descriptor claim-membership tests excluding reserved vs1/vs2/vm and funct6!
    let ext = rvv_extension_128();
    let claims = &ext.descriptor().encodings;
    let is_claimed = |word: u32| claims.iter().any(|c| c.matches(word));

    // VFUNARY0: reserved vs1 (4, 5, 13, 24..=31) must NOT be claimed
    for vs1 in [4u32, 5, 13, 24, 31] {
        assert!(!is_claimed(enc_opv(0x12, true, 2, vs1, FUNCT3_OPFVV, 3)));
    }
    for vs1 in [
        0u32, 1, 2, 3, 6, 7, 8, 9, 10, 11, 12, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
    ] {
        assert!(is_claimed(enc_opv(0x12, true, 2, vs1, FUNCT3_OPFVV, 3)));
    }
    // VFUNARY1: reserved vs1 (1, 2, 3, 6..15, 17..31) must NOT be claimed
    for vs1 in [1u32, 2, 3, 6, 15, 17, 31] {
        assert!(!is_claimed(enc_opv(0x13, true, 2, vs1, FUNCT3_OPFVV, 3)));
    }
    for vs1 in [0u32, 4, 5, 16] {
        assert!(is_claimed(enc_opv(0x13, true, 2, vs1, FUNCT3_OPFVV, 3)));
    }
    // vfmv.f.s (vm=1, vs1=0), vfmv.s.f (vm=1, vs2=0), vfmerge.vfm (vm=0), vfmv.v.f (vm=1, vs2=0)
    assert!(is_claimed(enc_opv(0x10, true, 2, 0, FUNCT3_OPFVV, 3)));
    assert!(!is_claimed(enc_opv(0x10, false, 2, 0, FUNCT3_OPFVV, 3)));
    assert!(!is_claimed(enc_opv(0x10, true, 2, 1, FUNCT3_OPFVV, 3)));
    assert!(is_claimed(enc_opv(0x10, true, 0, 2, FUNCT3_OPFVF, 3)));
    assert!(!is_claimed(enc_opv(0x10, false, 0, 2, FUNCT3_OPFVF, 3)));
    assert!(!is_claimed(enc_opv(0x10, true, 1, 2, FUNCT3_OPFVF, 3)));
    assert!(is_claimed(enc_opv(0x17, false, 2, 1, FUNCT3_OPFVF, 3)));
    assert!(is_claimed(enc_opv(0x17, true, 0, 1, FUNCT3_OPFVF, 3)));
    assert!(!is_claimed(enc_opv(0x17, true, 2, 1, FUNCT3_OPFVF, 3)));
    // Reserved OPFVV / OPFVF funct6
    assert!(!is_claimed(enc_opv(0x1A, true, 2, 1, FUNCT3_OPFVV, 3)));
    assert!(!is_claimed(enc_opv(0x35, true, 2, 1, FUNCT3_OPFVF, 4)));
}

#[test]
fn cross_compiled_rvv_fp_assembly_guest_public_elf() {
    let asm_src = r#"
.text
.globl _start
_start:
    # Enable both mstatus.FS (bits 14:13 = 01 -> 0x2000) and mstatus.VS (bits 10:9 = 01 -> 0x0200)
    li t0, 0x2200
    csrs mstatus, t0

    # Prepare data buffer at 0x80002000
    li t1, 0x80002000
    # vec A (f32): [4.0 (0x40800000), 9.0 (0x41100000), 16.0 (0x41800000), 25.0 (0x41C80000)]
    li t2, 0x40800000
    sw t2, 0(t1)
    li t2, 0x41100000
    sw t2, 4(t1)
    li t2, 0x41800000
    sw t2, 8(t1)
    li t2, 0x41C80000
    sw t2, 12(t1)
    # vec B (f32): [1.0 (0x3F800000), 2.0 (0x40000000), 3.0 (0x40400000), 4.0 (0x40800000)]
    li t2, 0x3F800000
    sw t2, 16(t1)
    li t2, 0x40000000
    sw t2, 20(t1)
    li t2, 0x40400000
    sw t2, 24(t1)
    li t2, 0x40800000
    sw t2, 28(t1)

    li a0, 4
    vsetvli t0, a0, e32, m1, ta, ma
    vle32.v v1, (t1)
    addi t3, t1, 16
    vle32.v v2, (t3)

    # 1. vfsqrt.v v3, v1 -> [2.0, 3.0, 4.0, 5.0]
    vfsqrt.v v3, v1
    # 2. vfmacc.vv v3, v2, v2 -> v3 = v2*v2 + v3 = [1+2=3, 4+3=7, 9+4=13, 16+5=21]
    vfmacc.vv v3, v2, v2
    # 3. vfadd.vf v4, v3, ft0 (ft0 = 1.0) -> [4, 8, 14, 22]
    li t4, 0x3F800000
    fmv.w.x ft0, t4
    vfadd.vf v4, v3, ft0
    # 4. vfredosum.vs v5, v4, v6 (v6[0] = 0.0) -> 4+8+14+22 = 48.0
    fmv.w.x ft1, zero
    vfmv.s.f v6, ft1
    vfredosum.vs v5, v4, v6
    # 5. vfcvt.x.f.v v7, v5 -> 48
    vfcvt.x.f.v v7, v5
    vmv.x.s s1, v7
    li s2, 48
    bne s1, s2, fail

    # 6. Check vfmv.f.s NaN-boxing + fflags on inexact division 1.0 / 3.0
    vfmv.f.s ft2, v5
    fcvt.w.s s3, ft2
    bne s3, s2, fail
    csrr s4, fflags
    bne s4, zero, fail

    li t4, 0x40400000 # 3.0f32
    fmv.w.x ft3, t4
    vfdiv.vf v8, v2, ft3 # 1/3, 2/3, 3/3, 4/3 -> raises NX!
    csrr s5, fflags
    andi s5, s5, 1 # NX bit 0
    beqz s5, fail

    # Pass: write 1 to .tohost
    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
2:  j 2b
fail:
    li t2, 0x80001000
    li t3, 3
    sd t3, 0(t2)
3:  j 3b
"#;

    let tmp_dir =
        std::env::temp_dir().join(format!("ruscv_sim_rvv_v4_cross_{}", std::process::id()));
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
            .args(["--triple=riscv64", "--mattr=+v,+f,+d", "--filetype=obj"])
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
        "assembled RVV FP guest .text must be non-empty 32-bit instructions"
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
        "cross-compiled RVV 1.0 FP assembly guest must pass"
    );
}

#[test]
fn vfrec7_subnormal_outputs_preserve_significand_bits_with_zero_flags_and_fs_clean() {
    // Isolated subnormal-producing lanes (no overflow lanes):
    // - 0x7E80_0000 (1-bit shift) -> 0x007F_8000, zero flags
    // - 0x7F76_5432 (2-bit shift, RVV 1.0 spec vector) -> 0x0021_4000, zero flags
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1, vl=2
        enc_vle(2, 11, WIDTH_32),
        enc_opv(0x13, true, 2, 5, FUNCT3_OPFVV, 4), // vfrec7.v v4, v2
        enc_vse(4, 12, WIDTH_32),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x10000,
    );
    write_f32_slice(&ram, 0x1000, &[0x7E80_0000, 0x7F76_5432]);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;

    step_n(&mut core, 2); // vsetvli + vle
    core.state_mut().fcsr.clear_flags();
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, (cur & !mstatus::FS) | mstatus::FS_INITIAL)
        .unwrap();

    step_n(&mut core, 1); // vfrec7.v
    assert_eq!(
        core.state().fcsr.flags_bits(),
        0,
        "vfrec7.v subnormal outputs must not raise UF or NX"
    );
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS,
        mstatus::FS_INITIAL,
        "vfrec7.v with zero flags must not dirty mstatus.FS"
    );

    step_n(&mut core, 1); // vse
    assert_eq!(
        read_u32_slice(&ram, 0x2000, 2),
        vec![0x007F_8000, 0x0021_4000]
    );
}

#[test]
fn multi_eew_source_overlaps_trap_and_masked_compare_into_v0_succeeds() {
    // At e32, m1:
    // 1) `vfwadd.wv v8, v4, v5` reads v5 as both 64-bit vs2 (v4..v5) and 32-bit vs1 (v5) -> trap.
    // 2) `vfadd.vv v4, v0, v2, v0.t` reads v0 as both 32-bit vs2 and 1-bit mask -> trap.
    // 3) Positive control: `vmfeq.vv v0, v2, v6, v0.t` writes v0 with disjoint data sources -> retire.
    let setup = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1, vl=4
        enc_vle(0, 11, WIDTH_32),                           // v0 = mask (0b0101 in low byte)
        enc_vle(2, 12, WIDTH_32),                           // v2 = [1.0, 2.0, 3.0, 4.0]
        enc_vle(4, 13, WIDTH_32),                           // v4 = sentinel [0xDEAD_BEEF; 4]
        enc_vle(6, 14, WIDTH_32),                           // v6 = [1.0, 9.0, 3.0, 9.0]
        enc_vle(8, 13, WIDTH_32),                           // v8 = sentinel
        enc_vle(9, 13, WIDTH_32),                           // v9 = sentinel
    ];
    let (mut core, ram) = setup_core(
        &setup,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x10000,
    );
    write_f32_slice(&ram, 0x1000, &[0x0000_0005, 0, 0, 0]);
    write_f32_slice(
        &ram,
        0x1020,
        &[
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            3.0f32.to_bits(),
            4.0f32.to_bits(),
        ],
    );
    write_f32_slice(&ram, 0x1040, &[0xDEAD_BEEF; 4]);
    write_f32_slice(
        &ram,
        0x1060,
        &[
            1.0f32.to_bits(),
            9.0f32.to_bits(),
            3.0f32.to_bits(),
            9.0f32.to_bits(),
        ],
    );
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    core.state_mut().regs[14] = RAM_BASE + 0x1060;
    core.state_mut().regs[15] = RAM_BASE + 0x2000;
    core.state_mut().regs[16] = RAM_BASE + 0x2020;
    core.state_mut().regs[17] = RAM_BASE + 0x2040;

    step_n(&mut core, setup.len());

    // Helper: execute one instruction at current PC and expect IllegalInstruction trap.
    let expect_illegal =
        |core: &mut RiscvCore, ram: &Arc<Mutex<SimpleMemory>>, word: u32, label: &str| {
            let pc = core.state().pc;
            ram.lock().unwrap().write_word(pc - RAM_BASE, word).unwrap();
            let res = core.step_transition(false);
            assert!(
                matches!(
                    res.outcome,
                    StepOutcome::TrapEntered(info)
                        if info.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                ),
                "{label} must trap as IllegalInstruction, got {:?}",
                res.outcome
            );
            core.state_mut().pc = pc;
        };

    // Case 1: vfwadd.wv v8, v4, v5 (vs2=v4..v5 @ 64-bit overlaps vs1=v5 @ 32-bit)
    core.write_csr(CSR_VSTART, 2).unwrap();
    core.state_mut().fcsr.clear_flags();
    expect_illegal(
        &mut core,
        &ram,
        enc_opv(0x34, true, 4, 5, FUNCT3_OPFVV, 8),
        "vfwadd.wv v8, v4, v5",
    );
    assert_eq!(
        core.read_csr_as_machine(CSR_VSTART).unwrap(),
        2,
        "vfwadd.wv trap must preserve vstart"
    );
    assert_eq!(
        core.state().fcsr.flags_bits(),
        0,
        "vfwadd.wv trap must preserve fflags"
    );

    // Case 2: vfadd.vv v4, v0, v2, v0.t (vs2=v0 @ 32-bit overlaps mask v0 @ 1-bit)
    expect_illegal(
        &mut core,
        &ram,
        enc_opv(0x00, false, 0, 2, FUNCT3_OPFVV, 4),
        "vfadd.vv v4, v0, v2, v0.t",
    );
    assert_eq!(
        core.read_csr_as_machine(CSR_VSTART).unwrap(),
        2,
        "vfadd.vv trap must preserve vstart"
    );
    assert_eq!(
        core.state().fcsr.flags_bits(),
        0,
        "vfadd.vv trap must preserve fflags"
    );

    // Verify v8 and v4 still hold sentinel values, then run positive control `vmfeq.vv v0, v2, v6, v0.t`.
    core.write_csr(CSR_VSTART, 0).unwrap();
    let tail = [
        enc_vse(8, 15, WIDTH_32),
        enc_vse(4, 16, WIDTH_32),
        enc_opv(0x18, false, 2, 6, FUNCT3_OPFVV, 0), // vmfeq.vv v0, v2, v6, v0.t (legal!)
        enc_vse(0, 17, WIDTH_32),
    ];
    let pc = core.state().pc;
    {
        let mut m = ram.lock().unwrap();
        for (i, &w) in tail.iter().enumerate() {
            m.write_word(pc - RAM_BASE + (i as u64) * 4, w).unwrap();
        }
    }
    step_n(&mut core, tail.len());

    assert_eq!(read_u32_slice(&ram, 0x2000, 4), vec![0xDEAD_BEEF; 4]);
    assert_eq!(read_u32_slice(&ram, 0x2020, 4), vec![0xDEAD_BEEF; 4]);
    // v0 mask was 0b0101; lanes 0 and 2 are active and equal (1.0==1.0, 3.0==3.0) -> bits 0 & 2 = 1.
    assert_eq!(read_u32_slice(&ram, 0x2040, 1)[0] & 0xF, 0b0101);
}

#[test]
fn public_elf_rva23u64_vfmv_s_f_vstart_semantics() {
    let enc_addi = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    };
    let enc_auipc = |rd: u32, imm20: u32| -> u32 { (imm20 << 12) | (rd << 7) | 0x17 };
    let enc_lui = |rd: u32, imm20: u32| -> u32 { (imm20 << 12) | (rd << 7) | 0x37 };
    let enc_csrrs = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
    };
    let enc_csrrw = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
    };
    let enc_csrrc = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x73
    };
    let enc_srli = |rd: u32, rs1: u32, sh: u32| -> u32 {
        (sh << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x13
    };
    let enc_andi = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x13
    };
    let enc_fmv_w_x = |fd: u32, rs1: u32| -> u32 { (0x78 << 25) | (rs1 << 15) | (fd << 7) | 0x53 };
    let enc_fmv_x_w = |rd: u32, fs1: u32| -> u32 { (0x70 << 25) | (fs1 << 15) | (rd << 7) | 0x53 };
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

    // Enable mstatus.FS = Initial (0x2000) and mstatus.VS = Initial (0x200)
    guest.push(enc_auipc(11, 0)); // x11 = BASE
    guest.push(enc_lui(1, 2)); // 0x2000
    guest.push(enc_addi(1, 1, 0x200));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_addi(10, 0, 4));
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0))); // SEW=32, LMUL=1, vl=4

    // f1 = 1.0f (0x3F80_0000), f2 = 2.0f (0x4000_0000), f3 = 3.0f (0x4040_0000)
    guest.push(enc_lui(3, 0x3F800));
    guest.push(enc_fmv_w_x(1, 3));
    guest.push(enc_lui(4, 0x40000));
    guest.push(enc_fmv_w_x(2, 4));
    guest.push(enc_lui(5, 0x40400));
    guest.push(enc_fmv_w_x(3, 5));

    // Seed v4[0] = 1.0f
    guest.push(enc_opv(0x10, true, 0, 1, FUNCT3_OPFVF, 4));

    // Case 1: 1) write vstart = 1 (vl = 4), 2) set VS = Clean (0x400), 3) run vfmv.s.f v4, f2,
    // 4) immediately read vstart (== 0) and mstatus.VS (== Dirty), 5) only then read v4[0] (== 1.0f).
    guest.push(enc_addi(1, 0, 1));
    guest.push(enc_csrrw(0, CSR_VSTART, 1));
    guest.push(enc_addi(1, 0, 0x600));
    guest.push(enc_csrrc(0, machine::MSTATUS, 1));
    guest.push(enc_addi(1, 0, 0x400));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_opv(0x10, true, 0, 2, FUNCT3_OPFVF, 4));
    guest.push(enc_csrrs(6, CSR_VSTART, 0));
    guest.push(enc_addi(7, 0, 0));
    fail_branches.push((guest.len(), 6, 7));
    guest.push(0);
    guest.push(enc_csrrs(6, machine::MSTATUS, 0));
    guest.push(enc_srli(6, 6, 9));
    guest.push(enc_andi(6, 6, 3));
    guest.push(enc_addi(7, 0, 3));
    fail_branches.push((guest.len(), 6, 7));
    guest.push(0);
    guest.push(enc_opv(0x10, true, 4, 0, FUNCT3_OPFVV, 4)); // f4 = v4[0]
    guest.push(enc_fmv_x_w(6, 4));
    fail_branches.push((guest.len(), 6, 3));
    guest.push(0);

    // Case 2: vstart = 0, vl = 0, VS = Clean -> vfmv.s.f v4, f3 leaves v4[0] = 1.0f and VS Clean (2)
    guest.push(
        (0b11 << 30) | ((vtype_bits(false, false, 2, 0) & 0x3FF) << 20) | (0b111 << 12) | 0x57,
    );
    guest.push(enc_addi(1, 0, 0x600));
    guest.push(enc_csrrc(0, machine::MSTATUS, 1));
    guest.push(enc_addi(1, 0, 0x400));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_opv(0x10, true, 0, 3, FUNCT3_OPFVF, 4));
    guest.push(enc_csrrs(6, machine::MSTATUS, 0));
    guest.push(enc_srli(6, 6, 9));
    guest.push(enc_andi(6, 6, 3));
    guest.push(enc_addi(7, 0, 2));
    fail_branches.push((guest.len(), 6, 7));
    guest.push(0);
    guest.push(enc_opv(0x10, true, 4, 0, FUNCT3_OPFVV, 4));
    guest.push(enc_fmv_x_w(6, 4));
    fail_branches.push((guest.len(), 6, 3));
    guest.push(0);

    // Pass: write 1 to TOHOST
    guest.push(enc_lui(14, 1));
    guest.push(0x00E5_8733);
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
    assert!(
        !res.timed_out && res.error.is_none(),
        "timed_out={} error={:?}",
        res.timed_out,
        res.error
    );
    assert_eq!(
        res.exit_code, 0,
        "public ELF RVA23U64 vfmv.s.f vstart guest must pass"
    );

    let target_dir = std::path::Path::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .parent()
        .expect("ruscv-sim binary parent dir");
    let tmp = tempfile::tempdir_in(target_dir).unwrap();
    let elf_path = tmp.path().join("vfmv_s_f_vstart.elf");
    std::fs::write(&elf_path, &elf_bytes).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .arg("run")
        .arg(&elf_path)
        .args(["--isa", "rva23u64"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "CLI `--isa rva23u64` vfmv.s.f vstart guest failed: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
