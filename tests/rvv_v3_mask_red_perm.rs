//! Integration tests for RVV 1.0 Milestone V3 Slice B:
//! mask logical & manipulation, integer reductions, scalar-vector & whole-register moves,
//! slides, gathers, and compress (`src/ext/rvv/mask_perm.rs`).

#[allow(dead_code)]
mod common;

use ruscv_sim::core::observation::Observation;
use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{PrivilegeMode, RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::rvv::{CSR_VL, CSR_VSTART, VTYPE_VILL};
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

const FUNCT3_OPIVV: u32 = 0b000;
const FUNCT3_OPMVV: u32 = 0b010;
const FUNCT3_OPIVI: u32 = 0b011;
const FUNCT3_OPIVX: u32 = 0b100;
const FUNCT3_OPMVX: u32 = 0b110;

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_opv(funct6: u32, vm: bool, vs2: u32, vs1_rs1_imm: u32, funct3: u32, vd: u32) -> u32 {
    ((funct6 & 0x3F) << 26)
        | ((vm as u32) << 25)
        | ((vs2 & 0x1F) << 20)
        | ((vs1_rs1_imm & 0x1F) << 15)
        | ((funct3 & 0x7) << 12)
        | ((vd & 0x1F) << 7)
        | 0x57
}

#[allow(clippy::too_many_arguments)]
const fn enc_vec_mem(
    nf_raw: u32,
    mew: u32,
    mop: u32,
    vm: bool,
    rs2_or_lumop: u32,
    rs1: u32,
    width: u32,
    vd_or_vs3: u32,
    opcode: u32,
) -> u32 {
    ((nf_raw & 0x7) << 29)
        | ((mew & 1) << 28)
        | ((mop & 0x3) << 26)
        | ((vm as u32) << 25)
        | ((rs2_or_lumop & 0x1F) << 20)
        | ((rs1 & 0x1F) << 15)
        | ((width & 0x7) << 12)
        | ((vd_or_vs3 & 0x1F) << 7)
        | (opcode & 0x7F)
}

const fn enc_vle(vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b00000, rs1, width, vd, 0x07)
}

const fn enc_vse(vs3: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b00000, rs1, width, vs3, 0x27)
}

const fn enc_vlm(vd: u32, rs1: u32) -> u32 {
    enc_vec_mem(0, 0, 0b00, true, 0b01011, rs1, WIDTH_8, vd, 0x07)
}

const fn enc_vsm(vs3: u32, rs1: u32) -> u32 {
    enc_vec_mem(0, 0, 0b00, true, 0b01011, rs1, WIDTH_8, vs3, 0x27)
}

const fn enc_vlr(n: u32, vd: u32, rs1: u32) -> u32 {
    enc_vec_mem(n - 1, 0, 0b00, true, 0b01000, rs1, WIDTH_8, vd, 0x07)
}

const fn enc_vsr(n: u32, vs3: u32, rs1: u32) -> u32 {
    enc_vec_mem(n - 1, 0, 0b00, true, 0b01000, rs1, WIDTH_8, vs3, 0x27)
}

// Mask-register logical
const fn enc_vmandn(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x18, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmand(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x19, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmor(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1A, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmxor(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1B, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmorn(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1C, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmnand(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1D, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmnor(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1E, true, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vmxnor(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x1F, true, vs2, vs1, FUNCT3_OPMVV, vd)
}

// Mask population, find-first, set-before/only/including-first, iota, id
const fn enc_vcpop(rd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x10, vm, vs2, 0b10000, FUNCT3_OPMVV, rd)
}
const fn enc_vfirst(rd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x10, vm, vs2, 0b10001, FUNCT3_OPMVV, rd)
}
const fn enc_vmsbf(vd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x14, vm, vs2, 0b00001, FUNCT3_OPMVV, vd)
}
const fn enc_vmsof(vd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x14, vm, vs2, 0b00010, FUNCT3_OPMVV, vd)
}
const fn enc_vmsif(vd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x14, vm, vs2, 0b00011, FUNCT3_OPMVV, vd)
}
const fn enc_viota(vd: u32, vs2: u32, vm: bool) -> u32 {
    enc_opv(0x14, vm, vs2, 0b10000, FUNCT3_OPMVV, vd)
}
const fn enc_vid(vd: u32, vm: bool) -> u32 {
    enc_opv(0x14, vm, 0, 0b10001, FUNCT3_OPMVV, vd)
}

// Integer reductions
const fn enc_vredsum(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x00, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredand(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x01, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredor(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x02, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredxor(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x03, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredminu(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x04, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredmin(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x05, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredmaxu(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x06, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vredmax(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x07, vm, vs2, vs1, FUNCT3_OPMVV, vd)
}
const fn enc_vwredsumu(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x30, vm, vs2, vs1, FUNCT3_OPIVV, vd)
}
const fn enc_vwredsum(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x31, vm, vs2, vs1, FUNCT3_OPIVV, vd)
}

// Scalar-vector & whole-register moves
const fn enc_vmv_x_s(rd: u32, vs2: u32) -> u32 {
    enc_opv(0x10, true, vs2, 0, FUNCT3_OPMVV, rd)
}
const fn enc_vmv_s_x(vd: u32, rs1: u32) -> u32 {
    enc_opv(0x10, true, 0, rs1, FUNCT3_OPMVX, vd)
}
const fn enc_vmvnr(n: u32, vd: u32, vs2: u32) -> u32 {
    enc_opv(0x27, true, vs2, n - 1, FUNCT3_OPIVI, vd)
}

// Slides
const fn enc_vslideup_vx(vd: u32, vs2: u32, rs1: u32, vm: bool) -> u32 {
    enc_opv(0x0E, vm, vs2, rs1, FUNCT3_OPIVX, vd)
}
const fn enc_vslideup_vi(vd: u32, vs2: u32, uimm: u32, vm: bool) -> u32 {
    enc_opv(0x0E, vm, vs2, uimm, FUNCT3_OPIVI, vd)
}
const fn enc_vslidedown_vx(vd: u32, vs2: u32, rs1: u32, vm: bool) -> u32 {
    enc_opv(0x0F, vm, vs2, rs1, FUNCT3_OPIVX, vd)
}
const fn enc_vslidedown_vi(vd: u32, vs2: u32, uimm: u32, vm: bool) -> u32 {
    enc_opv(0x0F, vm, vs2, uimm, FUNCT3_OPIVI, vd)
}
const fn enc_vslide1up_vx(vd: u32, vs2: u32, rs1: u32, vm: bool) -> u32 {
    enc_opv(0x0E, vm, vs2, rs1, FUNCT3_OPMVX, vd)
}
const fn enc_vslide1down_vx(vd: u32, vs2: u32, rs1: u32, vm: bool) -> u32 {
    enc_opv(0x0F, vm, vs2, rs1, FUNCT3_OPMVX, vd)
}

// Gathers & Compress
const fn enc_vrgather_vv(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x0C, vm, vs2, vs1, FUNCT3_OPIVV, vd)
}
const fn enc_vrgather_vx(vd: u32, vs2: u32, rs1: u32, vm: bool) -> u32 {
    enc_opv(0x0C, vm, vs2, rs1, FUNCT3_OPIVX, vd)
}
const fn enc_vrgather_vi(vd: u32, vs2: u32, uimm: u32, vm: bool) -> u32 {
    enc_opv(0x0C, vm, vs2, uimm, FUNCT3_OPIVI, vd)
}
const fn enc_vrgatherei16_vv(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    enc_opv(0x0E, vm, vs2, vs1, FUNCT3_OPIVV, vd)
}
const fn enc_vcompress(vd: u32, vs2: u32, vs1: u32) -> u32 {
    enc_opv(0x17, true, vs2, vs1, FUNCT3_OPMVV, vd)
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
        .write(machine::MSTATUS, (cur & !mstatus::VS) | mstatus::VS_INITIAL)
        .unwrap();
    (core, ram)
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

fn set_mstatus_vs(core: &mut RiscvCore, vs: u64) {
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, (cur & !mstatus::VS) | vs)
        .unwrap();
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
        assert!(turns < 2000, "exceeded step limit");
    }
}

fn run_single_instr(core: &mut RiscvCore, word: u32, ram: &Arc<Mutex<SimpleMemory>>) {
    let pc_off = (core.state().pc - RAM_BASE) as usize;
    ram.lock().unwrap().write_word(pc_off as u64, word).unwrap();
    let mut turns = 0usize;
    loop {
        let res = core.step_transition(false);
        turns += 1;
        match res.outcome {
            StepOutcome::InstructionRetired(_) => break,
            StepOutcome::InstructionInProgress(_) => {}
            other => panic!("expected retirement for {word:#010x}, got {other:?}"),
        }
        assert!(turns < 500, "exceeded step limit on {word:#010x}");
    }
}

#[test]
fn mask_logical_all_eight_ops_vstart_and_self_overlap() {
    // VLEN=128, SEW=8, LMUL=1 => VLMAX=16. Set vl=10, test all 8 ops with prestart & tail checks.
    // v1 = vs1, v2 = vs2, v3 = initial vd pattern (0xA55A), v4..v11 store outputs.
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 0)), // vl = x10 = 10
        enc_vlm(1, 11),                                     // v1 = [x11]
        enc_vlm(2, 12),                                     // v2 = [x12]
        enc_vlr(1, 3, 13),                                  // v3 = pre-seeded vd (16 bytes)
        enc_vlr(1, 4, 13),
        enc_vmandn(4, 2, 1),
        enc_vlr(1, 5, 13),
        enc_vmand(5, 2, 1),
        enc_vlr(1, 6, 13),
        enc_vmor(6, 2, 1),
        enc_vlr(1, 7, 13),
        enc_vmxor(7, 2, 1),
        enc_vlr(1, 8, 13),
        enc_vmorn(8, 2, 1),
        enc_vlr(1, 9, 13),
        enc_vmnand(9, 2, 1),
        enc_vlr(1, 10, 13),
        enc_vmnor(10, 2, 1),
        enc_vlr(1, 11, 13),
        enc_vmxnor(11, 2, 1),
        // Store results v4..v11 to [x14 + 0..128]
        enc_vsm(4, 14),
        enc_vsm(5, 15),
        enc_vsm(6, 16),
        enc_vsm(7, 17),
        enc_vsm(8, 18),
        enc_vsm(9, 19),
        enc_vsm(10, 20),
        enc_vsm(11, 21),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    let vs1_bits: u16 = 0b11_1100_1100_1010; // low 10 bits: 00_1100_1010 (0x0CA), upper 6 bits: 1111_00
    let vs2_bits: u16 = 0b01_0110_1010_1100; // low 10 bits: 10_1010_1100 (0x2AC)
    let seed_bytes = [0xA5u8; 16];
    {
        let mut m = ram.lock().unwrap();
        m.write_half(0x1000, vs1_bits).unwrap();
        m.write_half(0x1020, vs2_bits).unwrap();
        for (idx, &b) in seed_bytes.iter().enumerate() {
            m.write_byte(0x1040 + idx as u64, b).unwrap();
        }
    }
    core.state_mut().regs[10] = 10;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    for r in 0..8u64 {
        core.state_mut().regs[14 + r as usize] = RAM_BASE + 0x2000 + r * 16;
    }

    step_n(&mut core, code.len());
    assert_eq!(read_vstart(&core), 0);

    let a = vs2_bits;
    let b = vs1_bits;
    let expected_ops: [u16; 8] = [
        a & !b,   // vmandn
        a & b,    // vmand
        a | b,    // vmor
        a ^ b,    // vmxor
        a | !b,   // vmorn
        !(a & b), // vmnand
        !(a | b), // vmnor
        !(a ^ b), // vmxnor
    ];
    let seed16 = u16::from_le_bytes([0xA5, 0xA5]);
    let vl_mask = (1u16 << 10) - 1;
    let m = ram.lock().unwrap();
    for (idx, &exp_raw) in expected_ops.iter().enumerate() {
        let got = m.read_half(0x2000 + (idx as u64) * 16).unwrap();
        let expected = (exp_raw & vl_mask) | (seed16 & !vl_mask);
        assert_eq!(got, expected, "mask logical op #{idx} mismatch");
    }
    drop(m);

    // Check vstart > 0 (prestart 0..3 undisturbed) and self-overlap vmxor.mm v12, v12, v12 (clears active bits)
    run_single_instr(&mut core, enc_vlr(1, 12, 13), &ram); // v12 = 0xA5..
    write_vstart(&mut core, 3);
    run_single_instr(&mut core, enc_vmxor(12, 12, 12), &ram);
    assert_eq!(read_vstart(&core), 0);
    run_single_instr(&mut core, enc_vsm(12, 14), &ram);
    let got_vstart = ram.lock().unwrap().read_half(0x2000).unwrap();
    // bits 0..3 keep seed16 (0b101), bits 3..10 become 0, bits 10..16 keep seed16
    let expected_vstart = (seed16 & 0b111) | (seed16 & !vl_mask);
    assert_eq!(got_vstart, expected_vstart);

    // Check vstart >= vl clears vstart and leaves vd undisturbed
    run_single_instr(&mut core, enc_vlr(1, 12, 13), &ram);
    write_vstart(&mut core, 10);
    run_single_instr(&mut core, enc_vmxnor(12, 12, 12), &ram);
    assert_eq!(read_vstart(&core), 0);
    run_single_instr(&mut core, enc_vsm(12, 14), &ram);
    assert_eq!(ram.lock().unwrap().read_half(0x2000).unwrap(), seed16);
}

#[test]
fn mask_pop_first_sbf_sof_sif_iota_and_vid() {
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, true, 1, 1)), // SEW=16, LMUL=2, vl=10
        enc_vlm(0, 11),                                    // v0 = mask
        enc_vlm(1, 12),                                    // v1 = vs2
        // vcpop & vfirst (unmasked and masked, including vs2==v0 masked)
        enc_vcpop(5, 1, true),
        enc_vcpop(6, 1, false),
        enc_vfirst(7, 1, true),
        enc_vfirst(8, 1, false),
        enc_vcpop(9, 0, false),
        // vmsbf, vmsof, vmsif (masked, with pre-seeded vd in v2..v4)
        enc_vlr(1, 2, 13),
        enc_vlr(1, 3, 13),
        enc_vlr(1, 4, 13),
        enc_vmsbf(2, 1, false),
        enc_vmsof(3, 1, false),
        enc_vmsif(4, 1, false),
        enc_vsm(2, 14),
        enc_vsm(3, 15),
        enc_vsm(4, 16),
        // viota.m v6, v1, v0.t (LMUL=2 -> v6, v7), pre-seeded with 0x7777
        enc_vlr(2, 6, 13),
        enc_viota(6, 1, false),
        enc_vse(6, 17, WIDTH_16, true),
        // vid.v v8, v0.t (LMUL=2 -> v8, v9), pre-seeded with 0x7777
        enc_vlr(2, 8, 13),
        enc_vid(8, false),
        enc_vse(8, 18, WIDTH_16, true),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    // vl = 10:
    // mask v0 = 0b11_1101_1010 (active bits: 1, 3, 4, 6, 7, 8, 9)
    // vs2  v1 = 0b10_0110_0101 (bits set: 0, 2, 5, 6, 9; plus bit 12 set in tail!)
    // active & vs2: bits 6, 9! (bits 0, 2, 5 are masked off!)
    let v0_bits: u16 = 0b0000_0011_1101_1010;
    let v1_bits: u16 = 0b0001_0010_0110_0101;
    let seed = [0x77u8; 32];
    {
        let mut m = ram.lock().unwrap();
        m.write_half(0x1000, v0_bits).unwrap();
        m.write_half(0x1020, v1_bits).unwrap();
        for (i, &b) in seed.iter().enumerate() {
            m.write_byte(0x1040 + i as u64, b).unwrap();
        }
    }
    core.state_mut().regs[10] = 10;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    core.state_mut().regs[14] = RAM_BASE + 0x2000;
    core.state_mut().regs[15] = RAM_BASE + 0x2020;
    core.state_mut().regs[16] = RAM_BASE + 0x2040;
    core.state_mut().regs[17] = RAM_BASE + 0x2100;
    core.state_mut().regs[18] = RAM_BASE + 0x2200;

    // Step up through vcpop/vfirst after setting VS=Clean to verify vcpop/vfirst keep VS=Clean
    step_n(&mut core, 3); // vsetvli + 2x vlm (VS is Dirty)
    set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
    step_n(&mut core, 5); // 5x vcpop/vfirst
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_CLEAN,
        "vcpop.m / vfirst.m with vstart==0 must leave mstatus.VS == Clean"
    );
    assert_eq!(core.state().regs[5], 5); // vs2 bits 0,2,5,6,9 -> 5
    assert_eq!(core.state().regs[6], 2); // active & vs2: bits 6, 9 -> count 2
    assert_eq!(core.state().regs[7], 0); // unmasked first bit: 0
    assert_eq!(core.state().regs[8], 6); // masked first bit: 6
    assert_eq!(core.state().regs[9], 7); // vcpop v0, v0.t => popcount(v0[0..10]) = 7

    // Run rest of sequence
    step_n(&mut core, code.len() - 8);
    let m = ram.lock().unwrap();
    let seed16 = 0x7777u16;
    let sbf = m.read_half(0x2000).unwrap();
    let sof = m.read_half(0x2020).unwrap();
    let sif = m.read_half(0x2040).unwrap();
    // Active bits: 1,3,4,6,7,8,9. First active set bit is 6.
    // Inactive bits 0,2,5 and tail 10..16 retain seed16 (0x7777 = 0b0111_0111_0111_0111).
    let inactive_or_tail = !v0_bits; // bits 0,2,5 and 10..15
    assert_eq!(sbf & inactive_or_tail, seed16 & inactive_or_tail);
    assert_eq!(sbf & v0_bits, (1 << 1) | (1 << 3) | (1 << 4)); // before 6
    assert_eq!(sof & inactive_or_tail, seed16 & inactive_or_tail);
    assert_eq!(sof & v0_bits, 1 << 6); // only 6
    assert_eq!(sif & inactive_or_tail, seed16 & inactive_or_tail);
    assert_eq!(sif & v0_bits, (1 << 1) | (1 << 3) | (1 << 4) | (1 << 6)); // up to & incl 6

    // Check viota.m:
    // i=0(off):0x7777, i=1(on,vs2=0):0, i=2(off):0x7777, i=3(on,0):0, i=4(on,0):0,
    // i=5(off):0x7777, i=6(on,vs2=1):0 (sum->1), i=7(on,0):1, i=8(on,0):1, i=9(on,vs2=1):1 (sum->2)
    let exp_iota: [u16; 10] = [0x7777, 0, 0x7777, 0, 0, 0x7777, 0, 1, 1, 1];
    for (i, &exp) in exp_iota.iter().enumerate() {
        assert_eq!(
            m.read_half(0x2100 + (i as u64) * 2).unwrap(),
            exp,
            "viota lane {i}"
        );
    }
    // Check vid.v: active lanes get i, inactive lanes keep 0x7777
    for i in 0..10u16 {
        let active = ((v0_bits >> i) & 1) != 0;
        let exp = if active { i } else { 0x7777 };
        assert_eq!(
            m.read_half(0x2200 + u64::from(i) * 2).unwrap(),
            exp,
            "vid lane {i}"
        );
    }
    drop(m);

    // Also test vfirst = -1 when no bit set, vl=0 on vcpop/vfirst, and vid with vstart > 0
    ram.lock().unwrap().write_half(0x1020, 0).unwrap();
    run_single_instr(&mut core, enc_vlm(1, 12), &ram);
    run_single_instr(&mut core, enc_vfirst(5, 1, true), &ram);
    assert_eq!(core.state().regs[5], u64::MAX);

    // vid with vstart = 4 (lanes 0..4 stay 0x7777)
    run_single_instr(&mut core, enc_vlr(2, 8, 13), &ram);
    write_vstart(&mut core, 4);
    run_single_instr(&mut core, enc_vid(8, true), &ram);
    assert_eq!(read_vstart(&core), 0);
    run_single_instr(&mut core, enc_vse(8, 18, WIDTH_16, true), &ram);
    let m = ram.lock().unwrap();
    for i in 0..10u16 {
        let exp = if i < 4 { 0x7777 } else { i };
        assert_eq!(m.read_half(0x2200 + u64::from(i) * 2).unwrap(), exp);
    }
    drop(m);

    // vmsbf/vmsof/vmsif unmasked with all-zeros vs2: sbf=all 1s, sof=all 0s, sif=all 1s
    run_single_instr(&mut core, enc_vmsbf(2, 1, true), &ram);
    run_single_instr(&mut core, enc_vmsof(3, 1, true), &ram);
    run_single_instr(&mut core, enc_vmsif(4, 1, true), &ram);
    run_single_instr(&mut core, enc_vsm(2, 14), &ram);
    run_single_instr(&mut core, enc_vsm(3, 15), &ram);
    run_single_instr(&mut core, enc_vsm(4, 16), &ram);
    let m = ram.lock().unwrap();
    assert_eq!(m.read_half(0x2000).unwrap() & 0x3FF, 0x3FF);
    assert_eq!(m.read_half(0x2020).unwrap() & 0x3FF, 0x000);
    assert_eq!(m.read_half(0x2040).unwrap() & 0x3FF, 0x3FF);
}

#[test]
fn integer_reductions_single_and_widening_including_vl0_and_masked_vd0() {
    // SEW=16, LMUL=2 (VLMAX=16), vl=6.
    // Note: vd=v3 and vs1=v5 are intentionally NOT aligned to LMUL=2 (legal for reductions!).
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, true, 1, 1)), // SEW=16, LMUL=2, vl=6
        enc_vlm(0, 11),                                    // v0 = mask
        enc_vle(2, 12, WIDTH_16, true),                    // vs2 = v2..v3
        enc_vlr(1, 5, 13),                                 // vs1 = v5 (elem 0 = seed)
        enc_vlr(1, 3, 14),                                 // vd  = v3 (pre-seeded tail check)
        // All 8 single-width reductions (unmasked) -> v3, then store v3 via vs1r.v
        enc_vredsum(3, 2, 5, true),
        enc_vsr(1, 3, 15),
        enc_vredand(3, 2, 5, true),
        enc_vsr(1, 3, 16),
        enc_vredor(3, 2, 5, true),
        enc_vsr(1, 3, 17),
        enc_vredxor(3, 2, 5, true),
        enc_vsr(1, 3, 18),
        enc_vredminu(3, 2, 5, true),
        enc_vsr(1, 3, 19),
        enc_vredmin(3, 2, 5, true),
        enc_vsr(1, 3, 20),
        enc_vredmaxu(3, 2, 5, true),
        enc_vsr(1, 3, 21),
        enc_vredmax(3, 2, 5, true),
        enc_vsr(1, 3, 22),
        // Masked reduction with vd == 0 (ALLOWED per RVV 1.0 §5.3!)
        enc_vredsum(0, 2, 5, false),
        enc_vsr(1, 0, 23),
        // Widening reductions (SEW=16 -> 2*SEW=32)
        enc_vlr(1, 7, 24), // wide vs1 = v7
        enc_vwredsumu(9, 2, 7, true),
        enc_vsr(1, 9, 25),
        enc_vwredsum(9, 2, 7, true),
        enc_vsr(1, 9, 26),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    // vs2 elements [0..6]: [10, -5 (0xFFFB), 0x8001 (-32767), 20, 0x7FFF (32767), 3]
    let elems: [u16; 6] = [10, 0xFFFB, 0x8001, 20, 0x7FFF, 3];
    let vs1_seed: u16 = 0x1004; // 4100
    let wide_seed: u32 = 0x0001_0000;
    let mask_bits: u16 = 0b01_0110; // active: 1, 2, 4
    {
        let mut m = ram.lock().unwrap();
        m.write_half(0x1000, mask_bits).unwrap();
        for (i, &e) in elems.iter().enumerate() {
            m.write_half(0x1020 + (i as u64) * 2, e).unwrap();
        }
        m.write_half(0x1040, vs1_seed).unwrap();
        for i in 0..8u64 {
            m.write_half(0x1060 + i * 2, 0xBEEF).unwrap();
        }
        m.write_word(0x1080, wide_seed).unwrap();
    }
    core.state_mut().regs[10] = 6;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    core.state_mut().regs[14] = RAM_BASE + 0x1060;
    for idx in 0..9u64 {
        core.state_mut().regs[15 + idx as usize] = RAM_BASE + 0x2000 + idx * 16;
    }
    core.state_mut().regs[24] = RAM_BASE + 0x1080;
    core.state_mut().regs[25] = RAM_BASE + 0x2100;
    core.state_mut().regs[26] = RAM_BASE + 0x2120;

    step_n(&mut core, code.len());
    let m = ram.lock().unwrap();
    let exp_sum = elems.iter().fold(vs1_seed, |acc, &x| acc.wrapping_add(x));
    let exp_and = elems.iter().fold(vs1_seed, |acc, &x| acc & x);
    let exp_or = elems.iter().fold(vs1_seed, |acc, &x| acc | x);
    let exp_xor = elems.iter().fold(vs1_seed, |acc, &x| acc ^ x);
    let exp_minu = elems.iter().fold(vs1_seed, |acc, &x| acc.min(x));
    let exp_min = elems
        .iter()
        .fold(vs1_seed as i16, |acc, &x| acc.min(x as i16)) as u16;
    let exp_maxu = elems.iter().fold(vs1_seed, |acc, &x| acc.max(x));
    let exp_max = elems
        .iter()
        .fold(vs1_seed as i16, |acc, &x| acc.max(x as i16)) as u16;

    let expected_single = [
        exp_sum, exp_and, exp_or, exp_xor, exp_minu, exp_min, exp_maxu, exp_max,
    ];
    for (idx, &exp) in expected_single.iter().enumerate() {
        let base = 0x2000 + (idx as u64) * 16;
        assert_eq!(m.read_half(base).unwrap(), exp, "vred #{idx} elem 0");
        // Tail elements 1..8 of v3 must stay 0xBEEF undisturbed
        for t in 1..8u64 {
            assert_eq!(
                m.read_half(base + t * 2).unwrap(),
                0xBEEF,
                "vred #{idx} tail {t}"
            );
        }
    }

    // Masked vredsum into v0: active indices 1, 2, 4 => vs1_seed + elems[1] + elems[2] + elems[4]
    let exp_masked = vs1_seed
        .wrapping_add(elems[1])
        .wrapping_add(elems[2])
        .wrapping_add(elems[4]);
    assert_eq!(m.read_half(0x2000 + 8 * 16).unwrap(), exp_masked);

    // Widening reductions
    let exp_wsumu = elems
        .iter()
        .fold(wide_seed, |acc, &x| acc.wrapping_add(u32::from(x)));
    let exp_wsum = elems.iter().fold(wide_seed as i32, |acc, &x| {
        acc.wrapping_add(i32::from(x as i16))
    }) as u32;
    assert_eq!(m.read_word(0x2100).unwrap(), exp_wsumu);
    assert_eq!(m.read_word(0x2120).unwrap(), exp_wsum);
    drop(m);

    // Masked reduction where all active mask bits are 0 => vd[0] = vs1[0]
    ram.lock().unwrap().write_half(0x1000, 0).unwrap();
    run_single_instr(&mut core, enc_vlm(0, 11), &ram);
    run_single_instr(&mut core, enc_vredsum(3, 2, 5, false), &ram);
    run_single_instr(&mut core, enc_vsr(1, 3, 15), &ram);
    assert_eq!(ram.lock().unwrap().read_half(0x2000).unwrap(), vs1_seed);

    // vl == 0 => no-op, vd[0] stays untouched!
    core.state_mut().regs[10] = 0;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, true, 1, 1)),
        &ram,
    );
    assert_eq!(read_vl(&core), 0);
    run_single_instr(&mut core, enc_vlr(1, 3, 14), &ram); // seed 0xBEEF
    run_single_instr(&mut core, enc_vredsum(3, 2, 5, true), &ram);
    run_single_instr(&mut core, enc_vwredsum(9, 2, 7, true), &ram);
    run_single_instr(&mut core, enc_vsr(1, 3, 15), &ram);
    run_single_instr(&mut core, enc_vsr(1, 9, 26), &ram);
    assert_eq!(ram.lock().unwrap().read_half(0x2000).unwrap(), 0xBEEF);
    // SEW=64, LMUL=1 (VLMAX=2): vredmax.vs signed 64-bit & vmv.x.s 64-bit
    core.state_mut().regs[10] = 2;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)),
        &ram,
    );
    {
        let mut m = ram.lock().unwrap();
        m.write_dword(0x1200, (-100i64) as u64).unwrap();
        m.write_dword(0x1208, (-10i64) as u64).unwrap();
        m.write_dword(0x1210, (-50i64) as u64).unwrap();
    }
    core.state_mut().regs[12] = RAM_BASE + 0x1200;
    core.state_mut().regs[13] = RAM_BASE + 0x1210;
    run_single_instr(&mut core, enc_vle(2, 12, WIDTH_64, true), &ram);
    run_single_instr(&mut core, enc_vle(5, 13, WIDTH_64, true), &ram);
    run_single_instr(&mut core, enc_vredmax(3, 2, 5, true), &ram);
    run_single_instr(&mut core, enc_vmv_x_s(14, 3), &ram);
    assert_eq!(core.state().regs[14], (-10i64) as u64);

    // Fractional LMUL=1/2 at SEW=32 (VLMAX=2): viota.m & vid.v
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 7)),
        &ram,
    );
    assert_eq!(read_vl(&core), 2);
    run_single_instr(&mut core, enc_vid(4, true), &ram);
    run_single_instr(&mut core, enc_vse(4, 15, WIDTH_32, true), &ram);
    let m = ram.lock().unwrap();
    assert_eq!(m.read_word(0x2000).unwrap(), 0);
    assert_eq!(m.read_word(0x2004).unwrap(), 1);
}

#[test]
fn scalar_vector_and_whole_register_moves() {
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 1)), // SEW=8, LMUL=2, vl=0!
        // vmv.s.x with vl == 0 must NOT modify v3[0]
        enc_vlr(1, 3, 11),
        enc_vmv_s_x(3, 12),
        enc_vsr(1, 3, 13),
        // vmv.x.s with vl == 0 STILL reads & sign-extends v3[0] (0x85 -> -123)
        enc_vmv_x_s(14, 3),
        // Now set vl=4, test vmv.s.x writes elem 0 only, and vmv.x.s at SEW=32
        enc_vsetvli(0, 15, vtype_bits(false, false, 0, 0)), // SEW=8, vl=4
        enc_vmv_s_x(3, 12),
        enc_vsr(1, 3, 16),
        enc_vsetvli(0, 15, vtype_bits(false, false, 2, 0)), // SEW=32, vl=4
        enc_vmv_x_s(17, 3),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        // Seed 16 bytes: [0x85, 0xFF, 0xFF, 0x7F, 0x11, ...]
        let seed = [
            0x85u8, 0xFF, 0xFF, 0x7F, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA,
            0xBB, 0xCC,
        ];
        for (i, &b) in seed.iter().enumerate() {
            m.write_byte(0x1000 + i as u64, b).unwrap();
        }
    }
    core.state_mut().regs[10] = 0;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = 0xDEAD_BEEF_CAFE_0042;
    core.state_mut().regs[13] = RAM_BASE + 0x2000;
    core.state_mut().regs[15] = 4;
    core.state_mut().regs[16] = RAM_BASE + 0x2020;

    step_n(&mut core, code.len());
    let m = ram.lock().unwrap();
    assert_eq!(m.read_byte(0x2000).unwrap(), 0x85); // vl=0 left v3[0] unchanged
    assert_eq!(core.state().regs[14], (-123i64) as u64); // 0x85 sign-extended
    assert_eq!(m.read_byte(0x2020).unwrap(), 0x42); // vl=4 wrote low 8 bits
    assert_eq!(m.read_byte(0x2021).unwrap(), 0xFF); // elem 1 undisturbed
                                                    // SEW=32 read of [0x42, 0xFF, 0xFF, 0x7F] = 0x7FFF_FF42 (positive)
    assert_eq!(core.state().regs[17], 0x7FFF_FF42);
    drop(m);

    // vmv.x.s with vstart > 0 STILL reads element 0 and clears vstart = 0!
    write_vstart(&mut core, 3);
    run_single_instr(&mut core, enc_vmv_x_s(18, 3), &ram);
    assert_eq!(core.state().regs[18], 0x7FFF_FF42);
    assert_eq!(read_vstart(&core), 0);

    // Whole-register moves: depend on `vtype` (EEW = SEW) so `vill == 1` must trap
    // with IllegalInstruction, preserving both destination registers and `vstart`.
    core.state_mut().regs[19] = 0xFF; // reserved SEW/LMUL -> vill=1, vl=0
    run_single_instr(&mut core, enc_vsetvli(0, 0, 0x38), &ram);
    assert_eq!(
        core.read_csr_as_machine(ruscv_sim::ext::rvv::CSR_VTYPE)
            .unwrap(),
        VTYPE_VILL
    );
    // Load 4 regs v8..v11 from 0x1100, and seed v16..v19 from 0x1200
    {
        let mut m = ram.lock().unwrap();
        for i in 0..64u64 {
            m.write_byte(0x1100 + i, (i + 1) as u8).unwrap();
            m.write_byte(0x1200 + i, 0xAA).unwrap();
        }
    }
    core.state_mut().regs[20] = RAM_BASE + 0x1100;
    core.state_mut().regs[21] = RAM_BASE + 0x1200;
    core.state_mut().regs[22] = RAM_BASE + 0x2300;
    run_single_instr(&mut core, enc_vlr(4, 8, 20), &ram);
    run_single_instr(&mut core, enc_vlr(4, 16, 21), &ram);
    write_vstart(&mut core, 20);
    {
        let pc = core.state().pc;
        ram.lock()
            .unwrap()
            .write_word(pc - RAM_BASE, enc_vmvnr(4, 16, 8))
            .unwrap();
        let res = core.step_transition(false);
        assert!(
            matches!(
                res.outcome,
                StepOutcome::TrapEntered(info)
                    if info.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
            ),
            "vmv4r.v with vill=1 must trap as IllegalInstruction, got {:?}",
            res.outcome
        );
        // Restore PC after trap so we can inspect destination and continue.
        core.state_mut().pc = pc;
    }
    assert_eq!(
        read_vstart(&core),
        20,
        "vmv4r.v trap under vill=1 must preserve vstart"
    );
    write_vstart(&mut core, 0);
    run_single_instr(&mut core, enc_vsr(4, 16, 22), &ram);
    {
        let m = ram.lock().unwrap();
        for i in 0..64u64 {
            assert_eq!(
                m.read_byte(0x2300 + i).unwrap(),
                0xAA,
                "vmv4r.v trap under vill=1 must preserve dst byte {i}"
            );
        }
    }

    // With valid vtype (e8, m1) and vl = 0 (rs1 != x0 with regs[rs1] == 0 clears vill),
    // whole-register moves ignore vl and honor vstart.
    core.state_mut().regs[19] = 0;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 19, vtype_bits(false, false, 0, 0)),
        &ram,
    );
    assert_eq!(read_vl(&core), 0);
    // Copy v8..v11 -> v16..v19 with vstart = 20 (bytes 0..20 stay 0xAA, 20..64 copied)
    write_vstart(&mut core, 20);
    run_single_instr(&mut core, enc_vmvnr(4, 16, 8), &ram);
    assert_eq!(read_vstart(&core), 0);
    run_single_instr(&mut core, enc_vsr(4, 16, 22), &ram);
    let m = ram.lock().unwrap();
    for i in 0..64u64 {
        let exp = if i < 20 { 0xAA } else { (i + 1) as u8 };
        assert_eq!(m.read_byte(0x2300 + i).unwrap(), exp, "vmv4r byte {i}");
    }
    drop(m);

    // vmv1r, vmv2r, vmv8r with valid vtype (e8, m1) and vl == 0
    run_single_instr(&mut core, enc_vlr(8, 8, 20), &ram);
    run_single_instr(&mut core, enc_vmvnr(1, 24, 8), &ram);
    run_single_instr(&mut core, enc_vmvnr(2, 26, 8), &ram);
    run_single_instr(&mut core, enc_vmvnr(8, 16, 8), &ram);
    run_single_instr(&mut core, enc_vsr(1, 24, 22), &ram);
    assert_eq!(ram.lock().unwrap().read_byte(0x2300).unwrap(), 1);
    assert_eq!(ram.lock().unwrap().read_byte(0x230F).unwrap(), 16);
}

#[test]
fn slides_gathers_and_compress() {
    // SEW=16, LMUL=2 (VLMAX=16), vl=6
    let code = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 1)), // SEW=16, LMUL=2, vl=6
        enc_vlm(0, 11),                                     // v0 = mask
        enc_vle(2, 12, WIDTH_16, true), // v2..v3 = [10,20,30,40,50,60, 70,80,...]
        enc_vlr(2, 4, 13),              // v4..v5 pre-seeded with 0x9999
        // 1. vslideup.vi v4, v2, 2 (0..2 keep 0x9999, 2..6 get [10,20,30,40])
        enc_vslideup_vi(4, 2, 2, true),
        enc_vse(4, 14, WIDTH_16, true),
        // 2. vslideup.vx v4, v2, x15 (offset = 1), masked with v0
        enc_vlr(2, 4, 13),
        enc_vslideup_vx(4, 2, 15, false),
        enc_vse(4, 16, WIDTH_16, true),
        // 3. vslidedown.vi v4, v2, 4 (reads past vl up to VLMAX=16!)
        // Make sure full VLMAX=16 of v2..v3 is loaded first (rd != x0 sets vl = VLMAX!)
        enc_vsetvli(31, 0, vtype_bits(false, false, 1, 1)), // vl = VLMAX = 16
        enc_vle(2, 12, WIDTH_16, true),
        enc_vsetvli(0, 10, vtype_bits(false, false, 1, 1)), // vl = 6
        enc_vslidedown_vi(4, 2, 12, true), // idx 12..17 => [130, 140, 150, 160, 0, 0]
        enc_vse(4, 17, WIDTH_16, true),
        // 4. vslidedown.vx in-place (vd == vs2 ALLOWED!)
        enc_vlr(2, 6, 12),
        enc_vslidedown_vx(6, 6, 15, true), // offset = 1 -> [20,30,40,50,60,70]
        enc_vse(6, 18, WIDTH_16, true),
        // 5. vslide1up.vx & vslide1down.vx (vslide1down in-place vd == vs2!)
        enc_vslide1up_vx(4, 2, 19, true), // [0x555, 10, 20, 30, 40, 50]
        enc_vse(4, 20, WIDTH_16, true),
        enc_vlr(2, 6, 12),
        enc_vslide1down_vx(6, 6, 19, true), // [20, 30, 40, 50, 60, 0x555]
        enc_vse(6, 21, WIDTH_16, true),
        // 6. Gathers: vrgather.{vv, vx, vi}, vrgatherei16.vv
        enc_vle(8, 22, WIDTH_16, true), // v8..v9 = indices [5, 16, 0, 15, 2, 99]
        enc_vrgather_vv(4, 2, 8, true), // [60, 0, 10, 160, 30, 0]
        enc_vse(4, 23, WIDTH_16, true),
        enc_vrgather_vx(4, 2, 15, true), // idx=1 -> all 20
        enc_vse(4, 24, WIDTH_16, true),
        enc_vrgather_vi(4, 2, 3, true), // idx=3 -> all 40
        enc_vse(4, 25, WIDTH_16, true),
        // 7. vcompress.vm v4, v2, v0 (mask v0 selects indices 1, 2, 4 -> [20, 30, 50], tail undisturbed)
        enc_vlr(2, 4, 13),
        enc_vcompress(4, 2, 0),
        enc_vse(4, 26, WIDTH_16, true),
    ];
    let (mut core, ram) = setup_core(
        &code,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        m.write_half(0x1000, 0b01_0110).unwrap(); // v0 bits 1,2,4
        for i in 0..16u16 {
            m.write_half(0x1020 + u64::from(i) * 2, (i + 1) * 10)
                .unwrap();
            m.write_half(0x1040 + u64::from(i) * 2, 0x9999).unwrap();
        }
        let idxs: [u16; 6] = [5, 16, 0, 15, 2, 99];
        for (i, &idx) in idxs.iter().enumerate() {
            m.write_half(0x1080 + (i as u64) * 2, idx).unwrap();
        }
    }
    core.state_mut().regs[10] = 6;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x1020;
    core.state_mut().regs[13] = RAM_BASE + 0x1040;
    core.state_mut().regs[14] = RAM_BASE + 0x2000;
    core.state_mut().regs[15] = 1;
    core.state_mut().regs[16] = RAM_BASE + 0x2020;
    core.state_mut().regs[17] = RAM_BASE + 0x2040;
    core.state_mut().regs[18] = RAM_BASE + 0x2060;
    core.state_mut().regs[19] = 0x555;
    core.state_mut().regs[20] = RAM_BASE + 0x2080;
    core.state_mut().regs[21] = RAM_BASE + 0x20A0;
    core.state_mut().regs[22] = RAM_BASE + 0x1080;
    core.state_mut().regs[23] = RAM_BASE + 0x20C0;
    core.state_mut().regs[24] = RAM_BASE + 0x20E0;
    core.state_mut().regs[25] = RAM_BASE + 0x2100;
    core.state_mut().regs[26] = RAM_BASE + 0x2120;

    step_n(&mut core, code.len());
    let m = ram.lock().unwrap();
    let check_u16 = |off: u64, exp: &[u16], label: &str| {
        for (i, &e) in exp.iter().enumerate() {
            assert_eq!(
                m.read_half(off + (i as u64) * 2).unwrap(),
                e,
                "{label} lane {i}"
            );
        }
    };
    check_u16(0x2000, &[0x9999, 0x9999, 10, 20, 30, 40], "vslideup.vi");
    check_u16(
        0x2020,
        &[0x9999, 10, 20, 0x9999, 40, 0x9999],
        "vslideup.vx masked",
    );
    check_u16(0x2040, &[130, 140, 150, 160, 0, 0], "vslidedown.vi");
    check_u16(0x2060, &[20, 30, 40, 50, 60, 70], "vslidedown.vx inplace");
    check_u16(0x2080, &[0x555, 10, 20, 30, 40, 50], "vslide1up.vx");
    check_u16(
        0x20A0,
        &[20, 30, 40, 50, 60, 0x555],
        "vslide1down.vx inplace",
    );
    check_u16(0x20C0, &[60, 0, 10, 160, 30, 0], "vrgather.vv");
    check_u16(0x20E0, &[20, 20, 20, 20, 20, 20], "vrgather.vx");
    check_u16(0x2100, &[40, 40, 40, 40, 40, 40], "vrgather.vi");
    check_u16(
        0x2120,
        &[20, 30, 50, 0x9999, 0x9999, 0x9999],
        "vcompress.vm",
    );
    drop(m);

    // Verify huge vrgather.vx index (0x1_0000_0000) at SEW=8 does NOT truncate to 0!
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[15] = 0x1_0000_0000;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 0)),
        &ram,
    );
    run_single_instr(&mut core, enc_vle(2, 12, WIDTH_8, true), &ram);
    run_single_instr(&mut core, enc_vrgather_vx(4, 2, 15, true), &ram);
    run_single_instr(&mut core, enc_vse(4, 24, WIDTH_8, true), &ram);
    assert_eq!(ram.lock().unwrap().read_word(0x20E0).unwrap(), 0);

    // Verify huge vslideup.vx / vslidedown.vx offset (u64::MAX) does not panic or overflow!
    core.state_mut().regs[15] = u64::MAX;
    run_single_instr(&mut core, enc_vlr(1, 4, 13), &ram);
    run_single_instr(&mut core, enc_vslideup_vx(4, 2, 15, true), &ram);
    run_single_instr(&mut core, enc_vse(4, 14, WIDTH_8, true), &ram);
    assert_eq!(ram.lock().unwrap().read_word(0x2000).unwrap(), 0x9999_9999);
    run_single_instr(&mut core, enc_vslidedown_vx(4, 2, 15, true), &ram);
    run_single_instr(&mut core, enc_vse(4, 14, WIDTH_8, true), &ram);
    assert_eq!(ram.lock().unwrap().read_word(0x2000).unwrap(), 0);

    // Verify vrgatherei16.vv at SEW=8, LMUL=2 (VLMAX=32, EMUL_idx=4 -> v8..v11)!
    {
        let mut m = ram.lock().unwrap();
        for i in 0..32u8 {
            m.write_byte(0x1100 + u64::from(i), i + 100).unwrap();
        }
        // Index values (u16): [31, 0, 32 (OOB->0), 15, 1, 65535 (OOB->0)]
        for (i, &idx) in [31u16, 0, 32, 15, 1, 65535].iter().enumerate() {
            m.write_half(0x1140 + (i as u64) * 2, idx).unwrap();
        }
    }
    core.state_mut().regs[10] = 32;
    core.state_mut().regs[12] = RAM_BASE + 0x1100;
    core.state_mut().regs[22] = RAM_BASE + 0x1140;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 1)),
        &ram,
    ); // SEW=8, LMUL=2
    run_single_instr(&mut core, enc_vle(2, 12, WIDTH_8, true), &ram);
    core.state_mut().regs[10] = 6;
    run_single_instr(
        &mut core,
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 1)),
        &ram,
    ); // vl=6
    run_single_instr(&mut core, enc_vle(8, 22, WIDTH_16, true), &ram); // EEW=16, EMUL=4
    run_single_instr(&mut core, enc_vrgatherei16_vv(4, 2, 8, true), &ram);
    run_single_instr(&mut core, enc_vse(4, 23, WIDTH_8, true), &ram);
    let m = ram.lock().unwrap();
    for (i, &exp) in [131u8, 100, 0, 115, 101, 0].iter().enumerate() {
        assert_eq!(m.read_byte(0x20C0 + i as u64).unwrap(), exp);
    }
}

#[test]
fn legality_negative_tests_preserve_vstart() {
    let (mut core, ram) = setup_core(
        &[],
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );

    let mut probe_illegal = |vtype: u64, vstart: u64, instr: u32, label: &str| {
        core.state_mut().privilege = PrivilegeMode::Machine;
        core.state_mut().pc = RAM_BASE;
        if vtype == VTYPE_VILL {
            core.state_mut().regs[10] = 0;
            run_single_instr(&mut core, enc_vsetvli(0, 0, 0x38), &ram);
        } else {
            core.state_mut().regs[10] = 4;
            run_single_instr(&mut core, enc_vsetvli(0, 10, vtype as u32), &ram);
        }
        write_vstart(&mut core, vstart);
        let pc = RAM_BASE + 0x100;
        core.state_mut().pc = pc;
        ram.lock().unwrap().write_word(0x100, instr).unwrap();
        let step = core.step_transition(true);
        let StepOutcome::TrapEntered(trap) = step.outcome else {
            panic!("{label} ({instr:#010x}) must trap IllegalInstruction");
        };
        assert_eq!(
            trap.cause,
            Trap::Exception(ExceptionCause::IllegalInstruction),
            "{label}"
        );
        assert_eq!(trap.mtval, u64::from(instr), "{label}");
        assert_eq!(read_vstart(&core), vstart, "{label}: must preserve vstart");
        if let Some(Observation::Trap(rec)) = &step.observation {
            assert!(rec.effects.vrf.is_empty(), "{label}: zero VRF mutations");
        }
    };

    let vt_sew16_lmul1 = u64::from(vtype_bits(false, false, 1, 0));
    let vt_sew16_lmul2 = u64::from(vtype_bits(false, false, 1, 1));
    let vt_sew64_lmul1 = u64::from(vtype_bits(false, false, 3, 0));
    let vt_sew8_lmul8 = u64::from(vtype_bits(false, false, 0, 3)); // SEW=8, LMUL=8

    // 1. vstart != 0 on ops requiring vstart == 0
    for (instr, name) in [
        (enc_vcpop(5, 2, true), "vcpop vstart!=0"),
        (enc_vfirst(5, 2, true), "vfirst vstart!=0"),
        (enc_vmsbf(4, 2, true), "vmsbf vstart!=0"),
        (enc_vmsof(4, 2, true), "vmsof vstart!=0"),
        (enc_vmsif(4, 2, true), "vmsif vstart!=0"),
        (enc_viota(4, 2, true), "viota vstart!=0"),
        (enc_vredsum(4, 2, 1, true), "vredsum vstart!=0"),
        (enc_vwredsumu(4, 2, 1, true), "vwredsumu vstart!=0"),
        (enc_vwredsum(4, 2, 1, true), "vwredsum vstart!=0"),
        (enc_vcompress(4, 2, 1), "vcompress vstart!=0"),
    ] {
        probe_illegal(vt_sew16_lmul1, 2, instr, name);
    }

    // 2. vm == 0 on ops requiring vm == 1
    for (instr, name) in [
        (enc_opv(0x18, false, 2, 1, FUNCT3_OPMVV, 4), "vmandn vm=0"),
        (enc_opv(0x19, false, 2, 1, FUNCT3_OPMVV, 4), "vmand vm=0"),
        (enc_opv(0x1A, false, 2, 1, FUNCT3_OPMVV, 4), "vmor vm=0"),
        (enc_opv(0x1B, false, 2, 1, FUNCT3_OPMVV, 4), "vmxor vm=0"),
        (enc_opv(0x1C, false, 2, 1, FUNCT3_OPMVV, 4), "vmorn vm=0"),
        (enc_opv(0x1D, false, 2, 1, FUNCT3_OPMVV, 4), "vmnand vm=0"),
        (enc_opv(0x1E, false, 2, 1, FUNCT3_OPMVV, 4), "vmnor vm=0"),
        (enc_opv(0x1F, false, 2, 1, FUNCT3_OPMVV, 4), "vmxnor vm=0"),
        (enc_opv(0x10, false, 2, 0, FUNCT3_OPMVV, 5), "vmv.x.s vm=0"),
        (enc_opv(0x10, false, 0, 5, FUNCT3_OPMVX, 4), "vmv.s.x vm=0"),
        (enc_opv(0x27, false, 2, 0, FUNCT3_OPIVI, 4), "vmv1r vm=0"),
        (
            enc_opv(0x17, false, 2, 1, FUNCT3_OPMVV, 4),
            "vcompress vm=0",
        ),
    ] {
        probe_illegal(vt_sew16_lmul1, 3, instr, name);
    }

    // 3. Masked vd == 0 rejections (all except reductions!)
    for (instr, name) in [
        (enc_vmsbf(0, 2, false), "vmsbf vd=0 masked"),
        (enc_vmsof(0, 2, false), "vmsof vd=0 masked"),
        (enc_vmsif(0, 2, false), "vmsif vd=0 masked"),
        (enc_viota(0, 2, false), "viota vd=0 masked"),
        (enc_vid(0, false), "vid vd=0 masked"),
        (enc_vslideup_vi(0, 2, 1, false), "vslideup vd=0 masked"),
        (enc_vslidedown_vi(0, 2, 1, false), "vslidedown vd=0 masked"),
        (enc_vslide1up_vx(0, 2, 5, false), "vslide1up vd=0 masked"),
        (
            enc_vslide1down_vx(0, 2, 5, false),
            "vslide1down vd=0 masked",
        ),
        (enc_vrgather_vv(0, 2, 1, false), "vrgather.vv vd=0 masked"),
        (enc_vrgather_vx(0, 2, 5, false), "vrgather.vx vd=0 masked"),
        (enc_vrgather_vi(0, 2, 1, false), "vrgather.vi vd=0 masked"),
        (
            enc_vrgatherei16_vv(0, 2, 1, false),
            "vrgatherei16 vd=0 masked",
        ),
    ] {
        probe_illegal(vt_sew16_lmul1, 0, instr, name);
    }

    // 4. Overlap rejections
    probe_illegal(vt_sew16_lmul1, 0, enc_vmsbf(2, 2, true), "vmsbf vd==vs2");
    probe_illegal(vt_sew16_lmul1, 0, enc_vmsof(2, 2, true), "vmsof vd==vs2");
    probe_illegal(vt_sew16_lmul1, 0, enc_vmsif(2, 2, true), "vmsif vd==vs2");
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_viota(4, 5, true),
        "viota vd overlaps vs2",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vslideup_vi(4, 4, 1, true),
        "vslideup vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vslide1up_vx(4, 4, 5, true),
        "vslide1up vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vrgather_vv(4, 4, 1, true),
        "vrgather.vv vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vrgather_vv(4, 2, 4, true),
        "vrgather.vv vd==vs1",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vrgather_vx(4, 4, 5, true),
        "vrgather.vx vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_vrgather_vi(4, 4, 1, true),
        "vrgather.vi vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_vrgatherei16_vv(4, 4, 2, true),
        "vrgatherei16 vd==vs2",
    );
    probe_illegal(
        vt_sew8_lmul8,
        0,
        enc_vrgatherei16_vv(8, 16, 4, true),
        "vrgatherei16 EMUL_idx=16 > 8",
    );
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_vcompress(4, 4, 1),
        "vcompress vd==vs2",
    );
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_vcompress(4, 2, 5),
        "vcompress vd overlaps vs1",
    );

    // 5. Alignment, reserved fields, SEW>32 on vwredsum, and vill
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_vredsum(4, 3, 1, true),
        "vredsum unaligned vs2",
    );
    probe_illegal(
        vt_sew64_lmul1,
        0,
        enc_vwredsumu(4, 2, 1, true),
        "vwredsumu SEW=64",
    );
    probe_illegal(
        vt_sew64_lmul1,
        0,
        enc_vwredsum(4, 2, 1, true),
        "vwredsum SEW=64",
    );
    probe_illegal(
        vt_sew16_lmul2,
        0,
        enc_vrgatherei16_vv(4, 2, 7, true),
        "vrgatherei16 unaligned vs1",
    );
    probe_illegal(vt_sew16_lmul1, 0, enc_vmvnr(2, 3, 2), "vmv2r unaligned vd");
    probe_illegal(vt_sew16_lmul1, 0, enc_vmvnr(4, 4, 2), "vmv4r unaligned vs2");
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_opv(0x14, true, 1, 0b10001, FUNCT3_OPMVV, 4),
        "vid vs2!=0",
    );
    probe_illegal(
        vt_sew16_lmul1,
        0,
        enc_opv(0x10, true, 1, 5, FUNCT3_OPMVX, 4),
        "vmv.s.x vs2!=0",
    );
    probe_illegal(
        VTYPE_VILL,
        0,
        enc_vredsum(4, 2, 1, true),
        "vredsum under vill",
    );
    probe_illegal(VTYPE_VILL, 0, enc_vmv_x_s(5, 2), "vmv.x.s under vill");

    // 6. mstatus.VS == Off gates Slice B instructions
    set_mstatus_vs(&mut core, mstatus::VS_OFF);
    let instr = enc_vmvnr(1, 4, 2);
    core.state_mut().pc = RAM_BASE + 0x100;
    ram.lock().unwrap().write_word(0x100, instr).unwrap();
    let step = core.step_transition(false);
    assert!(matches!(
        step.outcome,
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
}

#[test]
fn public_elf_guest_verifies_mask_reductions_moves_slides_gathers_and_compress() {
    let enc_addi = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    };
    let enc_auipc = |rd: u32, imm20: u32| -> u32 { (imm20 << 12) | (rd << 7) | 0x17 };
    let enc_csrrs = |rd: u32, csr: u16, rs1: u32| -> u32 {
        ((csr as u32) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
    };
    let enc_sw = |rs2: u32, rs1: u32, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (0b010 << 12)
            | ((u & 0x1F) << 7)
            | 0x23
    };
    let enc_lw = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x03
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
    let mut bne_fixups = Vec::<usize>::new();

    // Enable mstatus.VS = Initial
    guest.push(enc_addi(1, 0, 0x200));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    // x11 = BASE + 0x2000 (scratch), x14 = BASE + 0x1000 (.tohost)
    guest.push(enc_auipc(11, 2)); // PC=8 -> x11 = BASE + 0x2008
    guest.push(enc_addi(11, 11, -8));

    // Set SEW=32, LMUL=1, vl=4
    guest.push(enc_addi(10, 0, 4));
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)));

    // Seed data [10, 20, 30, 40] at [x11+0..16] and load into v2
    for (i, &val) in [10i32, 20, 30, 40].iter().enumerate() {
        guest.push(enc_addi(3, 0, val));
        guest.push(enc_sw(3, 11, (i as i32) * 4));
    }
    guest.push(enc_vle(2, 11, WIDTH_32, true));

    // Seed mask v1 = 0b1010 (bits 1, 3) via x3 -> [x11+0x40] -> vlm
    guest.push(enc_addi(3, 0, 0b1010));
    guest.push(enc_sw(3, 11, 0x40));
    guest.push(enc_addi(12, 11, 0x40));
    guest.push(enc_vlm(1, 12));

    // 1. vcpop.m x4, v1 => 2; vfirst.m x5, v1 => 1
    guest.push(enc_vcpop(4, 1, true));
    guest.push(enc_addi(6, 0, 2));
    bne_fixups.push(guest.len());
    guest.push(0);

    guest.push(enc_vfirst(4, 1, true));
    guest.push(enc_addi(6, 0, 1));
    bne_fixups.push(guest.len());
    guest.push(0);

    // 2. vredsum.vs v4, v2, v5 (with v5[0] = 5) => 105, read back via vmv.x.s
    guest.push(enc_addi(3, 0, 5));
    guest.push(enc_vmv_s_x(5, 3));
    guest.push(enc_vredsum(4, 2, 5, true));
    guest.push(enc_vmv_x_s(4, 4));
    guest.push(enc_addi(6, 0, 105));
    bne_fixups.push(guest.len());
    guest.push(0);

    // 3. vcompress.vm v6, v2, v1 => [20, 40, ...], store to [x11+0x80]
    guest.push(enc_vcompress(6, 2, 1));
    guest.push(enc_addi(12, 11, 0x80));
    guest.push(enc_vse(6, 12, WIDTH_32, true));
    guest.push(enc_lw(4, 11, 0x80));
    guest.push(enc_addi(6, 0, 20));
    bne_fixups.push(guest.len());
    guest.push(0);
    guest.push(enc_lw(4, 11, 0x84));
    guest.push(enc_addi(6, 0, 40));
    bne_fixups.push(guest.len());
    guest.push(0);

    // 4. vslide1up.vx v7, v2, x3 (x3=5) => [5, 10, 20, 30], vmv1r.v v8, v7, check lane 0 & 3
    guest.push(enc_vslide1up_vx(7, 2, 3, true));
    guest.push(enc_vmvnr(1, 8, 7));
    guest.push(enc_addi(12, 11, 0xC0));
    guest.push(enc_vse(8, 12, WIDTH_32, true));
    guest.push(enc_lw(4, 11, 0xC0));
    guest.push(enc_addi(6, 0, 5));
    bne_fixups.push(guest.len());
    guest.push(0);
    guest.push(enc_lw(4, 11, 0xCC));
    guest.push(enc_addi(6, 0, 30));
    bne_fixups.push(guest.len());
    guest.push(0);

    // Pass: write 1 to .tohost @ x11 - 0x1000
    guest.push(enc_addi(14, 11, -2048));
    guest.push(enc_addi(14, 14, -2048));
    guest.push(enc_addi(15, 0, 1));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    // Fail: write 3 to .tohost
    let fail_idx = guest.len();
    guest.push(enc_addi(14, 11, -2048));
    guest.push(enc_addi(14, 14, -2048));
    guest.push(enc_addi(15, 0, 3));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));

    for idx in bne_fixups {
        let disp = ((fail_idx as i32) - (idx as i32)) * 4;
        guest[idx] = enc_bne(4, 6, disp);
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
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.extensions = vec![rvv_extension_128()];
    let res =
        load_and_run_image_with_config_and_rx(image, cfg, Some(500), None, None, false, None, None)
            .unwrap();
    assert!(!res.timed_out && res.error.is_none());
    assert_eq!(res.exit_code, 0, "public ELF RVV Slice B guest must pass");
}

#[test]
fn whole_reg_move_sew32_vstart_scales_by_sew_and_vmv_s_x_vstart_gt_0_skips_elem0() {
    // Prepare distinct source (v4) and destination (v8..v13) bytes.
    let src_bytes: [u8; 16] = [
        0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
        0xAF,
    ];
    let dst_bytes: [u8; 16] = [
        0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E,
        0x5F,
    ];

    // 1) VLEN=128, SEW=32 -> evl = 128/32 = 4.
    //    vmv1r.v v8, v4 with vstart = 1 must keep bytes 0..4 of v8 intact and copy bytes 4..16.
    // 2) vmv1r.v v9, v4 with vstart = 4 (>= evl) must keep all 16 bytes of v9 intact.
    // 3) vmv.s.x v10, x16 with vl = 4, vstart = 1 must leave elem 0 unchanged, clear vstart, dirty VS.
    // 4) vmv.s.x v11, x16 with vl = 4, vstart = 4 must leave elem 0 unchanged, clear vstart, dirty VS.
    // 5) vmv.s.x v12, x16 with vl = 4, vstart = 0 must write elem 0, clear vstart, dirty VS.
    // 6) vmv.s.x v13, x16 with vl = 0, vstart = 0 must leave elem 0 unchanged and NOT dirty VS.
    let prog = [
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // e32, m1, vl = 4
        enc_vle(4, 11, WIDTH_32, true),                     // v4 = src_bytes (16 bytes)
        enc_vle(8, 12, WIDTH_32, true),                     // v8 = dst_bytes (16 bytes)
        enc_vle(9, 12, WIDTH_32, true),                     // v9 = dst_bytes (16 bytes)
        enc_vle(10, 12, WIDTH_32, true),                    // v10 = dst_bytes (elem0 = 0x53525150)
        enc_vle(11, 12, WIDTH_32, true),                    // v11 = dst_bytes (elem0 = 0x53525150)
        enc_vle(12, 12, WIDTH_32, true),                    // v12 = dst_bytes (elem0 = 0x53525150)
        enc_vle(13, 12, WIDTH_32, true),                    // v13 = dst_bytes (elem0 = 0x53525150)
        // Case 1: vstart = 1, vmv1r.v v8, v4
        enc_vmvnr(1, 8, 4),
        enc_vse(8, 14, WIDTH_32, true),
        // Case 2: vstart = 4, vmv1r.v v9, v4
        enc_vmvnr(1, 9, 4),
        enc_vse(9, 15, WIDTH_32, true),
        // Case 3: vl = 4, vstart = 1, vmv.s.x v10, x16
        enc_vmv_s_x(10, 16),
        enc_vse(10, 18, WIDTH_32, true),
        // Case 4: vl = 4, vstart = 4, vmv.s.x v11, x16
        enc_vmv_s_x(11, 16),
        enc_vse(11, 20, WIDTH_32, true),
        // Case 5: vl = 4, vstart = 0, vmv.s.x v12, x16
        enc_vmv_s_x(12, 16),
        enc_vse(12, 22, WIDTH_32, true),
        // Case 6: vl = 0, vstart = 0, vmv.s.x v13, x16 (vsetivli x0, 0, e32, m1 sets vl = 0)
        (0b11 << 30) | ((vtype_bits(false, false, 2, 0) & 0x3FF) << 20) | (0b111 << 12) | 0x57,
        enc_vmv_s_x(13, 16),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // restore vl = 4 to store v13
        enc_vse(13, 24, WIDTH_32, true),
    ];
    let (mut core, ram) = setup_core(
        &prog,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x10000,
    );
    {
        let mut m = ram.lock().unwrap();
        for i in 0..16 {
            m.write_byte(0x2000 + i as u64, src_bytes[i]).unwrap();
            m.write_byte(0x2020 + i as u64, dst_bytes[i]).unwrap();
        }
    }
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x2000;
    core.state_mut().regs[12] = RAM_BASE + 0x2020;
    core.state_mut().regs[14] = RAM_BASE + 0x2040;
    core.state_mut().regs[15] = RAM_BASE + 0x2060;
    core.state_mut().regs[16] = 0x1234_5678;
    core.state_mut().regs[18] = RAM_BASE + 0x2080;
    core.state_mut().regs[20] = RAM_BASE + 0x20A0;
    core.state_mut().regs[22] = RAM_BASE + 0x20C0;
    core.state_mut().regs[24] = RAM_BASE + 0x20E0;

    // Retire setup loads (8 instructions)
    step_n(&mut core, 8);

    // Case 1: vstart = 1, vmv1r.v v8, v4 + vse
    write_vstart(&mut core, 1);
    step_n(&mut core, 1);
    assert_eq!(read_vstart(&core), 0, "vmv1r.v vstart=1 must clear vstart");
    step_n(&mut core, 1);

    // Case 2: vstart = 4, vmv1r.v v9, v4 + vse
    write_vstart(&mut core, 4);
    step_n(&mut core, 1);
    assert_eq!(read_vstart(&core), 0, "vmv1r.v vstart=4 must clear vstart");
    step_n(&mut core, 1);

    // Case 3: vl = 4, vstart = 1, vmv.s.x v10, x16 + vse
    write_vstart(&mut core, 1);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    step_n(&mut core, 1);
    assert_eq!(read_vstart(&core), 0, "vmv.s.x vstart=1 must clear vstart");
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY,
        "vmv.s.x vstart=1 must dirty mstatus.VS when clearing vstart"
    );
    step_n(&mut core, 1);

    // Case 4: vl = 4, vstart = 4, vmv.s.x v11, x16 + vse
    write_vstart(&mut core, 4);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    step_n(&mut core, 1);
    assert_eq!(read_vstart(&core), 0, "vmv.s.x vstart=4 must clear vstart");
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY,
        "vmv.s.x vstart=4 must dirty mstatus.VS when clearing vstart"
    );
    step_n(&mut core, 1);

    // Case 5: vl = 4, vstart = 0, vmv.s.x v12, x16 + vse
    write_vstart(&mut core, 0);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    step_n(&mut core, 1);
    assert_eq!(read_vstart(&core), 0);
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY,
        "vmv.s.x vstart=0, vl=4 must dirty mstatus.VS"
    );
    step_n(&mut core, 1);

    // Case 6: vl = 0, vstart = 0, vmv.s.x v13, x16 + restore vl + vse
    step_n(&mut core, 1); // vsetvli vl = 0
    write_vstart(&mut core, 0);
    set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
    step_n(&mut core, 1); // vmv.s.x v13, x16
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_CLEAN,
        "vmv.s.x vstart=0, vl=0 must NOT dirty mstatus.VS"
    );
    step_n(&mut core, 2); // restore vl + vse

    let m = ram.lock().unwrap();
    // Check Case 1: bytes 0..4 preserved from dst_bytes, bytes 4..16 copied from src_bytes.
    for i in 0..16 {
        let got = m.read_byte(0x2040 + i as u64).unwrap();
        let exp = if i < 4 { dst_bytes[i] } else { src_bytes[i] };
        assert_eq!(got, exp, "vmv1r.v SEW=32 vstart=1 byte {i}");
    }
    // Check Case 2: vstart == evl (4) leaves all 16 bytes of v9 intact.
    for (i, &exp) in dst_bytes.iter().enumerate() {
        let got = m.read_byte(0x2060 + i as u64).unwrap();
        assert_eq!(got, exp, "vmv1r.v SEW=32 vstart=4 byte {i}");
    }
    // Check Case 3: vmv.s.x with 0 < vstart < vl leaves element 0 unchanged (RVV 1.0 §16.1).
    assert_eq!(
        m.read_word(0x2080).unwrap(),
        0x5352_5150,
        "vmv.s.x vstart=1 < vl=4 must NOT update element 0"
    );
    // Check Case 4: vmv.s.x with vstart == vl leaves element 0 at sentinel.
    assert_eq!(
        m.read_word(0x20A0).unwrap(),
        0x5352_5150,
        "vmv.s.x vstart=4 == vl must leave element 0 unchanged"
    );
    // Check Case 5: vmv.s.x with vstart == 0, vl == 4 writes element 0.
    assert_eq!(
        m.read_word(0x20C0).unwrap(),
        0x1234_5678,
        "vmv.s.x vstart=0, vl=4 must update element 0"
    );
    // Check Case 6: vmv.s.x with vstart == 0, vl == 0 leaves element 0 at sentinel.
    assert_eq!(
        m.read_word(0x20E0).unwrap(),
        0x5352_5150,
        "vmv.s.x vstart=0, vl=0 must leave element 0 unchanged"
    );
}

#[test]
fn mask_perm_multi_eew_source_overlaps_and_same_eew_controls() {
    let (mut core, ram) = setup_core(
        &[],
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x8000,
    );
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[5] = 1;

    let set_vtype_vl =
        |core: &mut RiscvCore, ram: &Arc<Mutex<SimpleMemory>>, vtype: u32, vl_req: u64| {
            core.state_mut().regs[10] = vl_req;
            core.state_mut().pc = RAM_BASE + 0x100;
            ram.lock()
                .unwrap()
                .write_word(0x100, enc_vsetvli(0, 10, vtype))
                .unwrap();
            let res = core.step_transition(false);
            assert!(matches!(res.outcome, StepOutcome::InstructionRetired(_)));
        };

    let mut probe =
        |vtype: u32, vl_req: u64, vstart: u64, insn: u32, illegal: bool, label: &str| {
            set_vtype_vl(&mut core, &ram, vtype, vl_req);
            write_vstart(&mut core, vstart);
            core.state_mut().pc = RAM_BASE + 0x104;
            ram.lock().unwrap().write_word(0x104, insn).unwrap();
            let res = core.step_transition(false);
            if illegal {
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
                assert_eq!(read_vstart(&core), vstart, "{label} must preserve vstart");
            } else {
                assert!(
                    matches!(res.outcome, StepOutcome::InstructionRetired(_)),
                    "{label} ({insn:#010x}) must retire, got {:?}",
                    res.outcome
                );
            }
        };

    let vt_e8_m1 = vtype_bits(false, false, 0, 0);
    let vt_e16_m1 = vtype_bits(false, false, 1, 0);
    let vt_e16_m2 = vtype_bits(false, false, 1, 1);
    let vt_e32_m2 = vtype_bits(false, false, 2, 1);

    for (vt, vl_req, vstart, insn, label) in [
        // Widening reductions: vs1 (2*SEW) overlaps vs2 (SEW), or v0 mask (1) overlaps vs2/vs1
        (
            vt_e16_m1,
            4,
            0,
            enc_vwredsum(8, 4, 4, true),
            "vwredsum.vs vs1==vs2",
        ),
        (
            vt_e16_m2,
            4,
            0,
            enc_vwredsumu(8, 4, 5, true),
            "vwredsumu.vs vs1 overlaps vs2",
        ),
        (
            vt_e16_m1,
            4,
            0,
            enc_vwredsum(8, 0, 4, false),
            "vwredsum.vs masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            0,
            enc_vwredsum(8, 4, 0, false),
            "vwredsum.vs masked vs1==v0",
        ),
        // Single reductions: v0 mask (1) overlaps vs2/vs1 (even when vl == 0)
        (
            vt_e16_m1,
            4,
            0,
            enc_vredsum(8, 0, 4, false),
            "vredsum.vs masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            0,
            enc_vredsum(8, 4, 0, false),
            "vredsum.vs masked vs1==v0",
        ),
        (
            vt_e16_m1,
            0,
            0,
            enc_vredsum(8, 0, 4, false),
            "vredsum.vs masked vs2==v0 vl=0",
        ),
        // Slides: v0 mask (1) overlaps vs2 (SEW) (including when vstart >= vl)
        (
            vt_e16_m1,
            4,
            4,
            enc_vslideup_vi(8, 0, 1, false),
            "vslideup.vi masked vs2==v0 vstart==vl",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vslidedown_vi(8, 0, 1, false),
            "vslidedown.vi masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vslide1up_vx(8, 0, 5, false),
            "vslide1up.vx masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vslide1down_vx(8, 0, 5, false),
            "vslide1down.vx masked vs2==v0",
        ),
        // Gathers: v0 mask (1) overlaps vs2/vs1 (SEW)
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgather_vv(8, 0, 4, false),
            "vrgather.vv masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgather_vv(8, 4, 0, false),
            "vrgather.vv masked vs1==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgather_vx(8, 0, 5, false),
            "vrgather.vx masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgather_vi(8, 0, 1, false),
            "vrgather.vi masked vs2==v0",
        ),
        // vrgatherei16.vv: SEW != 16 with vs2 overlapping vs1, or masked v0 overlap
        (
            vt_e32_m2,
            4,
            2,
            enc_vrgatherei16_vv(8, 4, 4, true),
            "vrgatherei16 SEW=32 vs2 overlaps vs1",
        ),
        (
            vt_e8_m1,
            4,
            2,
            enc_vrgatherei16_vv(8, 4, 4, true),
            "vrgatherei16 SEW=8 vs2 overlaps vs1",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgatherei16_vv(8, 0, 4, false),
            "vrgatherei16 masked vs2==v0",
        ),
        (
            vt_e16_m1,
            4,
            2,
            enc_vrgatherei16_vv(8, 4, 0, false),
            "vrgatherei16 masked vs1==v0",
        ),
        // vcompress.vm: vs2 (SEW) overlaps vs1 (EEW=1)
        (
            vt_e16_m1,
            4,
            0,
            enc_vcompress(8, 4, 4),
            "vcompress.vm vs2==vs1",
        ),
        (
            vt_e16_m2,
            4,
            0,
            enc_vcompress(8, 4, 5),
            "vcompress.vm vs2 overlaps vs1",
        ),
    ] {
        probe(vt, vl_req, vstart, insn, true, label);
    }

    // Same-EEW positive controls that must remain legal
    for (vt, insn, label) in [
        (vt_e16_m1, enc_vcpop(5, 0, false), "vcpop.m x5, v0, v0.t"),
        (vt_e16_m1, enc_vfirst(5, 0, false), "vfirst.m x5, v0, v0.t"),
        (vt_e16_m1, enc_vmsbf(4, 0, false), "vmsbf.m v4, v0, v0.t"),
        (vt_e16_m1, enc_viota(4, 0, false), "viota.m v4, v0, v0.t"),
        (
            vt_e16_m1,
            enc_vrgatherei16_vv(8, 4, 4, true),
            "vrgatherei16 SEW=16 vs2==vs1",
        ),
        (
            vt_e16_m1,
            enc_vredsum(0, 2, 4, false),
            "vredsum.vs v0, v2, v4, v0.t",
        ),
        (
            vt_e16_m1,
            enc_vredsum(8, 4, 4, true),
            "vredsum.vs v8, v4, v4",
        ),
    ] {
        probe(vt, 4, 0, insn, false, label);
    }
}

#[test]
fn public_elf_rva23u64_vmv_s_x_vstart_and_mask_perm_overlaps() {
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

    let trap_off = 0x300u32;
    guest.push(enc_auipc(11, 0)); // x11 = BASE
    guest.push(enc_addi(1, 11, trap_off as i32));
    guest.push(enc_csrrw(0, machine::MTVEC, 1));
    guest.push(enc_addi(1, 0, 0x200)); // mstatus.VS = Initial
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_addi(20, 0, 0));
    guest.push(enc_addi(25, 0, 0));
    guest.push(enc_addi(10, 0, 4));
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0))); // SEW=32, LMUL=1, vl=4

    // Seed v6[0] = 0x55
    guest.push(enc_addi(3, 0, 0x55));
    guest.push(enc_vmv_s_x(6, 3));
    // 1) Write vstart = 1, 2) set mstatus.VS = Clean (0x400), 3) run vmv.s.x v6, 0x77,
    // 4) immediately read vstart (== 0) and mstatus.VS (== Dirty), 5) only then read v6[0] (== 0x55).
    guest.push(enc_addi(1, 0, 1));
    guest.push(enc_csrrw(0, CSR_VSTART, 1));
    guest.push(enc_addi(1, 0, 0x600));
    guest.push(enc_csrrc(0, machine::MSTATUS, 1));
    guest.push(enc_addi(1, 0, 0x400));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_addi(3, 0, 0x77));
    guest.push(enc_vmv_s_x(6, 3));
    guest.push(enc_csrrs(4, CSR_VSTART, 0));
    guest.push(enc_addi(5, 0, 0));
    fail_branches.push((guest.len(), 4, 5));
    guest.push(0);
    guest.push(enc_csrrs(4, machine::MSTATUS, 0));
    guest.push(enc_srli(4, 4, 9));
    guest.push(enc_andi(4, 4, 3));
    guest.push(enc_addi(5, 0, 3));
    fail_branches.push((guest.len(), 4, 5));
    guest.push(0);
    guest.push(enc_vmv_x_s(4, 6));
    guest.push(enc_addi(5, 0, 0x55));
    fail_branches.push((guest.len(), 4, 5));
    guest.push(0);

    // vstart = 0, vl = 0 must leave VS Clean (2) and v6[0] == 0x55 (vsetivli x0, 0, e32, m1)
    guest.push(
        (0b11 << 30) | ((vtype_bits(false, false, 2, 0) & 0x3FF) << 20) | (0b111 << 12) | 0x57,
    );
    guest.push(enc_addi(1, 0, 0x600));
    guest.push(enc_csrrc(0, machine::MSTATUS, 1));
    guest.push(enc_addi(1, 0, 0x400));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    guest.push(enc_vmv_s_x(6, 3));
    guest.push(enc_csrrs(4, machine::MSTATUS, 0));
    guest.push(enc_srli(4, 4, 9));
    guest.push(enc_andi(4, 4, 3));
    guest.push(enc_addi(5, 0, 2));
    fail_branches.push((guest.len(), 4, 5));
    guest.push(0);
    guest.push(enc_vmv_x_s(4, 6));
    guest.push(enc_addi(5, 0, 0x55));
    fail_branches.push((guest.len(), 4, 5));
    guest.push(0);

    let mut emit_expect_trap = |guest: &mut Vec<u32>, insn: u32| {
        guest.push(enc_auipc(25, 0)); // x25 = PC of this auipc
        guest.push(enc_addi(25, 25, 8)); // x25 = exact PC of faulting insn
        guest.push(insn);
        fail_branches.push((guest.len(), 25, 0)); // missed trap leaves x25 != 0
        guest.push(0);
    };

    // Positive + negative overlap checks at SEW=32, LMUL=2 then SEW=16, LMUL=1
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)));
    emit_expect_trap(&mut guest, enc_vrgatherei16_vv(8, 4, 4, true)); // trap #1
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 1, 0)));
    emit_expect_trap(&mut guest, enc_vwredsum(8, 4, 4, true)); // trap #2
    emit_expect_trap(&mut guest, enc_vcompress(8, 4, 4)); // trap #3
    emit_expect_trap(&mut guest, enc_vslideup_vi(8, 0, 1, false)); // trap #4
    emit_expect_trap(&mut guest, enc_vredsum(8, 0, 4, false)); // trap #5
    guest.push(enc_vcpop(4, 0, false)); // legal!
    guest.push(enc_vrgatherei16_vv(8, 4, 4, true)); // legal at SEW=16!

    guest.push(enc_addi(21, 0, 5));
    fail_branches.push((guest.len(), 20, 21));
    guest.push(0);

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
        "public ELF RVA23U64 vmv.s.x/mask_perm overlap guest must pass"
    );

    let target_dir = std::path::Path::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .parent()
        .expect("ruscv-sim binary parent dir");
    let tmp = tempfile::tempdir_in(target_dir).unwrap();
    let elf_path = tmp.path().join("vmv_s_x_mask_perm.elf");
    std::fs::write(&elf_path, &elf_bytes).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .arg("run")
        .arg(&elf_path)
        .args(["--isa", "rva23u64"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "CLI `--isa rva23u64` vmv.s.x/mask_perm guest failed: {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mask_perm_descriptor_claims_exclude_reserved_fixed_bits() {
    let ext = rvv_extension_128();
    let claims = &ext.descriptor().encodings;
    let is_claimed = |word: u32| claims.iter().any(|c| c.matches(word));

    // Mask-register logical (funct6 = 0x18..=0x1F, OPMVV): vm = 1 only.
    for funct6 in 0x18u32..=0x1F {
        assert!(is_claimed(enc_opv(funct6, true, 2, 1, FUNCT3_OPMVV, 3)));
        assert!(
            !is_claimed(enc_opv(funct6, false, 2, 1, FUNCT3_OPMVV, 3)),
            "mask-logical funct6={funct6:#x} with vm=0 must NOT be claimed"
        );
    }

    // vid.v (funct6 = 0x14, OPMVV, vs1 = 0x11): vs2 = 0 only (both vm=0 and vm=1 legal).
    assert!(is_claimed(enc_opv(0x14, true, 0, 0x11, FUNCT3_OPMVV, 3)));
    assert!(is_claimed(enc_opv(0x14, false, 0, 0x11, FUNCT3_OPMVV, 3)));
    assert!(!is_claimed(enc_opv(0x14, true, 1, 0x11, FUNCT3_OPMVV, 3)));

    // vcompress.vm (funct6 = 0x17, OPMVV): vm = 1 only.
    assert!(is_claimed(enc_opv(0x17, true, 2, 1, FUNCT3_OPMVV, 3)));
    assert!(!is_claimed(enc_opv(0x17, false, 2, 1, FUNCT3_OPMVV, 3)));

    // vmv{1,2,4,8}r.v (funct6 = 0x27, OPIVI): vm = 1 only.
    assert!(is_claimed(enc_opv(0x27, true, 2, 0, FUNCT3_OPIVI, 3)));
    assert!(!is_claimed(enc_opv(0x27, false, 2, 0, FUNCT3_OPIVI, 3)));

    // vmv.x.s (funct6 = 0x10, OPMVV, vs1 = 0) and vmv.s.x (funct6 = 0x10, OPMVX, vs2 = 0): vm = 1 only.
    assert!(is_claimed(enc_opv(0x10, true, 2, 0, FUNCT3_OPMVV, 3)));
    assert!(!is_claimed(enc_opv(0x10, false, 2, 0, FUNCT3_OPMVV, 3)));
    assert!(is_claimed(enc_opv(0x10, true, 0, 2, FUNCT3_OPMVX, 3)));
    assert!(!is_claimed(enc_opv(0x10, false, 0, 2, FUNCT3_OPMVX, 3)));
}
