//! Unit and integration tests for Milestone 2 Phase A:
//! Capability-driven `Zvbb` 1.0 and `Zvfhmin` 1.0 on `RvvExtension`,
//! CLI gating (`--zvbb`, `--zvfhmin`), and public ELF execution.

#[allow(dead_code)]
mod common;

use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::rvv::{RvvExtension, RvvFeatures, RvvState, CSR_VSTART, CSR_VTYPE, VTYPE_VILL};
use ruscv_sim::ext::{
    rvv_extension, rvv_extension_with_features, rvv_rva23_extension, CompositionRoute,
    ExtensionRegistry, IsaExtension,
};
use ruscv_sim::machine::{IsaProfile, MachineConfig, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use ruscv_sim::{Transport, ZeroDelayRam};
use std::process::Command;
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;

const WIDTH_8: u32 = 0b000;
const WIDTH_16: u32 = 0b101;
const WIDTH_32: u32 = 0b110;
const WIDTH_64: u32 = 0b111;

const FUNCT3_OPIVV: u32 = 0b000;
const FUNCT3_OPFVV: u32 = 0b001;
const FUNCT3_OPMVV: u32 = 0b010;
const FUNCT3_OPIVI: u32 = 0b011;
const FUNCT3_OPIVX: u32 = 0b100;

const NX: u8 = 1 << 0;
const UF: u8 = 1 << 1;
const OF: u8 = 1 << 2;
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

const fn enc_vror_vi(vm: bool, vs2: u32, uimm6: u32, vd: u32) -> u32 {
    let funct6 = 0b010100 | ((uimm6 >> 5) & 1);
    enc_opv(funct6, vm, vs2, uimm6 & 0x1F, FUNCT3_OPIVI, vd)
}

const fn enc_vle(vd: u32, rs1: u32, width: u32) -> u32 {
    (1 << 25) | (rs1 << 15) | (width << 12) | (vd << 7) | 0x07
}

const fn enc_vlm(vd: u32, rs1: u32) -> u32 {
    (1 << 25) | (0b01011 << 20) | (rs1 << 15) | (vd << 7) | 0x07
}

fn setup_core_with_ext(
    words: &[u32],
    ext: Arc<dyn IsaExtension>,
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
        IsaProfile::Rva23Scalar,
        vec![ext],
        CompositionRoute::Bounded,
    )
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
    while retired < count {
        match core.step_transition(false).outcome {
            StepOutcome::InstructionRetired(_) => retired += 1,
            StepOutcome::InstructionInProgress(_) => {}
            other => panic!(
                "expected retirement at pc={:#x}, got {other:?}",
                core.state().pc
            ),
        }
    }
}

fn rvv_state(core: &RiscvCore) -> &RvvState {
    let idx = core.ext_states().len() - 1;
    core.ext_state(idx)
        .as_any()
        .downcast_ref::<RvvState>()
        .expect("last extension must be RvvState")
}

fn read_vstart(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VSTART).unwrap()
}

fn write_vstart(core: &mut RiscvCore, val: u64) {
    core.write_csr(CSR_VSTART, val).unwrap();
}

fn write_bytes(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, bytes: &[u8]) {
    let mut m = ram.lock().unwrap();
    for (i, &b) in bytes.iter().enumerate() {
        m.write_byte(offset + i as u64, b).unwrap();
    }
}

fn write_u16_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, vals: &[u16]) {
    let mut bytes = Vec::with_capacity(vals.len() * 2);
    for &v in vals {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    write_bytes(ram, offset, &bytes);
}

fn write_u32_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, vals: &[u32]) {
    let mut bytes = Vec::with_capacity(vals.len() * 4);
    for &v in vals {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    write_bytes(ram, offset, &bytes);
}

fn write_u64_slice(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, vals: &[u64]) {
    let mut bytes = Vec::with_capacity(vals.len() * 8);
    for &v in vals {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    write_bytes(ram, offset, &bytes);
}

fn read_vreg_u16(core: &RiscvCore, reg: u8) -> Vec<u16> {
    rvv_state(core)
        .vreg(reg)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect()
}

fn read_vreg_u32(core: &RiscvCore, reg: u8) -> Vec<u32> {
    rvv_state(core)
        .vreg(reg)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect()
}

fn read_vreg_u64(core: &RiscvCore, reg: u8) -> Vec<u64> {
    rvv_state(core)
        .vreg(reg)
        .as_chunks::<8>()
        .0
        .iter()
        .map(|&c| u64::from_le_bytes(c))
        .collect()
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

fn assert_illegal_instr(core: &mut RiscvCore, expected_word: u32) {
    let t = core.step_transition(false);
    let StepOutcome::TrapEntered(trap) = t.outcome else {
        panic!(
            "expected IllegalInstruction for {expected_word:#010x}, got {:?}",
            t.outcome
        );
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::IllegalInstruction)
    );
    assert_eq!(trap.mtval, u64::from(expected_word));
}

#[test]
fn capability_gating_keeps_base_rvv_backward_compatible() {
    let base = RvvExtension::new(128).unwrap();
    assert_eq!(base.features(), RvvFeatures::NONE);
    let rva23 = RvvExtension::new_with_features(128, RvvFeatures::RVA23).unwrap();
    assert_eq!(rva23.features(), RvvFeatures::RVA23);

    // ExtensionRegistry accepts rvv_rva23_extension cleanly.
    let reg = ExtensionRegistry::build(
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        vec![rvv_rva23_extension(128).unwrap()],
    )
    .expect("Rva23Scalar + RVV(Zvbb+Zvfhmin) registry builds");
    assert!(reg.has_vector_vs());

    // With plain rvv_extension(128) (Zvbb=false, Zvfhmin=false), all Zvbb ops + Zvfhmin SEW=16 trap.
    let vtype16 = vtype_bits(false, false, 1, 0);
    let probe_instrs = [
        enc_opv(0x01, true, 2, 3, FUNCT3_OPIVV, 4),  // vandn.vv
        enc_opv(0x01, true, 2, 5, FUNCT3_OPIVX, 4),  // vandn.vx
        enc_opv(0x12, true, 2, 10, FUNCT3_OPMVV, 4), // vbrev.v
        enc_opv(0x12, true, 2, 8, FUNCT3_OPMVV, 4),  // vbrev8.v
        enc_opv(0x12, true, 2, 9, FUNCT3_OPMVV, 4),  // vrev8.v
        enc_opv(0x12, true, 2, 12, FUNCT3_OPMVV, 4), // vclz.v
        enc_opv(0x12, true, 2, 13, FUNCT3_OPMVV, 4), // vctz.v
        enc_opv(0x12, true, 2, 14, FUNCT3_OPMVV, 4), // vcpop.v
        enc_opv(0x15, true, 2, 3, FUNCT3_OPIVV, 4),  // vrol.vv
        enc_opv(0x14, true, 2, 3, FUNCT3_OPIVV, 4),  // vror.vv
        enc_vror_vi(true, 2, 35, 4),                 // vror.vi
        enc_opv(0x35, true, 2, 3, FUNCT3_OPIVV, 4),  // vwsll.vv
        enc_opv(0x12, true, 2, 12, FUNCT3_OPFVV, 4), // vfwcvt.f.f.v at SEW=16
        enc_opv(0x12, true, 2, 20, FUNCT3_OPFVV, 4), // vfncvt.f.f.w at SEW=16
    ];
    for instr in probe_instrs {
        let code = [enc_vsetvli(0, 10, vtype16), instr];
        let (mut core, _) = setup_core_with_ext(&code, rvv_extension(128).unwrap(), 0x4000);
        core.state_mut().regs[10] = 4;
        step_n(&mut core, 1);
        assert_illegal_instr(&mut core, instr);
    }

    // Zvbb-only rejects Zvfhmin SEW=16, and Zvfhmin-only rejects Zvbb.
    let vfwcvt = enc_opv(0x12, true, 2, 12, FUNCT3_OPFVV, 4);
    let (mut zvbb_only, _) = setup_core_with_ext(
        &[enc_vsetvli(0, 10, vtype16), vfwcvt],
        rvv_extension_with_features(
            128,
            RvvFeatures {
                zvbb: true,
                zvfhmin: false,
            },
        )
        .unwrap(),
        0x4000,
    );
    zvbb_only.state_mut().regs[10] = 4;
    step_n(&mut zvbb_only, 1);
    assert_illegal_instr(&mut zvbb_only, vfwcvt);

    let vandn = enc_opv(0x01, true, 2, 3, FUNCT3_OPIVV, 4);
    let (mut zvfhmin_only, _) = setup_core_with_ext(
        &[enc_vsetvli(0, 10, vtype16), vandn],
        rvv_extension_with_features(
            128,
            RvvFeatures {
                zvbb: false,
                zvfhmin: true,
            },
        )
        .unwrap(),
        0x4000,
    );
    zvfhmin_only.state_mut().regs[10] = 4;
    step_n(&mut zvfhmin_only, 1);
    assert_illegal_instr(&mut zvfhmin_only, vandn);
}

#[test]
fn zvbb_all_ten_families_and_vstart_mask_widening_semantics() {
    let vtype8 = vtype_bits(false, false, 0, 0);
    let vtype16 = vtype_bits(false, false, 1, 0);
    let vtype32 = vtype_bits(false, false, 2, 0);
    let vtype64 = vtype_bits(false, false, 3, 0);

    // 1. SEW=8: vandn.{vv,vx}, vbrev, vbrev8, vrev8 (no-op), vclz, vctz, vcpop, vrol, vror
    let code8 = [
        enc_vsetvli(0, 10, vtype8),
        enc_vle(2, 12, WIDTH_8),
        enc_vle(3, 13, WIDTH_8),
        enc_vle(4, 14, WIDTH_8),
        enc_vlm(0, 15),
        enc_opv(0x01, false, 2, 3, FUNCT3_OPIVV, 4), // vandn.vv v4, v2, v3, v0.t
        enc_opv(0x01, true, 2, 11, FUNCT3_OPIVX, 5), // vandn.vx v5, v2, x11
        enc_opv(0x12, true, 2, 10, FUNCT3_OPMVV, 6), // vbrev.v v6, v2
        enc_opv(0x12, true, 2, 8, FUNCT3_OPMVV, 7),  // vbrev8.v v7, v2
        enc_opv(0x12, true, 2, 9, FUNCT3_OPMVV, 8),  // vrev8.v v8, v2
        enc_opv(0x12, true, 2, 12, FUNCT3_OPMVV, 9), // vclz.v v9, v2
        enc_opv(0x12, true, 2, 13, FUNCT3_OPMVV, 10), // vctz.v v10, v2
        enc_opv(0x12, true, 2, 14, FUNCT3_OPMVV, 11), // vcpop.v v11, v2
        enc_opv(0x15, true, 2, 3, FUNCT3_OPIVV, 12), // vrol.vv v12, v2, v3
        enc_opv(0x14, true, 2, 3, FUNCT3_OPIVV, 13), // vror.vv v13, v2, v3
        enc_vror_vi(true, 2, 35, 14),                // vror.vi v14, v2, 35 (35 & 7 = 3)
    ];
    let (mut c8, ram8) = setup_core_with_ext(&code8, rvv_rva23_extension(128).unwrap(), 0x4000);
    c8.state_mut().regs[10] = 4;
    c8.state_mut().regs[11] = 0xFFFF_FFFF_FFFF_FF0F; // truncated to 0x0F at SEW=8
    c8.state_mut().regs[12] = RAM_BASE + 0x1000;
    c8.state_mut().regs[13] = RAM_BASE + 0x1100;
    c8.state_mut().regs[14] = RAM_BASE + 0x1200;
    c8.state_mut().regs[15] = RAM_BASE + 0x1300;
    write_bytes(&ram8, 0x1000, &[0x00, 0x01, 0x80, 0x5A, 0xFF]);
    write_bytes(&ram8, 0x1100, &[0x0F, 0x01, 0x03, 0xA5, 0x00]);
    write_bytes(&ram8, 0x1200, &[0xCC; 16]);
    write_bytes(&ram8, 0x1300, &[0b0101]);
    step_n(&mut c8, code8.len());

    let v4 = rvv_state(&c8).vreg(4);
    assert_eq!(&v4[..4], &[0x00, 0xCC, 0x80 & !0x03, 0xCC]);
    let v5 = rvv_state(&c8).vreg(5);
    assert_eq!(&v5[..4], &[0x00, 0x00, 0x80, 0x50]);
    let v6 = rvv_state(&c8).vreg(6);
    assert_eq!(&v6[..4], &[0x00, 0x80, 0x01, 0x5A]);
    assert_eq!(&rvv_state(&c8).vreg(7)[..4], &v6[..4]);
    assert_eq!(&rvv_state(&c8).vreg(8)[..4], &[0x00, 0x01, 0x80, 0x5A]);
    assert_eq!(&rvv_state(&c8).vreg(9)[..4], &[8, 7, 0, 1]);
    assert_eq!(&rvv_state(&c8).vreg(10)[..4], &[8, 0, 7, 1]);
    assert_eq!(&rvv_state(&c8).vreg(11)[..4], &[0, 1, 1, 4]);
    assert_eq!(
        &rvv_state(&c8).vreg(12)[..4],
        &[
            0x00u8.rotate_left(7),
            0x01u8.rotate_left(1),
            0x80u8.rotate_left(3),
            0x5Au8.rotate_left(5)
        ]
    );
    assert_eq!(
        &rvv_state(&c8).vreg(13)[..4],
        &[
            0x00u8.rotate_right(7),
            0x01u8.rotate_right(1),
            0x80u8.rotate_right(3),
            0x5Au8.rotate_right(5)
        ]
    );
    assert_eq!(
        &rvv_state(&c8).vreg(14)[..4],
        &[
            0x00u8.rotate_right(3),
            0x01u8.rotate_right(3),
            0x80u8.rotate_right(3),
            0x5Au8.rotate_right(3)
        ]
    );

    // 2. SEW=16 & SEW=64: vbrev8, vrev8, vror.vi (6-bit imm > 31), vwsll.{vv,vx,vi} + legal overlap
    let code_w = [
        enc_vsetvli(0, 10, vtype16),
        enc_vle(2, 13, WIDTH_16),
        enc_vle(3, 14, WIDTH_16),
        enc_vle(13, 13, WIDTH_16),
        enc_opv(0x12, true, 2, 8, FUNCT3_OPMVV, 4), // vbrev8.v v4, v2
        enc_opv(0x12, true, 2, 9, FUNCT3_OPMVV, 5), // vrev8.v v5, v2
        enc_opv(0x35, true, 2, 3, FUNCT3_OPIVV, 6), // vwsll.vv v6, v2, v3 (SEW=16->32, LMUL=1->2)
        enc_opv(0x35, true, 2, 11, FUNCT3_OPIVX, 8), // vwsll.vx v8, v2, x11
        enc_opv(0x35, true, 2, 31, FUNCT3_OPIVI, 10), // vwsll.vi v10, v2, 31
        enc_opv(0x35, true, 13, 3, FUNCT3_OPIVV, 12), // vwsll.vv v12, v13, v3 (highest-part legal overlap!)
        enc_vsetvli(0, 12, vtype64),
        enc_vle(14, 15, WIDTH_64),
        enc_vror_vi(true, 14, 33, 16), // vror.vi v16, v14, 33 (bit 26 = 1 -> shift 33!)
    ];
    let (mut cw, ramw) = setup_core_with_ext(&code_w, rvv_rva23_extension(128).unwrap(), 0x4000);
    cw.state_mut().regs[10] = 4;
    cw.state_mut().regs[11] = 20; // > SEW=16, < 2*SEW=32
    cw.state_mut().regs[12] = 2;
    cw.state_mut().regs[13] = RAM_BASE + 0x1000;
    cw.state_mut().regs[14] = RAM_BASE + 0x1100;
    cw.state_mut().regs[15] = RAM_BASE + 0x1200;
    write_u16_slice(&ramw, 0x1000, &[0x1234, 0x8001, 0x00FF, 0xABCD]);
    write_u16_slice(&ramw, 0x1100, &[0, 17, 31, 32]);
    write_u64_slice(
        &ramw,
        0x1200,
        &[0x0123_4567_89AB_CDEF, 0x8000_0000_0000_0001],
    );
    step_n(&mut cw, code_w.len());

    assert_eq!(
        &read_vreg_u16(&cw, 4)[..4],
        &[0x482C, 0x0180, 0x00FF, 0xD5B3]
    );
    assert_eq!(
        &read_vreg_u16(&cw, 5)[..4],
        &[0x3412, 0x0180, 0xFF00, 0xCDAB]
    );
    assert_eq!(
        read_vreg_u32(&cw, 6),
        vec![0x1234, 0x8001 << 17, 0x00FF << 31, 0xABCD]
    );
    assert_eq!(
        read_vreg_u32(&cw, 8),
        vec![
            0x1234u32 << 20,
            0x8001u32 << 20,
            0x00FFu32 << 20,
            0xABCDu32 << 20
        ]
    );
    assert_eq!(
        read_vreg_u32(&cw, 10),
        vec![
            0x1234u32 << 31,
            0x8001u32 << 31,
            0x00FFu32 << 31,
            0xABCDu32 << 31
        ]
    );
    assert_eq!(read_vreg_u32(&cw, 12), read_vreg_u32(&cw, 6));
    assert_eq!(
        read_vreg_u64(&cw, 16),
        vec![
            0x0123_4567_89AB_CDEFu64.rotate_right(33),
            0x8000_0000_0000_0001u64.rotate_right(33)
        ]
    );

    // 3. vstart != 0 (mid-vector & vstart >= vl) + mstatus.VS Dirtying
    let code_vs = [
        enc_vsetvli(0, 10, vtype32),
        enc_vle(2, 11, WIDTH_32),
        enc_vle(4, 12, WIDTH_32),
        enc_opv(0x12, true, 2, 9, FUNCT3_OPMVV, 4), // vrev8.v v4, v2
        enc_vle(4, 13, WIDTH_32),
        enc_opv(0x12, true, 2, 10, FUNCT3_OPMVV, 4), // vbrev.v v4, v2 (with vstart == vl)
    ];
    let (mut cvs, ramvs) = setup_core_with_ext(&code_vs, rvv_rva23_extension(128).unwrap(), 0x4000);
    cvs.state_mut().regs[10] = 4;
    cvs.state_mut().regs[11] = RAM_BASE + 0x1000;
    cvs.state_mut().regs[12] = RAM_BASE + 0x1100;
    cvs.state_mut().regs[13] = RAM_BASE + 0x1200;
    write_u32_slice(
        &ramvs,
        0x1000,
        &[0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF00],
    );
    write_u32_slice(&ramvs, 0x1100, &[0xDEAD_BEEF; 4]);
    write_u32_slice(&ramvs, 0x1200, &[0xCAFE_BABE; 4]);
    step_n(&mut cvs, 3);
    set_mstatus_fs_vs(&mut cvs, mstatus::FS_INITIAL, mstatus::VS_CLEAN);
    write_vstart(&mut cvs, 2);
    step_n(&mut cvs, 1);
    assert_eq!(read_vstart(&cvs), 0);
    assert_eq!(
        read_vreg_u32(&cvs, 4),
        vec![0xDEAD_BEEF, 0xDEAD_BEEF, 0xCCBBAA99, 0x00FFEEDD]
    );
    assert_eq!(
        cvs.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );

    step_n(&mut cvs, 1);
    set_mstatus_fs_vs(&mut cvs, mstatus::FS_INITIAL, mstatus::VS_CLEAN);
    write_vstart(&mut cvs, 4);
    step_n(&mut cvs, 1);
    assert_eq!(read_vstart(&cvs), 0);
    assert_eq!(read_vreg_u32(&cvs, 4), vec![0xCAFE_BABE; 4]);
    assert_eq!(
        cvs.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
}

#[test]
fn zvbb_illegal_sew64_vwsll_alignment_overlap_and_vs_off_traps() {
    let cases = [
        // vwsll at SEW=64 (illegal: 2*SEW > ELEN=64)
        (
            vtype_bits(false, false, 3, 0),
            enc_opv(0x35, true, 2, 3, FUNCT3_OPIVV, 4),
        ),
        (
            vtype_bits(false, false, 3, 0),
            enc_opv(0x35, true, 2, 10, FUNCT3_OPIVX, 4),
        ),
        (
            vtype_bits(false, false, 3, 0),
            enc_opv(0x35, true, 2, 1, FUNCT3_OPIVI, 4),
        ),
        // vwsll at LMUL=8 (illegal: 2*LMUL > 8)
        (
            vtype_bits(false, false, 1, 3),
            enc_opv(0x35, true, 16, 24, FUNCT3_OPIVV, 8),
        ),
        // vwsll vd unaligned to 2*EMUL (vd=3 at LMUL=1)
        (
            vtype_bits(false, false, 1, 0),
            enc_opv(0x35, true, 2, 4, FUNCT3_OPIVV, 3),
        ),
        // vwsll lowest-part overlap (vd=2, vs2=2 at LMUL=1)
        (
            vtype_bits(false, false, 1, 0),
            enc_opv(0x35, true, 2, 4, FUNCT3_OPIVV, 2),
        ),
        // vwsll overlap with vs1 (vd=2, vs1=2 at LMUL=1)
        (
            vtype_bits(false, false, 1, 0),
            enc_opv(0x35, true, 4, 2, FUNCT3_OPIVV, 2),
        ),
        // vwsll overlap at fractional LMUL=mf2 (illegal even in highest-part since EMUL_src < 1)
        (
            vtype_bits(false, false, 1, 7),
            enc_opv(0x35, true, 2, 4, FUNCT3_OPIVV, 2),
        ),
        // masked vd == 0 and masked vs2 == 0
        (
            vtype_bits(false, false, 1, 0),
            enc_opv(0x01, false, 2, 3, FUNCT3_OPIVV, 0),
        ),
        (
            vtype_bits(false, false, 1, 0),
            enc_opv(0x01, false, 0, 3, FUNCT3_OPIVV, 4),
        ),
        // LMUL=2 alignment violation on vbrev.v (vd=3)
        (
            vtype_bits(false, false, 1, 1),
            enc_opv(0x12, true, 4, 10, FUNCT3_OPMVV, 3),
        ),
    ];

    for (vtype_val, instr) in cases {
        let code = [enc_vsetvli(0, 10, vtype_val), instr];
        let (mut core, _) = setup_core_with_ext(&code, rvv_rva23_extension(128).unwrap(), 0x4000);
        core.state_mut().regs[10] = 2;
        step_n(&mut core, 1);
        assert_illegal_instr(&mut core, instr);
    }

    // vill == 1 traps
    let (mut cvill, _) = setup_core_with_ext(
        &[enc_opv(0x01, true, 2, 3, FUNCT3_OPIVV, 4)],
        rvv_rva23_extension(128).unwrap(),
        0x4000,
    );
    assert_eq!(cvill.read_csr_as_machine(CSR_VTYPE).unwrap(), VTYPE_VILL);
    assert_illegal_instr(&mut cvill, enc_opv(0x01, true, 2, 3, FUNCT3_OPIVV, 4));
}

#[test]
fn zvfhmin_widening_and_narrowing_conversions_flags_and_gating() {
    let vtype16 = vtype_bits(false, false, 1, 0);
    let vtype32_m2 = vtype_bits(false, false, 2, 1);
    let vfwcvt = enc_opv(0x12, true, 2, 12, FUNCT3_OPFVV, 4);
    let vfwcvt_masked = enc_opv(0x12, false, 2, 12, FUNCT3_OPFVV, 4);
    let vfncvt = enc_opv(0x12, true, 4, 20, FUNCT3_OPFVV, 6);
    let vfncvt_masked = enc_opv(0x12, false, 4, 20, FUNCT3_OPFVV, 6);

    // 1. vfwcvt.f.f.v: subnormals, -0.0, +Inf, sNaN -> canonical f32 + NV + FS/VS Dirtying
    //    followed by masked vfwcvt where sNaN lane is masked off -> fflags == 0, FS stays Clean
    let code_w = [
        enc_vsetvli(0, 10, vtype16),
        enc_vle(2, 11, WIDTH_16),
        enc_vlm(0, 12),
        enc_vle(4, 13, WIDTH_32),
        vfwcvt,
        enc_vle(4, 13, WIDTH_32),
        vfwcvt_masked,
    ];
    let (mut cw, ramw) = setup_core_with_ext(&code_w, rvv_rva23_extension(128).unwrap(), 0x4000);
    cw.state_mut().regs[10] = 4;
    cw.state_mut().regs[11] = RAM_BASE + 0x1000;
    cw.state_mut().regs[12] = RAM_BASE + 0x1100;
    cw.state_mut().regs[13] = RAM_BASE + 0x1200;
    write_u16_slice(&ramw, 0x1000, &[0x0001, 0x8000, 0x7C00, 0x7C01]);
    write_bytes(&ramw, 0x1100, &[0b0111]);
    write_u32_slice(
        &ramw,
        0x1200,
        &[0x1111_1111, 0x1111_1111, 0x1111_1111, 0x2222_2222],
    );
    step_n(&mut cw, 4);
    set_mstatus_fs_vs(&mut cw, mstatus::FS_CLEAN, mstatus::VS_CLEAN);
    step_n(&mut cw, 1); // vfwcvt
    assert_eq!(
        read_vreg_u32(&cw, 4),
        vec![0x3380_0000, 0x8000_0000, 0x7F80_0000, 0x7FC0_0000]
    );
    assert_eq!(cw.state().fcsr.flags_bits(), NV);
    assert_eq!(
        cw.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS,
        mstatus::FS_DIRTY
    );
    assert_eq!(
        cw.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );

    step_n(&mut cw, 1); // reload v4..v5
    cw.state_mut().fcsr.write_flags_bits(0);
    set_mstatus_fs_vs(&mut cw, mstatus::FS_CLEAN, mstatus::VS_CLEAN);
    step_n(&mut cw, 1); // vfwcvt_masked (lane 3 sNaN masked off)
    assert_eq!(cw.state().fcsr.flags_bits(), 0);
    assert_eq!(
        cw.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS,
        mstatus::FS_CLEAN
    );
    assert_eq!(
        read_vreg_u32(&cw, 4),
        vec![0x3380_0000, 0x8000_0000, 0x7F80_0000, 0x2222_2222]
    );

    // 2. vfncvt.f.f.w: tininess-after-rounding, overflow, ties, sNaN, RNE vs RTZ
    let code_n = [
        enc_vsetvli(0, 10, vtype32_m2),
        enc_vle(4, 11, WIDTH_32),
        enc_vsetvli(0, 10, vtype16),
        enc_vlm(0, 12),
        vfncvt,
        enc_vle(6, 13, WIDTH_16),
        vfncvt_masked,
    ];
    let (mut cn, ramn) = setup_core_with_ext(&code_n, rvv_rva23_extension(128).unwrap(), 0x4000);
    cn.state_mut().regs[10] = 4;
    cn.state_mut().regs[11] = RAM_BASE + 0x1000;
    cn.state_mut().regs[12] = RAM_BASE + 0x1100;
    cn.state_mut().regs[13] = RAM_BASE + 0x1200;
    write_u32_slice(
        &ramn,
        0x1000,
        &[0x387F_E000, 0x477F_F000, 0x3FC0_1000, 0x7F80_0001],
    );
    write_bytes(&ramn, 0x1100, &[0b0100]);
    write_u16_slice(&ramn, 0x1200, &[0xBEEF; 8]);
    cn.state_mut().fcsr.write_frm_bits(0); // RNE
    step_n(&mut cn, 5);
    assert_eq!(
        &read_vreg_u16(&cn, 6)[..4],
        &[0x0400, 0x7C00, 0x3E00, 0x7E00]
    );
    assert_eq!(cn.state().fcsr.flags_bits(), UF | OF | NX | NV);

    step_n(&mut cn, 1); // reload v6 = 0xBEEF
    cn.state_mut().fcsr.write_flags_bits(0);
    cn.state_mut().fcsr.write_frm_bits(3); // RUP -> 1.50048828 rounds up to 0x3E01
    step_n(&mut cn, 1);
    assert_eq!(
        &read_vreg_u16(&cn, 6)[..4],
        &[0xBEEF, 0xBEEF, 0x3E01, 0xBEEF]
    );
    assert_eq!(cn.state().fcsr.flags_bits(), NX);

    // 3. Non-Zvfhmin FP ops at SEW=16 MUST still trap
    let illegal_at_sew16 = [
        enc_opv(0x00, true, 2, 3, FUNCT3_OPFVV, 4),  // vfadd.vv
        enc_opv(0x30, true, 2, 3, FUNCT3_OPFVV, 4),  // vfwadd.vv
        enc_opv(0x12, true, 2, 1, FUNCT3_OPFVV, 4),  // vfcvt.x.f.v
        enc_opv(0x12, true, 2, 9, FUNCT3_OPFVV, 4),  // vfwcvt.x.f.v
        enc_opv(0x12, true, 4, 21, FUNCT3_OPFVV, 6), // vfncvt.rod.f.f.w
        enc_opv(0x12, true, 4, 19, FUNCT3_OPFVV, 6), // vfncvt.f.x.w
        enc_opv(0x10, true, 2, 0, FUNCT3_OPFVV, 4),  // vfmv.f.s
        enc_opv(0x18, true, 2, 3, FUNCT3_OPFVV, 0),  // vmfeq.vv
    ];
    for instr in illegal_at_sew16 {
        let code = [enc_vsetvli(0, 10, vtype16), instr];
        let (mut c, _) = setup_core_with_ext(&code, rvv_rva23_extension(128).unwrap(), 0x4000);
        c.state_mut().regs[10] = 4;
        step_n(&mut c, 1);
        assert_illegal_instr(&mut c, instr);
    }

    // Invalid frm = 5..=7 traps on vfncvt.f.f.w
    for bad_frm in [5u8, 6, 7] {
        let code = [enc_vsetvli(0, 10, vtype16), vfncvt];
        let (mut c, _) = setup_core_with_ext(&code, rvv_rva23_extension(128).unwrap(), 0x4000);
        c.state_mut().regs[10] = 4;
        step_n(&mut c, 1);
        c.state_mut().fcsr.write_frm_bits(bad_frm);
        assert_illegal_instr(&mut c, vfncvt);
    }

    // FS == Off and VS == Off both trap on vfwcvt.f.f.v
    for (fs, vs) in [
        (mstatus::FS_OFF, mstatus::VS_INITIAL),
        (mstatus::FS_INITIAL, mstatus::VS_OFF),
    ] {
        let code = [enc_vsetvli(0, 10, vtype16), vfwcvt];
        let (mut c, _) = setup_core_with_ext(&code, rvv_rva23_extension(128).unwrap(), 0x4000);
        c.state_mut().regs[10] = 4;
        step_n(&mut c, 1);
        set_mstatus_fs_vs(&mut c, fs, vs);
        assert_illegal_instr(&mut c, vfwcvt);
    }

    // LMUL=8 and illegal overlap traps for vfwcvt / vfncvt
    for (vtype_val, instr) in [
        (
            vtype_bits(false, false, 1, 3),
            enc_opv(0x12, true, 16, 12, FUNCT3_OPFVV, 8),
        ),
        (vtype16, enc_opv(0x12, true, 2, 12, FUNCT3_OPFVV, 2)), // vfwcvt lowest-part overlap
        (vtype16, enc_opv(0x12, true, 4, 20, FUNCT3_OPFVV, 5)), // vfncvt non-lowest-part overlap
    ] {
        let code = [enc_vsetvli(0, 10, vtype_val), instr];
        let (mut c, _) = setup_core_with_ext(&code, rvv_rva23_extension(128).unwrap(), 0x4000);
        c.state_mut().regs[10] = 4;
        step_n(&mut c, 1);
        assert_illegal_instr(&mut c, instr);
    }
}

#[test]
fn cli_rejects_zvbb_and_zvfhmin_without_rvv_and_runs_public_elf_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let words = [
        // Enable mstatus.VS = Initial (1<<9) and mstatus.FS = Initial (1<<13): t0 = 0x2200
        0x0000_22B7u32, // lui t0, 2 (0x2000)
        0x2002_8293u32, // addi t0, t0, 0x200 (0x2200)
        0x3002_A073u32, // csrs mstatus, t0
        // vsetivli t0, 2, e16, m1, tu, mu
        enc_vsetvli(5, 2, vtype_bits(false, false, 1, 0)) | (0b11 << 30),
        // li t1, 0x0010 -> addi x6, x0, 0x010
        0x0100_0313u32,
        // vmv.v.x v2, x6
        enc_opv(0x17, true, 0, 6, 0b100, 2),
        // vbrev8.v v4, v2 -> 0x0008
        enc_opv(0x12, true, 2, 8, FUNCT3_OPMVV, 4),
        // vfwcvt.f.f.v v6, v4 (0x0008 subnormal -> f32)
        enc_opv(0x12, true, 4, 12, FUNCT3_OPFVV, 6),
        // vfncvt.f.f.w v8, v6 (roundtrip back to f16 0x0008)
        enc_opv(0x12, true, 6, 20, FUNCT3_OPFVV, 8),
        // vmv.x.s a0, v8
        enc_opv(0x10, true, 8, 0, FUNCT3_OPMVV, 10),
        // xori a0, a0, 0x008 -> 0 iff match
        0x0085_4513u32,
        // bnez a0, +12 (fail)
        0x0005_1663u32,
        // li a0, 1
        0x0010_0513u32,
        // j +8 -> store
        0x0080_006Fu32,
        // fail: li a0, 3
        0x0030_0513u32,
        // lui t0, 0x80001; slli t0, t0, 32; srli t0, t0, 32; sw a0, 0(t0)
        0x8000_12B7u32,
        0x0202_9293u32,
        0x0202_D293u32,
        0x00A2_A023u32,
        0x0000_006Fu32, // j .
    ];
    let elf_bytes = common::public_elf::elf_with_signature(
        &words,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x4000,
    );

    let tmp_dir = std::env::temp_dir().join(format!("ruscv_zvbb_cli_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let elf_path = tmp_dir.join("zvbb_zvfhmin.elf");
    std::fs::write(&elf_path, &elf_bytes).unwrap();

    // Reject --zvbb / --zvfhmin without --rvv.
    for flag in ["--zvbb", "--zvfhmin"] {
        let out = Command::new(bin)
            .args(["run", elf_path.to_str().unwrap(), flag])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{flag} without --rvv must exit 2"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("requires --rvv"), "{stderr}");
    }

    // Run public ELF via CLI with --isa rva23-scalar --rvv --zvbb --zvfhmin.
    let ok = Command::new(bin)
        .args([
            "run",
            elf_path.to_str().unwrap(),
            "--isa",
            "rva23-scalar",
            "--rvv",
            "--zvbb",
            "--zvfhmin",
            "--max-cycles",
            "1000",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(
        ok.status.success(),
        "CLI failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("Status:     SUCCESS"), "{stdout}");

    // MachineConfig::with_rvv_with_features works in both Native and TLM modes.
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    for use_tlm in [false, true] {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_rvv_with_features(256, RvvFeatures::RVA23)
            .unwrap();
        cfg.isa = IsaProfile::Rva23Scalar;
        if use_tlm {
            cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        }
        let res = load_and_run_image_with_config_and_rx(
            image.clone(),
            cfg,
            Some(1000),
            None,
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(res.exit_code, 0, "tlm={use_tlm} failed: {res:?}");
        assert!(res.error.is_none());
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
