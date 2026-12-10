//! Integration tests for RVV 1.0 V1 (`RvvState`, 7 routed CSRs, and `vsetvli`/`vsetivli`/`vsetvl`).

#[allow(dead_code)]
mod common;

use ruscv_sim::core::observation::Observation;
use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{PrivilegeMode, RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus, supervisor, CsrError};
use ruscv_sim::dm::DebugModule;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::ext::rvv::{
    CSR_VCSR, CSR_VL, CSR_VLENB, CSR_VSTART, CSR_VTYPE, CSR_VXRM, CSR_VXSAT, VTYPE_VILL,
};
use ruscv_sim::ext::{
    rvv_extension, rvv_extension_128, CompositionRoute, ExtensionConfigError, IsaExtension,
    RvvExtension, RvvState,
};
use ruscv_sim::machine::{IsaProfile, Machine, MachineConfig, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::RiscVSimulator;
use std::sync::{Arc, Mutex};

const MISA_V_BIT: u64 = 1 << (b'V' - b'A');

fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn enc_csr(funct3: u32, rd: u32, csr: u16, rs1_or_uimm: u32) -> u32 {
    (u32::from(csr) << 20) | (rs1_or_uimm << 15) | (funct3 << 12) | (rd << 7) | 0x73
}

fn enc_vsetvli(rd: u32, rs1: u32, vtypei_11: u32) -> u32 {
    ((vtypei_11 & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

fn enc_vsetivli(rd: u32, uimm_5: u32, vtypei_10: u32) -> u32 {
    (0b11 << 30)
        | ((vtypei_10 & 0x3FF) << 20)
        | ((uimm_5 & 0x1F) << 15)
        | (0b111 << 12)
        | (rd << 7)
        | 0x57
}

fn enc_vsetvl(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b1000000 << 25) | (rs2 << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

fn core_with_code(words: &[u32], isa: IsaProfile, exts: Vec<Arc<dyn IsaExtension>>) -> RiscvCore {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut mem = ram.lock().unwrap();
        for (i, &w) in words.iter().enumerate() {
            mem.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let mut core = RiscvCore::new(ram.clone(), ram);
    core.set_isa_profile(isa).unwrap();
    core.set_ram_window(0, 0x10000);
    core.set_extensions(exts, CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core
}

fn set_mstatus_vs(core: &mut RiscvCore, vs_field: u64) {
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    let next = (cur & !mstatus::VS) | vs_field;
    core.state_mut().csr.write(machine::MSTATUS, next).unwrap();
}

#[test]
fn vlen_validation_and_rvv_state_helpers() {
    for &valid in &[
        128u32, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
    ] {
        let ext = RvvExtension::new(valid).expect("valid power-of-two VLEN must succeed");
        assert_eq!(ext.vlen(), valid);
        let boxed = ext.init_state();
        let st = boxed.as_any().downcast_ref::<RvvState>().unwrap();
        assert_eq!(st.vlen(), valid);
        assert_eq!(st.vlenb(), u64::from(valid / 8));
        assert_eq!(st.vreg(0).len(), (valid / 8) as usize);
        assert_eq!(st.vreg(31).len(), (valid / 8) as usize);
        assert!(st.vill());
        assert_eq!(st.vtype(), VTYPE_VILL);
        assert_eq!(st.vl(), 0);
        assert_eq!(st.vstart(), 0);
        assert!(!st.vxsat());
        assert_eq!(st.vxrm(), 0);
        assert_eq!(st.vcsr(), 0);
        assert!(!st.vma());
        assert!(!st.vta());
        assert_eq!(st.sew_bits(), None);
        assert_eq!(st.lmul_eighths(), None);
        assert_eq!(st.vlmax(), None);
    }

    for &invalid in &[0u32, 1, 64, 96, 127, 129, 192, 255, 384, 65535, 131072] {
        let err = RvvExtension::new(invalid).unwrap_err();
        assert!(
            matches!(err, ExtensionConfigError::InvalidVlen { vlen, .. } if vlen == invalid),
            "expected InvalidVlen for {invalid}, got {err:?}"
        );
        assert!(matches!(
            rvv_extension(invalid),
            Err(ExtensionConfigError::InvalidVlen { vlen, .. }) if vlen == invalid
        ));
    }

    // Vector register and element read/write helpers.
    let ext = rvv_extension(256).unwrap();
    let mut boxed = ext.init_state();
    let st = boxed.as_any_mut().downcast_mut::<RvvState>().unwrap();
    let pattern: Vec<u8> = (0u8..32).collect();
    st.write_vreg(3, &pattern);
    let mut readback = vec![0u8; 32];
    st.read_vreg(3, &mut readback);
    assert_eq!(readback, pattern);

    st.write_elem_u64(4, 3, 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(st.read_elem_u64(4, 3), 0xDEAD_BEEF_CAFE_BABE);
    st.write_elem_u32(5, 1, 0x1234_5678);
    assert_eq!(st.read_elem_u32(5, 1), 0x1234_5678);
    st.write_elem_u16(6, 2, 0xABCD);
    assert_eq!(st.read_elem_u16(6, 2), 0xABCD);
    st.write_elem_u8(7, 31, 0x5A);
    assert_eq!(st.read_elem_u8(7, 31), 0x5A);

    st.reset();
    assert!(st.vreg(3).iter().all(|&b| b == 0));
    assert_eq!(st.read_elem_u64(4, 3), 0);
    assert!(st.vill());
}

#[test]
fn misa_v_composition_and_vs_off_gating_on_profiles() {
    for isa in [IsaProfile::Rv64imafdc, IsaProfile::Rva23Scalar] {
        let mut program = Vec::new();
        // 7 CSR reads (CSRRS x10, csr, x0)
        let csrs = [
            CSR_VSTART, CSR_VXSAT, CSR_VXRM, CSR_VCSR, CSR_VL, CSR_VTYPE, CSR_VLENB,
        ];
        for csr in csrs {
            program.push(enc_csr(0b010, 10, csr, 0));
        }
        // 4 writable CSR writes (CSRRWI x0, csr, 1)
        for csr in [CSR_VSTART, CSR_VXSAT, CSR_VXRM, CSR_VCSR] {
            program.push(enc_csr(0b101, 0, csr, 1));
        }
        // 3 vsetvl* instructions
        program.push(enc_vsetvli(11, 1, vtype_bits(false, false, 0, 0)));
        program.push(enc_vsetivli(11, 4, vtype_bits(false, false, 0, 0)));
        program.push(enc_vsetvl(11, 1, 2));

        let mut core = core_with_code(&program, isa, vec![rvv_extension_128()]);
        assert_ne!(
            core.state().csr.read(machine::MISA).unwrap() & MISA_V_BIT,
            0,
            "misa.V must be 1 on {}",
            isa.name()
        );
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_OFF
        );
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::SD,
            0
        );

        core.state_mut().regs[1] = 8;
        core.state_mut().regs[2] = u64::from(vtype_bits(false, false, 0, 0));
        core.state_mut().regs[10] = 0xAA;
        core.state_mut().regs[11] = 0xBB;

        for (idx, &word) in program.iter().enumerate() {
            let pc = (idx * 4) as u64;
            core.state_mut().pc = pc;
            let step = core.step_transition(true);
            let StepOutcome::TrapEntered(trap) = step.outcome else {
                panic!("op #{idx} ({word:#010x}) must trap IllegalInstruction when VS == Off");
            };
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::IllegalInstruction)
            );
            assert_eq!(trap.mtval, u64::from(word));
            // Restore M-mode PC for next instruction probe without changing VS.
            core.state_mut().privilege = PrivilegeMode::Machine;
            assert_eq!(
                core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
                mstatus::VS_OFF
            );
        }

        // Zero side effects from trapped operations.
        assert_eq!(core.state().regs[10], 0xAA);
        assert_eq!(core.state().regs[11], 0xBB);
        assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 0);
        assert_eq!(core.state().csr.read(CSR_VXSAT).unwrap(), 0);
        assert_eq!(core.state().csr.read(CSR_VXRM).unwrap(), 0);
        assert_eq!(core.state().csr.read(CSR_VCSR).unwrap(), 0);
        assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
        assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
        assert_eq!(core.state().csr.read(CSR_VLENB).unwrap(), 16);
    }
}

#[test]
fn vs_initial_clean_dirty_transitions_and_debug_program_buffer_exclusion() {
    let vsetvli = enc_vsetvli(10, 1, vtype_bits(false, false, 0, 0));
    let csrr_vl = enc_csr(0b010, 11, CSR_VL, 0);
    let csrrwi_vstart = enc_csr(0b101, 0, CSR_VSTART, 3);
    let mut core = core_with_code(
        &[csrr_vl, vsetvli, csrr_vl, csrrwi_vstart],
        IsaProfile::Rv64imafdc,
        vec![rvv_extension_128()],
    );
    core.state_mut().regs[1] = 4;

    // 1. Enable VS = Clean; CSR read keeps VS == Clean and SD == 0.
    set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
    let s0 = core.step_transition(true);
    assert!(matches!(s0.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[11], 0);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_CLEAN
    );

    // 2. vsetvli transitions VS from Clean -> Dirty (SD = 1).
    let s1 = core.step_transition(true);
    assert!(matches!(s1.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[10], 4);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.state().csr.read(supervisor::SSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );

    // 3. Clean via sstatus.VS = Clean; CSR read stays Clean; CSR write transitions Clean -> Dirty.
    let cur_sstatus = core.state().csr.read(supervisor::SSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(
            supervisor::SSTATUS,
            (cur_sstatus & !mstatus::VS) | mstatus::VS_CLEAN,
        )
        .unwrap();
    let s2 = core.step_transition(true);
    assert!(matches!(s2.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[11], 4);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_CLEAN
    );

    let s3 = core.step_transition(true);
    assert!(matches!(s3.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 3);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );

    // 4. VS = Initial also permits vsetvli and transitions Initial -> Dirty.
    let mut core_init = core_with_code(
        &[vsetvli],
        IsaProfile::Rv64imafdc,
        vec![rvv_extension_128()],
    );
    core_init.state_mut().regs[1] = 2;
    set_mstatus_vs(&mut core_init, mstatus::VS_INITIAL);
    let si = core_init.step_transition(true);
    assert!(matches!(si.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core_init.state().regs[10], 2);
    assert_eq!(
        core_init.state().csr.read(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );

    // 5. Debug Mode program-buffer eligibility is false for V1 (even when VS != Off).
    const DMCONTROL: u8 = 0x10;
    const ABSTRACTCS: u8 = 0x16;
    const COMMAND: u8 = 0x17;
    const PROGBUF0: u8 = 0x20;
    const PROGBUF1: u8 = 0x21;
    const EBREAK: u32 = 0x0010_0073;
    const POSTEXEC_CMD: u32 = (3 << 20) | (1 << 18);

    let mut dm = DebugModule::new();
    dm.dmi_write(&mut core_init, DMCONTROL, 1 | (1 << 31));
    assert!(matches!(
        core_init.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));

    for prog_op in [vsetvli, csrr_vl, csrrwi_vstart] {
        dm.dmi_write(&mut core_init, ABSTRACTCS, 0b111 << 8);
        dm.dmi_write(&mut core_init, PROGBUF0, prog_op);
        dm.dmi_write(&mut core_init, PROGBUF1, EBREAK);
        dm.dmi_write(&mut core_init, COMMAND, POSTEXEC_CMD);
        while dm.busy() {
            let _ = dm.advance(&mut core_init);
        }
        let cmderr = (dm.dmi_read(&mut core_init, ABSTRACTCS) >> 8) & 0b111;
        assert_eq!(
            cmderr, 3,
            "program-buffer RVV op {prog_op:#010x} must set cmderr=3"
        );
    }
    // Abstract DM CSR read still succeeds.
    assert_eq!(core_init.debug_read_csr(CSR_VL).unwrap(), 2);
}

#[test]
fn csr_ro_protection_warl_masking_vcsr_aliasing_and_vlenb() {
    // Test WARL masking, RO rejection, and vcsr <-> (vxrm, vxsat) aliasing for VLEN=128, 256, 512, 65536.
    for &vlen in &[128u32, 256, 512, 65536] {
        let mut program = vec![
            // Write 0xFFFF to vstart via x1
            enc_csr(0b001, 0, CSR_VSTART, 1),
            // Read vstart into x10
            enc_csr(0b010, 10, CSR_VSTART, 0),
            // Write 0xFF to vxsat via x2
            enc_csr(0b001, 0, CSR_VXSAT, 2),
            // Write 0xFE to vxrm via x3 (bits 1:0 = 2)
            enc_csr(0b001, 0, CSR_VXRM, 3),
            // Read vcsr into x11 (expected: (2 << 1) | 1 = 5)
            enc_csr(0b010, 11, CSR_VCSR, 0),
            // Write 0b1110 (14 -> masked to 0b110 = 6) to vcsr via x4
            enc_csr(0b001, 0, CSR_VCSR, 4),
            // Read vxsat -> x12 (0) and vxrm -> x13 (3)
            enc_csr(0b010, 12, CSR_VXSAT, 0),
            enc_csr(0b010, 13, CSR_VXRM, 0),
            // Read vlenb -> x14
            enc_csr(0b010, 14, CSR_VLENB, 0),
        ];
        // Read-only CSR write traps on vl, vtype, vlenb (including CSRRS with rs1=x5 != x0, x5=0).
        let ro_writes = [
            enc_csr(0b001, 0, CSR_VL, 1),
            enc_csr(0b010, 0, CSR_VTYPE, 5),
            enc_csr(0b011, 0, CSR_VLENB, 1),
        ];
        program.extend_from_slice(&ro_writes);

        let mut core = core_with_code(
            &program,
            IsaProfile::Rv64imafdc,
            vec![rvv_extension(vlen).unwrap()],
        );
        set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
        core.state_mut().privilege = PrivilegeMode::User;
        core.state_mut().regs[1] = 0x1_FFFF;
        core.state_mut().regs[2] = 0xFF;
        core.state_mut().regs[3] = 0xFE;
        core.state_mut().regs[4] = 0b1110;
        core.state_mut().regs[5] = 0;

        for _ in 0..9 {
            let step = core.step_transition(true);
            assert!(matches!(step.outcome, StepOutcome::InstructionRetired(_)));
        }
        assert_eq!(core.state().regs[10], u64::from(vlen - 1));
        assert_eq!(core.state().regs[11], 0b101);
        assert_eq!(core.state().regs[12], 0);
        assert_eq!(core.state().regs[13], 3);
        assert_eq!(core.state().regs[14], u64::from(vlen / 8));
        assert_eq!(core.state().csr.read(CSR_VCSR).unwrap(), 0b110);

        for (offset, &word) in ro_writes.iter().enumerate() {
            core.state_mut().privilege = PrivilegeMode::User;
            core.state_mut().pc = ((9 + offset) * 4) as u64;
            let step = core.step_transition(true);
            let StepOutcome::TrapEntered(trap) = step.outcome else {
                panic!("write to RO CSR {word:#010x} must trap IllegalInstruction");
            };
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::IllegalInstruction)
            );
        }
        // Direct CsrFile write / debug_write_csr also reject RO CSRs with CsrError::ReadOnly.
        assert_eq!(
            core.state_mut().csr.write(CSR_VL, 1),
            Err(CsrError::ReadOnly(CSR_VL))
        );
        assert_eq!(
            core.state_mut().csr.write(CSR_VTYPE, 0),
            Err(CsrError::ReadOnly(CSR_VTYPE))
        );
        assert_eq!(
            core.debug_write_csr(CSR_VLENB, 8),
            Err(CsrError::ReadOnly(CSR_VLENB))
        );
    }
}

#[test]
fn vsetvl_family_matrix_vlmax_keep_vl_vill_and_vstart_clearing() {
    // VLEN = 128:
    // - e8,  m1 => VLMAX = 16
    // - e16, m2 => VLMAX = 16
    // - e16, m1 => VLMAX = 8
    let e8_m1 = vtype_bits(false, false, 0, 0);
    let e16_m2_ta_ma = vtype_bits(true, true, 1, 1);
    let e16_m1 = vtype_bits(false, false, 1, 0);
    let e32_m1 = vtype_bits(false, false, 2, 0);

    let program = [
        // 0: vsetvli x0, x0, e8, m1 -> old vtype is vill=1 -> must stay vill=1, vl=0!
        enc_vsetvli(0, 0, e8_m1),
        // 1: set vstart = 7, then vsetvli x10, x1, e8, m1 (x1 = 5 <= VLMAX=16 -> vl=5, vstart=0)
        enc_csr(0b101, 0, CSR_VSTART, 7),
        enc_vsetvli(10, 1, e8_m1),
        // 3: vsetvli x0, x0, e16, m2, ta, ma (VLMAX stays 16 -> keep vl=5, vtype updated)
        enc_vsetvli(0, 0, e16_m2_ta_ma),
        // 4: vsetvli x0, x0, e16, m1 (VLMAX changes 16 -> 8 -> vill=1, vl=0)
        enc_vsetvli(0, 0, e16_m1),
        // 5: vsetvli x11, x2, e8, m1 (x2 = 100 > VLMAX=16 -> vl=16)
        enc_vsetvli(11, 2, e8_m1),
        // 6: vsetvli x12, x0, e32, m1 (rs1==x0, rd!=x0 -> vl = VLMAX = 4)
        enc_vsetvli(12, 0, e32_m1),
        // 7: vsetivli x13, 3, e32, m1 (uimm=3 <= 4 -> vl=3)
        enc_vsetivli(13, 3, e32_m1),
        // 8: vsetivli x14, 31, e32, m1 (uimm=31 > 4 -> vl=4)
        enc_vsetivli(14, 31, e32_m1),
        // 9: vsetivli x0, 0, e32, m1 (uimm=0 -> vl=0, NOT keep-vl! x0 stays 0)
        enc_vsetivli(0, 0, e32_m1),
        // 10: vsetvl x15, x3, x4 (x3=9, x4=e8_m1 -> vl=9)
        enc_vsetvl(15, 3, 4),
        // 11: vsetvl x0, x0, x5 (x5=e16_m2_ta_ma -> VLMAX 16 == 16 -> keep vl=9!)
        enc_vsetvl(0, 0, 5),
        // 12: vsetvl x16, x0, x6 (rs1=x0, rd!=x0, x6=e16_m1 -> vl=VLMAX=8)
        enc_vsetvl(16, 0, 6),
        // 13: vsetvl x0, x0, x7 (x7 has vill bit 63 set -> illegal -> vill=1, vl=0)
        enc_vsetvl(0, 0, 7),
    ];

    let mut core = core_with_code(&program, IsaProfile::Rv64imafdc, vec![rvv_extension_128()]);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    core.state_mut().regs[1] = 5;
    core.state_mut().regs[2] = 100;
    core.state_mut().regs[3] = 9;
    core.state_mut().regs[4] = u64::from(e8_m1);
    core.state_mut().regs[5] = u64::from(e16_m2_ta_ma);
    core.state_mut().regs[6] = u64::from(e16_m1);
    core.state_mut().regs[7] = VTYPE_VILL;

    // 0: x0, x0 from reset vill=1 -> stays vill=1, vl=0
    let t0 = core.step_transition(true);
    assert!(matches!(t0.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
    if let Some(Observation::Commit(rec)) = t0.observation {
        assert!(rec.effects.gpr.is_empty(), "x0 write must not be recorded");
    }

    // 1..=2: set vstart=7, then vsetvli clears vstart=0 and sets vl=5
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 7);
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[10], 5);
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 5);
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), u64::from(e8_m1));
    assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 0);

    // 3: x0, x0 keep-vl with matching VLMAX=16
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[0], 0);
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 5);
    assert_eq!(
        core.state().csr.read(CSR_VTYPE).unwrap(),
        u64::from(e16_m2_ta_ma)
    );

    // 4: x0, x0 with mismatched VLMAX -> vill=1, vl=0
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);

    // 5: avl > VLMAX -> VLMAX=16
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[11], 16);

    // 6: rs1=x0, rd!=x0 -> VLMAX=4
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[12], 4);

    // 7: vsetivli uimm=3 -> 3
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[13], 3);

    // 8: vsetivli uimm=31 > 4 -> 4
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[14], 4);

    // 9: vsetivli x0, 0 -> vl=0
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[0], 0);
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);

    // 10: vsetvl x15, x3, x4 -> 9
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[15], 9);

    // 11: vsetvl x0, x0, x5 -> keep vl=9
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 9);
    assert_eq!(
        core.state().csr.read(CSR_VTYPE).unwrap(),
        u64::from(e16_m2_ta_ma)
    );

    // 12: vsetvl x16, x0, x6 -> VLMAX=8
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[16], 8);

    // 13: vsetvl with vill bit set in rs2 -> vill=1, vl=0
    assert!(matches!(
        core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
}

#[test]
fn vtype_legality_fractional_lmul_reserved_and_upper_bits_matrix() {
    let mut program = Vec::new();
    let mut expected_legal = Vec::new();

    // Exhaustive vsew (0..8) x vlmul (0..8) via vsetvli x10, x1, vtypei.
    for vsew in 0..8u32 {
        for vlmul in 0..8u32 {
            let vtypei = vtype_bits(false, false, vsew, vlmul);
            program.push(enc_vsetvli(10, 1, vtypei));
            let legal = matches!(
                (vsew, vlmul),
                (0, 0..=3 | 5..=7) | (1, 0..=3 | 6..=7) | (2, 0..=3 | 7) | (3, 0..=3)
            );
            expected_legal.push((u64::from(vtypei), legal));
        }
    }

    // Upper bits non-zero in vsetvli (bits 10:8), vsetivli (bits 9:8), and vsetvl (bits 63:8).
    let upper_vsetvli = 1u32 << 8;
    program.push(enc_vsetvli(10, 1, upper_vsetvli));
    expected_legal.push((u64::from(upper_vsetvli), false));

    let upper_vsetivli = 1u32 << 9;
    program.push(enc_vsetivli(10, 1, upper_vsetivli));
    expected_legal.push((u64::from(upper_vsetivli), false));

    program.push(enc_vsetvl(10, 1, 2)); // x2 = 1 << 8
    expected_legal.push((1u64 << 8, false));

    // Also verify unclaimed OP-V OPCFG encoding (bits[31:25] = 0b1000001) traps IllegalInstruction.
    let reserved_opcfg = (0b1000001u32 << 25) | (0b111 << 12) | (10 << 7) | 0x57;
    program.push(reserved_opcfg);

    let mut core = core_with_code(&program, IsaProfile::Rv64imafdc, vec![rvv_extension_128()]);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    core.state_mut().regs[1] = 1;
    core.state_mut().regs[2] = 1u64 << 8;

    for (idx, &(vtype_val, legal)) in expected_legal.iter().enumerate() {
        core.state_mut().regs[10] = 0x99;
        // Pre-populate vstart to ensure even illegal vtype clears vstart = 0.
        core.state_mut().csr.write(CSR_VSTART, 5).unwrap();
        let step = core.step_transition(true);
        assert!(
            matches!(step.outcome, StepOutcome::InstructionRetired(_)),
            "case {idx} (vtype={vtype_val:#x}) must retire"
        );
        assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 0);
        if legal {
            assert_eq!(core.state().regs[10], 1);
            assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 1);
            assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), vtype_val);
        } else {
            assert_eq!(
                core.state().regs[10],
                0,
                "illegal vtype {vtype_val:#x} must write rd = 0"
            );
            assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
            assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
        }
    }

    let trap_step = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = trap_step.outcome else {
        panic!("reserved OP-V OPCFG encoding must trap IllegalInstruction");
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::IllegalInstruction)
    );
    assert_eq!(trap.mtval, u64::from(reserved_opcfg));
}

#[test]
fn atomic_reset_across_core_machine_and_ndmreset() {
    let e8_m1 = vtype_bits(false, false, 0, 0);
    let enable_vs = enc_csr(0b101, 0, machine::MSTATUS, 1); // temporary setup replaced via rs1 below
    let _ = enable_vs;

    // 1. RiscvCore::reset atomically resets RVV state & mstatus.VS.
    let vsetivli = enc_vsetivli(10, 6, e8_m1);
    let wr_vcsr = enc_csr(0b101, 0, CSR_VCSR, 5);
    let wr_vstart = enc_csr(0b101, 0, CSR_VSTART, 3);
    let mut core = core_with_code(
        &[vsetivli, wr_vcsr, wr_vstart],
        IsaProfile::Rv64imafdc,
        vec![rvv_extension(256).unwrap()],
    );
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    for _ in 0..3 {
        assert!(matches!(
            core.step_transition(true).outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 6);
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), u64::from(e8_m1));
    assert_eq!(core.state().csr.read(CSR_VCSR).unwrap(), 5);
    assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 3);
    assert_eq!(core.state().csr.read(CSR_VLENB).unwrap(), 32);

    core.reset(0, 0);
    assert_eq!(core.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
    assert_eq!(core.state().csr.read(CSR_VL).unwrap(), 0);
    assert_eq!(core.state().csr.read(CSR_VSTART).unwrap(), 0);
    assert_eq!(core.state().csr.read(CSR_VCSR).unwrap(), 0);
    assert_eq!(core.state().csr.read(CSR_VLENB).unwrap(), 32);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_OFF
    );

    // 2. Machine::fresh_reset atomically resets RVV state & mstatus.VS.
    // Code: li/addi x1, x0, 0x200 (mstatus.VS_INITIAL = 1 << 9 = 512); csrrs x0, mstatus, x1; vsetivli x10, 7, e8_m1; csrrwi x0, vcsr, 6; csrrwi x0, vstart, 2
    let prog = [
        enc_addi(1, 0, 512),
        enc_csr(0b010, 0, machine::MSTATUS, 1),
        enc_vsetivli(10, 7, e8_m1),
        enc_csr(0b101, 0, CSR_VCSR, 6),
        enc_csr(0b101, 0, CSR_VSTART, 2),
        enc_addi(0, 0, 0),
    ];
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![rvv_extension(256).unwrap()];
    let mut bytes = vec![0u8; 0x1000];
    for (i, &w) in prog.iter().enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &bytes).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    for _ in 0..5 {
        let _ = machine.step(false).unwrap();
    }
    {
        let view = machine.inspect().unwrap();
        assert_eq!(view.hart.csr.read(CSR_VL).unwrap(), 7);
        assert_eq!(view.hart.csr.read(CSR_VTYPE).unwrap(), u64::from(e8_m1));
        assert_eq!(view.hart.csr.read(CSR_VCSR).unwrap(), 6);
        assert_eq!(view.hart.csr.read(CSR_VSTART).unwrap(), 2);
        assert_eq!(
            view.hart.csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_DIRTY
        );
    }

    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.fresh_reset().unwrap();
    {
        let view = machine.inspect().unwrap();
        assert_eq!(view.hart.csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
        assert_eq!(view.hart.csr.read(CSR_VL).unwrap(), 0);
        assert_eq!(view.hart.csr.read(CSR_VSTART).unwrap(), 0);
        assert_eq!(view.hart.csr.read(CSR_VCSR).unwrap(), 0);
        assert_eq!(view.hart.csr.read(CSR_VLENB).unwrap(), 32);
        assert_eq!(
            view.hart.csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_OFF
        );
    }

    // 3. DM ndmreset rising edge via RiscVSimulator atomically resets RVV state & mstatus.VS.
    let mut sim = RiscVSimulator::new_with_extensions(
        0x4000,
        IsaProfile::Rv64imafdc,
        vec![rvv_extension(256).unwrap()],
    )
    .unwrap();
    let elf_bytes = common::public_elf::elf_with_code(&prog, 0, false, false, 0x8000_0000);
    sim.load_elf(&elf_bytes).unwrap();
    for _ in 0..5 {
        sim.step().unwrap();
    }
    assert_eq!(sim.state().csr.read(CSR_VL).unwrap(), 7);
    assert_eq!(sim.state().csr.read(CSR_VCSR).unwrap(), 6);
    assert_eq!(sim.state().csr.read(CSR_VSTART).unwrap(), 2);

    // dmactive=1 | ndmreset=1 -> rising edge resets hart/platform state.
    sim.dmi_write(0x10, 0x3).unwrap();
    sim.dmi_write(0x10, 0x1).unwrap();
    assert_eq!(sim.state().csr.read(CSR_VTYPE).unwrap(), VTYPE_VILL);
    assert_eq!(sim.state().csr.read(CSR_VL).unwrap(), 0);
    assert_eq!(sim.state().csr.read(CSR_VSTART).unwrap(), 0);
    assert_eq!(sim.state().csr.read(CSR_VCSR).unwrap(), 0);
    assert_eq!(sim.state().csr.read(CSR_VLENB).unwrap(), 32);
    assert_eq!(
        sim.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_OFF
    );
}
