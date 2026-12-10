//! White-box differential & bail-out regression tests for F2 (`ExtCall` in `run_fast_batch`).

use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::core::trap::ExceptionCause;
use crate::core::{PrivilegeMode, StepOutcome};
use crate::csr::{machine, mstatus, supervisor};
use crate::elf::LoadImage;
use crate::ext::rvv::{rvv_extension_128, RvvState, VTYPE_VILL};
use crate::ext::{
    CacheBlockOp, ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionDescriptor,
    ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction,
    ExtensionState, ExtensionStoreChunk, IsaExtension, TransactionBudget,
};
use crate::machine::{IsaProfile, MachineConfig, OwnedMachine, PlatformKind};
use crate::physical::{PhysicalRequest, PhysicalWidth};

const BASE: u64 = 0x8000_0000;
const TOHOST: u64 = 0x8000_F000;

const FUNCT3_OPIVV: u32 = 0b000;
const FUNCT3_OPFVV: u32 = 0b001;
const FUNCT3_OPMVV: u32 = 0b010;
const FUNCT3_OPIVI: u32 = 0b011;
const FUNCT3_OPIVX: u32 = 0b100;
const FUNCT3_OPFVF: u32 = 0b101;
const FUNCT3_OPMVX: u32 = 0b110;

const fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

const fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

const fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = imm as u32;
    (((u >> 5) & 0x7F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((u & 0x1F) << 7)
        | opcode
}

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_vsetivli(rd: u32, uimm: u32, vtypei: u32) -> u32 {
    (0b11 << 30)
        | ((vtypei & 0x3FF) << 20)
        | ((uimm & 0x1F) << 15)
        | (0b111 << 12)
        | (rd << 7)
        | 0x57
}

const fn enc_vsetvl(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b1000000 << 25) | (rs2 << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_opv(funct6: u32, vm: bool, vs2: u32, vs1_or_rs1: u32, funct3: u32, vd: u32) -> u32 {
    ((funct6 & 0x3F) << 26)
        | ((vm as u32) << 25)
        | ((vs2 & 0x1F) << 20)
        | ((vs1_or_rs1 & 0x1F) << 15)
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

fn push_insns_mixed(bytes: &mut [u8], insns: &[(u32, u8)]) -> u64 {
    let mut off = 0usize;
    for &(raw, len) in insns {
        match len {
            2 => {
                bytes[off..off + 2].copy_from_slice(&(raw as u16).to_le_bytes());
                off += 2;
            }
            4 => {
                bytes[off..off + 4].copy_from_slice(&raw.to_le_bytes());
                off += 4;
            }
            _ => unreachable!("instruction length must be 2 or 4"),
        }
    }
    BASE + off as u64
}

fn build_machine(
    isa: IsaProfile,
    bytes: &[u8],
    extensions: Vec<Arc<dyn IsaExtension>>,
) -> OwnedMachine {
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = isa;
    cfg.ram_size_override = Some(bytes.len());
    cfg.tohost_override = Some(TOHOST);
    cfg.extensions = extensions;
    OwnedMachine::new(cfg, image).unwrap()
}

fn rvv_state(m: &OwnedMachine) -> &RvvState {
    m.state()
        .csr
        .ext_states()
        .iter()
        .find_map(|st| st.as_any().downcast_ref::<RvvState>())
        .expect("RvvState")
}

fn assert_full_architectural_parity(fast: &OwnedMachine, step: &OwnedMachine) {
    assert_eq!(fast.state().pc, step.state().pc, "pc mismatch");
    assert_eq!(fast.state().regs, step.state().regs, "gpr mismatch");
    assert_eq!(fast.state().regs[0], 0, "x0 must remain zero");
    assert_eq!(
        fast.state().fcsr.read(),
        step.state().fcsr.read(),
        "fcsr mismatch"
    );
    for idx in 0..32 {
        assert_eq!(
            fast.state().fpr.read(idx).bits(),
            step.state().fpr.read(idx).bits(),
            "fpr f{idx} mismatch"
        );
    }
    assert_eq!(
        fast.state().csr.mstatus(),
        step.state().csr.mstatus(),
        "mstatus mismatch"
    );
    for csr in [machine::MCYCLE, machine::MINSTRET] {
        assert_eq!(
            fast.state().csr.read_as_machine(csr).unwrap(),
            step.state().csr.read_as_machine(csr).unwrap(),
            "csr {csr:#x} mismatch"
        );
    }

    let rvv_fast = rvv_state(fast);
    let rvv_step = rvv_state(step);
    assert_eq!(rvv_fast.vl(), rvv_step.vl(), "vl mismatch");
    assert_eq!(rvv_fast.vtype(), rvv_step.vtype(), "vtype mismatch");
    assert_eq!(rvv_fast.vstart(), rvv_step.vstart(), "vstart mismatch");
    assert_eq!(rvv_fast.vxsat(), rvv_step.vxsat(), "vxsat mismatch");
    assert_eq!(rvv_fast.vxrm(), rvv_step.vxrm(), "vxrm mismatch");
    assert_eq!(rvv_fast.vlenb(), rvv_step.vlenb(), "vlenb mismatch");
    for vreg in 0u8..32 {
        assert_eq!(
            rvv_fast.vreg(vreg),
            rvv_step.vreg(vreg),
            "vreg v{vreg} mismatch"
        );
    }

    let ram_fast = fast.memory().lock().unwrap();
    let ram_step = step.memory().lock().unwrap();
    for off in (0..0x4000u64).step_by(8) {
        assert_eq!(
            ram_fast.read_dword(off).unwrap(),
            ram_step.read_dword(off).unwrap(),
            "RAM mismatch at offset {off:#x}"
        );
    }
}

/// Runs `m` to `end_pc` using `run_fast_batch` with single-step fallback ONLY when
/// `executed == 0`, returning `(total_retired, batch_retired, single_steps, batches_with_progress)`.
fn run_mixed_fast_to_end(m: &mut OwnedMachine, end_pc: u64) -> (u64, u64, u64, u64) {
    let mut total = 0u64;
    let mut batch_retired = 0u64;
    let mut single_steps = 0u64;
    let mut batches_with_progress = 0u64;
    while m.state().pc != end_pc {
        assert!(total < 5000, "runaway loop at pc={:#x}", m.state().pc);
        let b = m.run_fast_batch(256, TOHOST).unwrap();
        let ex = b.outcome.executed;
        drop(b);
        if ex > 0 {
            total += ex;
            batch_retired += ex;
            batches_with_progress += 1;
        } else {
            let t = m.step(false).unwrap();
            match t.hart().outcome {
                StepOutcome::InstructionRetired(_) => {
                    total += 1;
                    single_steps += 1;
                }
                StepOutcome::InstructionInProgress(_) => {
                    single_steps += 1;
                }
                ref other => panic!("unexpected outcome at pc={:#x}: {other:?}", m.state().pc),
            }
        }
    }
    (total, batch_retired, single_steps, batches_with_progress)
}

#[test]
fn ext_call_exhaustive_ab_differential_parity_and_in_batch_execution() {
    // Prepare a program exercising ALL ratified register extension categories in contiguous
    // sequences alongside scalar RV64I/M/F/D/C and explicit extension memory ops (which must
    // bail cleanly to single-step and resume fast batching):
    //   - RVV vsetivli / vsetvli / vsetvl (including vill = 1 and restoration)
    //   - RVV int ALU: vadd.vv, vadd.vx, vadd.vi, vsub.vv, vmul.vv, vsadd.vv (vxsat),
    //     vwadd.vv (widening), vnsrl.wi (narrowing), vmseq.vv, vadd.vv masked (v0.t)
    //   - RVV mask/red/perm: vmand.mm, vcpop.m, vfirst.m, vmsbf.m, vid.v, vmv.s.x, vmv.x.s,
    //     vslideup.vi, vslidedown.vi, vrgather.vv, vcompress.vm, vredsum.vs, vredmax.vs
    //   - RVV FP: vfadd.vv, vfadd.vf, vfmul.vv, vfmacc.vv, vfredusum.vs, vfcvt.f.x.v,
    //     vfcvt.x.f.v, vfmv.s.f, vfmv.f.s, vmflt.vv
    //   - Zfa: fli.s, fli.d, fminm.s, fmaxm.d, fround.s, froundnx.d, fcvtmod.w.d, fleq.s, fltq.d
    //   - Zfhmin register ops: fmv.h.x, fmv.x.h, fcvt.s.h, fcvt.d.h, fcvt.h.s, fcvt.h.d
    //   - Zfhmin / Zcb memory ops (flh, fsh, c.lbu, c.sb) + RVV memory ops (vle32.v, vse32.v)
    //   - Zicond, Zba, Zbb, Zbs, Zcb ALU, Zimop, Zcmop, Zawrs
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let vtype_e32_m2 = vtype_bits(false, true, 0b010, 0b001);
    let vtype_e64_m2 = vtype_bits(false, true, 0b011, 0b001);
    let vtype_e16_m1 = vtype_bits(false, true, 0b001, 0b000);

    let mut insns: Vec<(u32, u8)> = Vec::new();
    macro_rules! push32 {
        ($w:expr) => {
            insns.push(($w, 4))
        };
    }

    // Setup scalars and data pointers (leading NOP clears `edited` after `state_mut`)
    push32!(enc_i(0, 0, 0, 0, 0x13)); // 0: NOP
    push32!(enc_i(4, 0, 0, 1, 0x13)); // x1 = 4 (vl target)
    push32!(enc_i(0x200, 0, 0, 2, 0x13)); // x2 = 0x200
    push32!(enc_i(7, 0, 0, 3, 0x13)); // x3 = 7
    push32!(enc_r(0x00, 3, 2, 0, 4, 0x33)); // x4 = 0x207
    push32!(enc_i(1, 0, 0, 10, 0x13)); // x10 = 1
    push32!(enc_i(31, 10, 0b001, 10, 0x13)); // x10 = 0x8000_0000 (BASE)
    push32!(enc_i(0x700, 10, 0, 11, 0x13));
    push32!(enc_i(0x700, 11, 0, 11, 0x13));
    push32!(enc_i(0x200, 11, 0, 11, 0x13)); // x11 = BASE + 0x1000 (data buffer)
    push32!(enc_i(0x100, 11, 0, 12, 0x13)); // x12 = BASE + 0x1100 (output buffer)

    // --- 1. Pure contiguous RVV config + integer ALU + mask/perm/red block (MUST run in ONE batch!) ---
    let pure_rvv_start = insns.len();
    push32!(enc_vsetivli(5, 4, vtype_e32_m1)); // vsetivli x5, 4, e32, m1
    push32!(enc_vsetvli(6, 1, vtype_e32_m1)); // vsetvli x6, x1, e32, m1
    push32!(enc_i(vtype_e32_m1 as i32, 0, 0, 7, 0x13)); // x7 = vtype_e32_m1
    push32!(enc_vsetvl(8, 1, 7)); // vsetvl x8, x1, x7
                                  // vid.v v1 (funct6=0x14, vm=1, vs2=0, vs1=17, funct3=OPMVV)
    push32!(enc_opv(0x14, true, 0, 17, FUNCT3_OPMVV, 1));
    // vadd.vi v2, v1, 5
    push32!(enc_opv(0x00, true, 1, 5, FUNCT3_OPIVI, 2));
    // vadd.vx v3, v2, x3
    push32!(enc_opv(0x00, true, 2, 3, FUNCT3_OPIVX, 3));
    // vadd.vv v4, v2, v3
    push32!(enc_opv(0x00, true, 2, 3, FUNCT3_OPIVV, 4));
    // vsub.vv v5, v4, v1
    push32!(enc_opv(0x02, true, 4, 1, FUNCT3_OPIVV, 5));
    // vmul.vv v6, v2, v3 (OPMVV funct6=0x25)
    push32!(enc_opv(0x25, true, 2, 3, FUNCT3_OPMVV, 6));
    // vsadd.vv v7, v6, v5 (funct6=0x21, OPIVV) -> tests signed saturation & vxsat
    push32!(enc_opv(0x21, true, 6, 5, FUNCT3_OPIVV, 7));
    // vmseq.vv v0, v1, v1 (mask all 1s -> v0; funct6=0x18, OPIVV)
    push32!(enc_opv(0x18, true, 1, 1, FUNCT3_OPIVV, 0));
    // vadd.vv v8, v2, v3, v0.t (masked!)
    push32!(enc_opv(0x00, false, 2, 3, FUNCT3_OPIVV, 8));
    // vmand.mm v9, v0, v0 (funct6=0x19, vm=1, OPMVV)
    push32!(enc_opv(0x19, true, 0, 0, FUNCT3_OPMVV, 9));
    // vcpop.m x13, v9 (funct6=0x10, vm=1, vs1=16, OPMVV)
    push32!(enc_opv(0x10, true, 9, 16, FUNCT3_OPMVV, 13));
    // vfirst.m x14, v9 (funct6=0x10, vm=1, vs1=17, OPMVV)
    push32!(enc_opv(0x10, true, 9, 17, FUNCT3_OPMVV, 14));
    // vmsbf.m v10, v9 (funct6=0x14, vm=1, vs1=1, OPMVV)
    push32!(enc_opv(0x14, true, 9, 1, FUNCT3_OPMVV, 10));
    // vmv.s.x v11, x3 (funct6=0x10, vm=1, vs2=0, OPMVX)
    push32!(enc_opv(0x10, true, 0, 3, FUNCT3_OPMVX, 11));
    // vmv.x.s x15, v11 (funct6=0x10, vm=1, vs1=0, OPMVV)
    push32!(enc_opv(0x10, true, 11, 0, FUNCT3_OPMVV, 15));
    // vslideup.vi v12, v4, 1 (funct6=0x0E, OPIVI)
    push32!(enc_opv(0x0E, true, 4, 1, FUNCT3_OPIVI, 12));
    // vslidedown.vi v13, v4, 1 (funct6=0x0F, OPIVI)
    push32!(enc_opv(0x0F, true, 4, 1, FUNCT3_OPIVI, 13));
    // vrgather.vv v14, v4, v1 (funct6=0x0C, OPIVV)
    push32!(enc_opv(0x0C, true, 4, 1, FUNCT3_OPIVV, 14));
    // vcompress.vm v15, v4, v0 (funct6=0x17, vm=1, OPMVV)
    push32!(enc_opv(0x17, true, 4, 0, FUNCT3_OPMVV, 15));
    // vredsum.vs v16, v4, v11 (funct6=0x00, OPMVV)
    push32!(enc_opv(0x00, true, 4, 11, FUNCT3_OPMVV, 16));
    // vredmax.vs v17, v4, v11 (funct6=0x07, OPMVV)
    push32!(enc_opv(0x07, true, 4, 11, FUNCT3_OPMVV, 17));
    // Widening + narrowing: vwadd.vv v18, v2, v3 (funct6=0x31, OPMVV)
    push32!(enc_opv(0x31, true, 2, 3, FUNCT3_OPMVV, 18));
    push32!(enc_vsetivli(0, 4, vtype_e32_m1));
    // vnsrl.wi v20, v18, 1 (funct6=0x2C, OPIVI)
    push32!(enc_opv(0x2C, true, 18, 1, FUNCT3_OPIVI, 20));
    let pure_rvv_end = insns.len();

    // --- 2. RVV FP + Zfa + Zfhmin register ops + scalar F/D ops ---
    // Zfa FLI.S f1, rs1=16 (1.0f), FLI.D f2, rs1=17 (1.25)
    push32!(enc_r(0x78, 1, 16, 0b000, 1, 0x53)); // fli.s f1, 16
    push32!(enc_r(0x79, 1, 17, 0b000, 2, 0x53)); // fli.d f2, 17
                                                 // Base F/D scalar: fadd.d f3, f2, f2
    push32!(enc_r(0x01, 2, 2, 0b000, 3, 0x53));
    // Zfa: fminm.s f4, f1, f1; fmaxm.d f5, f2, f3; fround.s f6, f1; froundnx.d f7, f2;
    //      fcvtmod.w.d x16, f3; fleq.s x17, f1, f1; fltq.d x18, f2, f3
    push32!(enc_r(0x14, 1, 1, 0b010, 4, 0x53)); // fminm.s
    push32!(enc_r(0x15, 3, 2, 0b011, 5, 0x53)); // fmaxm.d
    push32!(enc_r(0x20, 4, 1, 0b000, 6, 0x53)); // fround.s (rm=0 RNE)
    push32!(enc_r(0x21, 5, 2, 0b000, 7, 0x53)); // froundnx.d (rm=0 RNE)
    push32!(enc_r(0x61, 8, 3, 0b001, 16, 0x53)); // fcvtmod.w.d x16, f3 (rm=1 RTZ)
    push32!(enc_r(0x50, 1, 1, 0b100, 17, 0x53)); // fleq.s x17, f1, f1
    push32!(enc_r(0x51, 3, 2, 0b101, 18, 0x53)); // fltq.d x18, f2, f3
                                                 // Zfhmin register ops: fmv.h.x f8, x3; fmv.x.h x19, f8; fcvt.s.h f9, f8; fcvt.d.h f10, f8;
                                                 //                      fcvt.h.s f11, f1; fcvt.h.d f12, f2
    push32!(enc_r(0x7A, 0, 3, 0b000, 8, 0x53)); // fmv.h.x f8, x3
    push32!(enc_r(0x72, 0, 8, 0b000, 19, 0x53)); // fmv.x.h x19, f8
    push32!(enc_r(0x20, 2, 8, 0b000, 9, 0x53)); // fcvt.s.h f9, f8
    push32!(enc_r(0x21, 2, 8, 0b000, 10, 0x53)); // fcvt.d.h f10, f8
    push32!(enc_r(0x22, 0, 1, 0b000, 11, 0x53)); // fcvt.h.s f11, f1
    push32!(enc_r(0x22, 1, 2, 0b000, 12, 0x53)); // fcvt.h.d f12, f2
                                                 // RVV FP (SEW=32, LMUL=1)
    push32!(enc_vsetivli(0, 4, vtype_e32_m1));
    // vfcvt.f.x.v v21, v2 (funct6=0x12, vm=1, vs1=3, OPFVV)
    push32!(enc_opv(0x12, true, 2, 3, FUNCT3_OPFVV, 21));
    // vfadd.vv v22, v21, v21
    push32!(enc_opv(0x00, true, 21, 21, FUNCT3_OPFVV, 22));
    // vfadd.vf v23, v21, f1
    push32!(enc_opv(0x00, true, 21, 1, FUNCT3_OPFVF, 23));
    // vfmul.vv v24, v22, v23
    push32!(enc_opv(0x24, true, 22, 23, FUNCT3_OPFVV, 24));
    // vfmacc.vv v24, v21, v22
    push32!(enc_opv(0x2C, true, 22, 21, FUNCT3_OPFVV, 24));
    // vfmv.s.f v25, f1 (funct6=0x10, vm=1, vs2=0, rs1=1, OPFVF)
    push32!(enc_opv(0x10, true, 0, 1, FUNCT3_OPFVF, 25));
    // vfredusum.vs v26, v24, v25 (funct6=0x01, OPFVV)
    push32!(enc_opv(0x01, true, 24, 25, FUNCT3_OPFVV, 26));
    // vfmv.f.s f13, v26 (funct6=0x10, vm=1, vs1=0, OPFVV)
    push32!(enc_opv(0x10, true, 26, 0, FUNCT3_OPFVV, 13));
    // vfcvt.x.f.v v27, v24 (funct6=0x12, vm=1, vs1=1, OPFVV)
    push32!(enc_opv(0x12, true, 24, 1, FUNCT3_OPFVV, 27));
    // vmflt.vv v28, v21, v22 (funct6=0x1B, OPFVV)
    push32!(enc_opv(0x1B, true, 21, 22, FUNCT3_OPFVV, 28));

    // --- 3. RVA23 scalar lowered ops (Zicond, Zba, Zbb, Zbs, Zimop, Zcb ALU, Zcmop) + Zawrs ---
    push32!(enc_r(0x07, 3, 2, 0b101, 20, 0x33)); // czero.eqz x20, x2, x3
    push32!(enc_r(0x07, 0, 2, 0b111, 21, 0x33)); // czero.nez x21, x2, x0
    push32!(enc_r(0x10, 3, 2, 0b100, 22, 0x33)); // sh2add x22, x2, x3
    push32!(enc_i(0x080 | 3, 2, 0b001, 23, 0x1B)); // slli.uw x23, x2, 3
    push32!(enc_r(0x20, 3, 2, 0b111, 24, 0x33)); // andn x24, x2, x3
    push32!(enc_i(0x600, 2, 0b001, 25, 0x13)); // clz x25, x2
    push32!(enc_i(0x6B8, 2, 0b101, 26, 0x13)); // rev8 x26, x2
    push32!(enc_r(0x14, 3, 2, 0b001, 27, 0x33)); // bset x27, x2, x3
    push32!(enc_r(0x40, 28, 0, 0b100, 28, 0x73)); // mop.r.0 x28
    push32!(0x00D0_0073); // wrs.nto
    insns.push((0x9C45, 2)); // Zcb: c.mul x8, x9
    insns.push((0x6081, 2)); // Zcmop: c.mop.1

    // --- 4. Memory extension ops (MUST bail cleanly to single-step and then resume batch!) ---
    push32!(enc_vse(24, 12, 0b110)); // vse32.v v24, (x12)
    push32!(enc_vle(29, 12, 0b110)); // vle32.v v29, (x12)
    push32!(enc_s(0x20, 11, 12, 0b001, 0x27)); // fsh f11, 32(x12)
    push32!(enc_i(0x20, 12, 0b001, 14, 0x07)); // flh f14, 32(x12)
                                               // c.sb x9, 0(x12) -> rd'/rs2'=x9 (bits=1), rs1'=x12 (bits=4), uimm=0: 0x8800 | (4<<7) | (1<<2) = 0x8A04
    insns.push((0x8A04, 2)); // c.sb x9, 0(x12)
                             // c.lbu x8, 0(x12) -> 0x8000 | (4<<7) | (0<<2) = 0x8200
    insns.push((0x8200, 2)); // c.lbu x8, 0(x12)

    // --- 5. Post-memory RVV + Zfa tail (verifies fast batch resumes cleanly after memory bail-out!) ---
    push32!(enc_vsetivli(0, 4, vtype_e32_m2));
    push32!(enc_vsetivli(0, 2, vtype_e64_m2));
    push32!(enc_vsetivli(0, 4, vtype_e16_m1));
    push32!(enc_vsetivli(0, 4, vtype_e32_m1));
    push32!(enc_opv(0x00, true, 29, 4, FUNCT3_OPIVV, 30)); // vadd.vv v30, v29, v4
                                                           // Set vill = 1 cleanly via vsetvli x0, x0, vtype_vill (sew=111 reserved -> vill=1)
    push32!(enc_vsetivli(29, 0, 0x38)); // vill=1, vl=0
    push32!(enc_vsetivli(30, 4, vtype_e32_m1)); // restore valid vtype

    let mut bytes = vec![0u8; 0x10000];
    let end_pc = push_insns_mixed(&mut bytes, &insns);

    let mut m_fast = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    let mut m_step = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    for m in [&mut m_fast, &mut m_step] {
        let st = m.state_mut();
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(
                machine::MSTATUS,
                cur | mstatus::FS_INITIAL | mstatus::VS_INITIAL,
            )
            .unwrap();
        st.regs[9] = 0x5A;
        // Clear `edited` on first step so run_fast_batch is permitted.
        m.step(false).unwrap();
    }

    // First verify the pure contiguous RVV prefix (between `pure_rvv_start` and `pure_rvv_end`)
    // executes inside ONE single `run_fast_batch` call once reached!
    let rvv_prefix_len = (pure_rvv_end - pure_rvv_start) as u64;
    let (_tot, batch_ret, single_steps, _batches) = run_mixed_fast_to_end(&mut m_fast, end_pc);
    assert_eq!(
        batch_ret,
        (insns.len() as u64) - 7,
        "all 84 non-memory instructions (after leading NOP) must retire in fast batches"
    );
    // Only the 6 explicit memory ops (with bounded multi-element turns on vse32.v/vle32.v)
    // bail to single-step; every register extension op runs in-batch.
    assert!(
        single_steps > 0 && single_steps <= 16,
        "only the 6 memory extension ops should bail to single-step; got single_steps={single_steps}"
    );

    // Explicitly verify a standalone pure RVV register block retires in a SINGLE run_fast_batch call!
    let mut pure_rvv_insns = vec![(enc_i(0, 0, 0, 0, 0x13), 4u8)]; // NOP to clear `edited`
    pure_rvv_insns.extend_from_slice(&insns[pure_rvv_start..pure_rvv_end]);
    let mut pure_bytes = vec![0u8; 0x10000];
    push_insns_mixed(&mut pure_bytes, &pure_rvv_insns);
    let mut m_pure = build_machine(
        IsaProfile::Rva23Scalar,
        &pure_bytes,
        vec![rvv_extension_128()],
    );
    {
        let st = m_pure.state_mut();
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(
                machine::MSTATUS,
                cur | mstatus::FS_INITIAL | mstatus::VS_INITIAL,
            )
            .unwrap();
        st.regs[1] = 4;
        st.regs[3] = 7;
    }
    m_pure.step(false).unwrap();
    let pure_batch = m_pure.run_fast_batch(rvv_prefix_len, TOHOST).unwrap();
    assert_eq!(
        pure_batch.outcome.executed, rvv_prefix_len,
        "entire contiguous RVV config/ALU/mask/perm/red sequence must execute inside one run_fast_batch"
    );
    drop(pure_batch);

    while m_step.state().pc != end_pc {
        let t = m_step.step(false).unwrap();
        assert!(matches!(
            t.hart().outcome,
            StepOutcome::InstructionRetired(_) | StepOutcome::InstructionInProgress(_)
        ));
    }

    assert_full_architectural_parity(&m_fast, &m_step);
}

#[test]
fn ext_call_bails_on_vs_off_at_entry_and_mid_batch() {
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let insns = [
        (enc_i(11, 0, 0, 1, 0x13), 4u8),
        (enc_i(22, 0, 0, 2, 0x13), 4u8),
        (enc_vsetivli(3, 4, vtype_e32_m1), 4u8), // VS == Off -> must bail & trap
        (enc_i(99, 0, 0, 4, 0x13), 4u8),
    ];
    let mut bytes = vec![0u8; 0x10000];
    push_insns_mixed(&mut bytes, &insns);

    // Case A: prefix retires (executed == 2), bails cleanly before vsetivli with VS == Off.
    let mut m = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    assert_eq!(
        m.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        0
    );
    let b = m.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b.outcome.executed, 2);
    drop(b);
    assert_eq!(m.state().pc, BASE + 8);
    assert_eq!(
        (m.state().regs[1], m.state().regs[2], m.state().regs[3]),
        (11, 22, 0)
    );
    assert_eq!(rvv_state(&m).vl(), 0);

    // Case B: at entry on vsetivli with VS == Off -> executed == 0, zero mutations.
    let b2 = m.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b2.outcome.executed, 0);
    drop(b2);
    assert_eq!(m.state().pc, BASE + 8);

    // Single-step enters IllegalInstruction trap.
    let t = m.step(false).unwrap();
    assert!(matches!(t.hart().outcome, StepOutcome::TrapEntered(_)));
    assert_eq!(
        m.state().csr.read(machine::MCAUSE).unwrap(),
        ExceptionCause::IllegalInstruction as u64
    );
}

#[test]
fn ext_call_bails_on_fs_off_for_rvv_fp_zfa_and_zfhmin() {
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let cases = [
        ("rvv_vfadd", enc_opv(0x00, true, 1, 2, FUNCT3_OPFVV, 3)),
        ("zfa_fli_s", enc_r(0x78, 1, 16, 0b000, 1, 0x53)),
        ("zfhmin_fmv_h_x", enc_r(0x7A, 0, 1, 0b000, 1, 0x53)),
        ("zfhmin_fcvt_s_h", enc_r(0x20, 2, 1, 0b000, 1, 0x53)),
    ];
    for (name, op) in cases {
        let insns = [
            (enc_vsetivli(0, 4, vtype_e32_m1), 4u8), // step 1: clear `edited` & set legal vtype
            (enc_i(5, 0, 0, 1, 0x13), 4u8),
            (op, 4u8),
        ];
        let mut bytes = vec![0u8; 0x10000];
        push_insns_mixed(&mut bytes, &insns);
        let mut m = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
        {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            // Explicitly ensure FS == Off while VS == Initial.
            st.csr
                .write(machine::MSTATUS, (cur & !mstatus::FS) | mstatus::VS_INITIAL)
                .unwrap();
        }
        m.step(false).unwrap(); // 0x00 -> 0x04
        let b = m.run_fast_batch(10, TOHOST).unwrap();
        assert_eq!(b.outcome.executed, 1, "{name}: prefix addi must retire");
        drop(b);
        assert_eq!(m.state().pc, BASE + 8, "{name}: must bail before FP op");
        assert_eq!(
            m.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS,
            0
        );

        let b2 = m.run_fast_batch(10, TOHOST).unwrap();
        assert_eq!(
            b2.outcome.executed, 0,
            "{name}: entry with FS==Off must bail"
        );
        drop(b2);

        let t = m.step(false).unwrap();
        assert!(
            matches!(t.hart().outcome, StepOutcome::TrapEntered(_)),
            "{name}: single-step must trap"
        );
        assert_eq!(
            m.state().csr.read(machine::MCAUSE).unwrap(),
            ExceptionCause::IllegalInstruction as u64
        );
    }
}

#[test]
fn ext_call_bails_on_vtype_vill_and_reserved_frm() {
    // 1. vsetivli sets vill = 1, then vadd.vv must bail cleanly and trap in single-step.
    let insns_vill = [
        (enc_i(0, 0, 0, 0, 0x13), 4u8),  // NOP to clear `edited`
        (enc_vsetivli(1, 2, 0x38), 4u8), // illegal vtypei -> vill = 1, retires in-batch
        (enc_opv(0x00, true, 1, 2, FUNCT3_OPIVV, 3), 4u8), // vadd.vv -> bails on vill=1
    ];
    let mut bytes_vill = vec![0u8; 0x10000];
    push_insns_mixed(&mut bytes_vill, &insns_vill);
    let mut m_vill = build_machine(
        IsaProfile::Rva23Scalar,
        &bytes_vill,
        vec![rvv_extension_128()],
    );
    {
        let st = m_vill.state_mut();
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(machine::MSTATUS, cur | mstatus::VS_INITIAL)
            .unwrap();
    }
    m_vill.step(false).unwrap(); // 0x00 -> 0x04
    let b = m_vill.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(
        b.outcome.executed, 1,
        "vsetivli setting vill=1 retires in-batch"
    );
    drop(b);
    assert_eq!(rvv_state(&m_vill).vtype(), VTYPE_VILL);
    assert_eq!(m_vill.state().pc, BASE + 8);
    let b2 = m_vill.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b2.outcome.executed, 0, "vadd.vv with vill==1 must bail");
    drop(b2);
    let t = m_vill.step(false).unwrap();
    assert!(matches!(t.hart().outcome, StepOutcome::TrapEntered(_)));
    assert_eq!(
        m_vill.state().csr.read(machine::MCAUSE).unwrap(),
        ExceptionCause::IllegalInstruction as u64
    );

    // 2. Reserved `frm` (5) in fcsr causes vector FP, Zfa (rm=7), and Zfhmin (rm=7) to bail cleanly.
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let frm_cases = [
        (
            "rvv_vfadd_bad_frm",
            enc_opv(0x00, true, 1, 2, FUNCT3_OPFVV, 3),
        ),
        ("zfa_fround_dyn_bad_frm", enc_r(0x20, 4, 1, 0b111, 6, 0x53)),
        (
            "zfhmin_fcvt_h_s_dyn_bad_frm",
            enc_r(0x22, 0, 1, 0b111, 6, 0x53),
        ),
    ];
    for (name, op) in frm_cases {
        let insns = [
            (enc_i(0, 0, 0, 0, 0x13), 4u8), // NOP to clear `edited`
            (enc_vsetivli(0, 4, vtype_e32_m1), 4u8),
            (op, 4u8),
        ];
        let mut bytes = vec![0u8; 0x10000];
        push_insns_mixed(&mut bytes, &insns);
        let mut m = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
        {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr
                .write(
                    machine::MSTATUS,
                    cur | mstatus::FS_INITIAL | mstatus::VS_INITIAL,
                )
                .unwrap();
            st.fcsr.write_frm_bits(5); // reserved rounding mode
        }
        m.step(false).unwrap(); // 0x00 -> 0x04
        let b = m.run_fast_batch(10, TOHOST).unwrap();
        assert_eq!(
            b.outcome.executed, 1,
            "{name}: vsetivli retires before FP op"
        );
        drop(b);
        assert_eq!(
            m.state().pc,
            BASE + 8,
            "{name}: must bail before reserved-frm op"
        );
        let b2 = m.run_fast_batch(10, TOHOST).unwrap();
        assert_eq!(b2.outcome.executed, 0, "{name}: must bail at entry");
        drop(b2);
        let t = m.step(false).unwrap();
        assert!(matches!(t.hart().outcome, StepOutcome::TrapEntered(_)));
        assert_eq!(
            m.state().csr.read(machine::MCAUSE).unwrap(),
            ExceptionCause::IllegalInstruction as u64
        );
    }
}

#[test]
fn ext_call_respects_mtimecmp_and_stimecmp_exact_cycle_boundaries() {
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let insns = [
        (enc_i(0, 0, 0, 0, 0x13), 4u8), // NOP to clear `edited` (cycle 0 -> 1)
        (enc_vsetivli(0, 4, vtype_e32_m1), 4u8),
        (enc_opv(0x14, true, 0, 17, FUNCT3_OPMVV, 1), 4u8), // vid.v v1
        (enc_opv(0x00, true, 1, 1, FUNCT3_OPIVI, 2), 4u8),  // vadd.vi v2, v1, 1
        (enc_opv(0x00, true, 2, 1, FUNCT3_OPIVV, 3), 4u8),  // vadd.vv v3, v2, v1
        (enc_r(0x78, 1, 16, 0b000, 1, 0x53), 4u8),          // fli.s f1, 16
        (enc_opv(0x00, true, 3, 1, FUNCT3_OPFVF, 4), 4u8),  // vfadd.vf v4, v3, f1
        (enc_i(77, 0, 0, 5, 0x13), 4u8),
    ];
    let mut bytes = vec![0u8; 0x10000];
    push_insns_mixed(&mut bytes, &insns);

    // 1. MTIE + mtimecmp = 4 -> after 1 step (mtime=1), batch caps at 3 (mtime=4)
    let mut m = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    {
        let st = m.state_mut();
        st.privilege = PrivilegeMode::Machine;
        st.csr
            .set_mstatus(mstatus::FS_INITIAL | mstatus::VS_INITIAL);
        st.csr.write_as_machine(machine::MIE, 1 << 7).unwrap();
        let bytes_cmp = 4u64.to_le_bytes();
        let req = PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4000,
            PhysicalWidth::Doubleword,
            &bytes_cmp,
        )
        .unwrap();
        m.test_data().lock().unwrap().access(req).unwrap();
    }
    m.step(false).unwrap(); // 0x00 -> 0x04, mcycle = 1
    let b1 = m.run_fast_batch(64, TOHOST).unwrap();
    assert_eq!(
        b1.outcome.executed, 3,
        "MTIE mtimecmp=4 must cap RVV+Zfa batch at 3"
    );
    drop(b1);
    assert_eq!(m.state().pc, BASE + 16);
    assert_eq!(m.state().csr.read(machine::MCYCLE).unwrap(), 4);

    // 2. STCE + STIE + stimecmp = 7 -> after 1 step (or clearing `edited` via state_mut+step? no, don't wait: state_mut sets edited, so let's advance 1 step!)
    {
        let st = m.state_mut();
        st.privilege = PrivilegeMode::Supervisor;
        st.csr
            .set_mstatus(mstatus::FS_INITIAL | mstatus::VS_INITIAL);
        st.csr.write_as_machine(machine::MIDELEG, 1 << 5).unwrap();
        st.csr.write_as_machine(machine::MIE, 1 << 5).unwrap();
        st.csr
            .write_as_machine(machine::MENVCFG, 1u64 << 63)
            .unwrap();
        st.csr.write_as_machine(supervisor::STIMECMP, 8).unwrap();
    }
    m.step(false).unwrap(); // 0x10 -> 0x14, mcycle = 5
    let b2 = m.run_fast_batch(64, TOHOST).unwrap();
    assert_eq!(
        b2.outcome.executed, 3,
        "STIE stimecmp=8 must cap RVV+Zfa batch at 3 more"
    );
    drop(b2);
    assert_eq!(m.state().pc, BASE + 32);
    assert_eq!(m.state().csr.read_as_machine(machine::MCYCLE).unwrap(), 8);
}

#[test]
fn ext_call_host_memory_denied_rolls_back_all_state_without_bus_deadlock() {
    #[derive(Debug, Clone, Default)]
    struct UndoTrackState {
        counter: u64,
        undo_counter: u64,
        undo_active: bool,
    }
    impl ExtensionState for UndoTrackState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
        fn supports_in_place_undo(&self) -> bool {
            true
        }
        fn begin_undo(&mut self) {
            self.undo_active = true;
            self.undo_counter = self.counter;
        }
        fn commit_undo(&mut self) {
            self.undo_active = false;
        }
        fn rollback_undo(&mut self) -> bool {
            if !self.undo_active {
                return false;
            }
            self.counter = self.undo_counter;
            self.undo_active = false;
            true
        }
    }

    /// Deliberately mislabeled ratified extension (`may_access_memory == false`) whose
    /// handlers mutate GPR, FPR, fflags, and ExtensionState before invoking memory/CBO host
    /// methods (including one that ignores `Err` and tries to return `Ok`).
    #[derive(Debug)]
    struct MislabeledMemExt {
        desc: ExtensionDescriptor,
        exec_calls: Arc<AtomicUsize>,
    }
    impl MislabeledMemExt {
        fn new(exec_calls: Arc<AtomicUsize>) -> Arc<Self> {
            // Custom opcode space isn't ratified, so use unclaimed OP-32/OP encodings (`0x57` OP-V)
            Arc::new(Self {
                desc: ExtensionDescriptor {
                    id: ExtensionId::new("mislabeled_ratified", "1.0"),
                    class: ExtensionClass::StandardOrDraft {
                        spec_name: "TestMislabeled".into(),
                        spec_version: "1.0".into(),
                        ratified: true,
                        misa_bit: None,
                    },
                    encodings: vec![
                        EncodingClaim::new_32(0xFE00_707F, 0x0000_0057), // 0: load (propagates ?)
                        EncodingClaim::new_32(0xFE00_707F, 0x0200_0057), // 1: store (propagates ?)
                        EncodingClaim::new_32(0xFE00_707F, 0x0400_0057), // 2: cbo.zero (with prior mutations)
                        EncodingClaim::new_32(0xFE00_707F, 0x0600_0057), // 3: load (swallows Err, returns Ok!)
                        EncodingClaim::new_32(0xFE00_707F, 0x0800_0057), // 4: store_multi_chunk
                        EncodingClaim::new_32(0xFE00_707F, 0x0A00_0057), // 5: load_misaligned_halfword
                        EncodingClaim::new_32(0xFE00_707F, 0x0C00_0057), // 6: clean cbo.zero (retires in single-step)
                    ],
                    csrs: Vec::new(),
                    has_state: true,
                    context_status: ContextStatusClass::None,
                    program_buffer_eligible: false,
                    budget: TransactionBudget {
                        max_data_translations: 2,
                        max_data_transactions: 10,
                    },
                },
                exec_calls,
            })
        }
    }
    impl IsaExtension for MislabeledMemExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(UndoTrackState::default())
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.exec_calls.fetch_add(1, Ordering::SeqCst);
            let rd = ((instr.raw >> 7) & 0x1F) as u8;
            let rs1 = ((instr.raw >> 15) & 0x1F) as u8;
            let rs2 = ((instr.raw >> 20) & 0x1F) as u8;
            let addr = host.read_gpr(rs1);

            // Mutate GPR, FPR, fflags, and ExtensionState BEFORE attempting memory access!
            // (Skip pre-mutation on claim 6 so single-step CBO sole-operation rule passes.)
            if instr.claim_index != 6 {
                host.write_gpr(rd, 0xDEAD_BEEF_CAFE_BABEu64);
                host.write_fpr(1, 0x1234_5678_9ABC_DEF0u64);
                host.accrue_fflags(0x15);
                host.state_mut()
                    .as_any_mut()
                    .downcast_mut::<UndoTrackState>()
                    .unwrap()
                    .counter += 99;
            }

            match instr.claim_index {
                0 => {
                    let bytes = host.load(addr, PhysicalWidth::Word)?;
                    host.write_gpr(
                        rd,
                        u64::from(u32::from_le_bytes(bytes[..4].try_into().unwrap())),
                    );
                }
                1 => {
                    let val = host.read_gpr(rs2) as u32;
                    host.store(addr, PhysicalWidth::Word, &val.to_le_bytes())?;
                    host.write_gpr(rd, 0x42);
                }
                2 | 6 => {
                    host.execute_cache_block_op(CacheBlockOp::Zero, addr)?;
                    if instr.claim_index == 2 {
                        host.write_gpr(rd, 0x43);
                    }
                }
                3 => {
                    // Deliberately swallow error and attempt to retire!
                    if let Ok(bytes) = host.load(addr, PhysicalWidth::Word) {
                        host.write_gpr(
                            rd,
                            u64::from(u32::from_le_bytes(bytes[..4].try_into().unwrap())),
                        );
                    }
                }
                4 => {
                    let chunks = [ExtensionStoreChunk {
                        vaddr: addr,
                        width: PhysicalWidth::Word,
                        bytes: [0x77, 0x66, 0x55, 0x44, 0, 0, 0, 0],
                    }];
                    host.store_multi_chunk(&chunks)?;
                    host.write_gpr(rd, 0x44);
                }
                5 => {
                    let hw = host.load_misaligned_halfword(addr)?;
                    host.write_gpr(rd, u64::from(hw));
                }
                _ => return Err(ExtensionExecError::illegal_instruction()),
            }
            Ok(ExtensionExecOutcome::default())
        }
    }

    for claim_idx in 0..7u32 {
        let calls = Arc::new(AtomicUsize::new(0));
        let ext = MislabeledMemExt::new(calls.clone());
        let mislabeled_word = enc_r(claim_idx, 2, 1, 0, 3, 0x57);
        let insns = [
            (enc_i(0, 0, 0, 0, 0x13), 4u8),     // NOP to clear `edited`
            (enc_i(0x100, 0, 0, 4, 0x13), 4u8), // prefix: x4 = 0x100
            (mislabeled_word, 4u8),             // mislabeled op at BASE+8 -> must roll back & bail!
        ];
        let mut bytes = vec![0u8; 0x10000];
        push_insns_mixed(&mut bytes, &insns);
        // Seed memory word at BASE + 0x2000 (= offset 0x2000)
        bytes[0x2000..0x2004].copy_from_slice(&0xCAFE_1234u32.to_le_bytes());

        let mut m = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![ext]);
        {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr
                .write(machine::MSTATUS, cur | mstatus::FS_INITIAL)
                .unwrap();
            st.regs[1] = BASE + 0x2000 + if claim_idx == 5 { 1 } else { 0 };
            st.regs[2] = 0xAABB_CCDD;
            st.regs[3] = 0x1111_2222;
            st.fpr
                .write(1, crate::fpu::Fpr::from_bits(0x5555_6666_7777_8888));
        }

        m.step(false).unwrap(); // 0x00 -> 0x04
        let b = m.run_fast_batch(10, TOHOST).unwrap();
        // Prefix retires (1), mislabeled op invokes attempt_extension (calls == 1) and bails!
        assert_eq!(
            b.outcome.executed, 1,
            "claim {claim_idx}: only prefix must retire"
        );
        drop(b);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(m.state().pc, BASE + 8);
        // All mutations made before host.load/store/cbo MUST be completely rolled back!
        assert_eq!(
            m.state().regs[3],
            0x1111_2222,
            "claim {claim_idx}: x3 rolled back"
        );
        assert_eq!(
            m.state().regs[4],
            0x100,
            "claim {claim_idx}: prefix x4 kept"
        );
        assert_eq!(
            m.state().fpr.read(1).bits(),
            0x5555_6666_7777_8888,
            "claim {claim_idx}: f1 rolled back"
        );
        assert_eq!(
            m.state().fcsr.flags_bits(),
            0,
            "claim {claim_idx}: fflags rolled back"
        );
        assert_eq!(
            m.state().csr.read(machine::MSTATUS).unwrap() & mstatus::FS,
            mstatus::FS_INITIAL,
            "claim {claim_idx}: mstatus.FS rolled back"
        );
        assert_eq!(
            m.state()
                .csr
                .ext_state(m.state().csr.ext_states().len() - 1)
                .as_any()
                .downcast_ref::<UndoTrackState>()
                .unwrap()
                .counter,
            0,
            "claim {claim_idx}: ExtensionState rolled back"
        );

        // Now single-step executes the mislabeled instruction authoritatively via HostMemory::Port!
        let t = m.step(false).unwrap();
        if claim_idx == 2 {
            // Pre-CBO mutations violate HostMemory::Port's sole-operation rule (SimulatorFailure),
            // whereas under HostMemory::Denied above it safely rolled back and bailed without failure.
            assert!(matches!(t.hart().outcome, StepOutcome::SimulatorFailure(_)));
            continue;
        }
        assert!(matches!(
            t.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(m.state().pc, BASE + 12);
        let expected_counter = if claim_idx == 6 { 0 } else { 99 };
        assert_eq!(
            m.state()
                .csr
                .ext_state(m.state().csr.ext_states().len() - 1)
                .as_any()
                .downcast_ref::<UndoTrackState>()
                .unwrap()
                .counter,
            expected_counter
        );
        match claim_idx {
            0 => assert_eq!(m.state().regs[3], 0xCAFE_1234),
            1 => {
                assert_eq!(m.state().regs[3], 0x42);
                assert_eq!(
                    m.memory().lock().unwrap().read_word(0x2000).unwrap(),
                    0xAABB_CCDD
                );
            }
            3 => assert_eq!(m.state().regs[3], 0xCAFE_1234),
            4 => {
                assert_eq!(m.state().regs[3], 0x44);
                assert_eq!(
                    m.memory().lock().unwrap().read_word(0x2000).unwrap(),
                    0x4455_6677
                );
            }
            5 => assert_eq!(m.state().regs[3], 0xFE12),
            6 => {
                for off in (0x2000..0x2040).step_by(4) {
                    assert_eq!(m.memory().lock().unwrap().read_word(off).unwrap(), 0);
                }
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn ext_call_sv39_paged_ab_differential_parity() {
    let vtype_e32_m1 = vtype_bits(false, true, 0b010, 0b000);
    let insns = [
        (enc_vsetivli(1, 4, vtype_e32_m1), 4u8),
        (enc_opv(0x14, true, 0, 17, FUNCT3_OPMVV, 1), 4u8), // vid.v v1
        (enc_opv(0x00, true, 1, 10, FUNCT3_OPIVI, 2), 4u8), // vadd.vi v2, v1, 10
        (enc_r(0x78, 1, 16, 0b000, 1, 0x53), 4u8),          // zfa fli.s f1, 16
        (enc_r(0x7A, 0, 1, 0b000, 2, 0x53), 4u8),           // zfhmin fmv.h.x f2, x1
        (enc_r(0x20, 2, 2, 0b000, 3, 0x53), 4u8),           // zfhmin fcvt.s.h f3, f2
        (enc_opv(0x00, true, 2, 1, FUNCT3_OPFVF, 4), 4u8),  // vfadd.vf v4, v2, f1
        (enc_i(123, 0, 0, 5, 0x13), 4u8),
    ];
    let mut bytes = vec![0u8; 0x10000];
    let end_pc = push_insns_mixed(&mut bytes, &insns);

    // Sv39 tables:
    //   L2[2] at BASE+0x2000 -> L1 at BASE+0x3000
    //   L1[0] at BASE+0x3000 -> L0 at BASE+0x4000
    //   L0[0] at BASE+0x4000 -> code PA BASE+0x0000 (V|R|W|X|A|D = 0xCF)
    let l2_pte = (((BASE + 0x3000) >> 12) << 10) | 0x1;
    bytes[0x2000 + 2 * 8..0x2000 + 2 * 8 + 8].copy_from_slice(&l2_pte.to_le_bytes());
    let l1_pte = (((BASE + 0x4000) >> 12) << 10) | 0x1;
    bytes[0x3000..0x3008].copy_from_slice(&l1_pte.to_le_bytes());
    let l0_code = ((BASE >> 12) << 10) | 0xCF;
    bytes[0x4000..0x4008].copy_from_slice(&l0_code.to_le_bytes());

    let mut m_fast = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    let mut m_step = build_machine(IsaProfile::Rva23Scalar, &bytes, vec![rvv_extension_128()]);
    let satp = (8u64 << 60) | ((BASE + 0x2000) >> 12);
    for m in [&mut m_fast, &mut m_step] {
        let st = m.state_mut();
        st.csr.write(supervisor::SATP, satp).unwrap();
        st.privilege = PrivilegeMode::Supervisor;
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(
                machine::MSTATUS,
                cur | mstatus::FS_INITIAL | mstatus::VS_INITIAL,
            )
            .unwrap();
    }

    // Warm SoftwareTlb with 1 single step on instruction 0, then entire remaining sequence
    // MUST run in ONE fast batch under Sv39!
    m_fast.step(false).unwrap();
    m_step.step(false).unwrap();
    let rem = (insns.len() - 1) as u64;
    let b = m_fast.run_fast_batch(rem, TOHOST).unwrap();
    assert_eq!(
        b.outcome.executed, rem,
        "all remaining Sv39 RVV+Zfa+Zfhmin register ops must retire in one fast batch"
    );
    drop(b);
    while m_step.state().pc != end_pc {
        assert!(matches!(
            m_step.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    assert_full_architectural_parity(&m_fast, &m_step);
}
