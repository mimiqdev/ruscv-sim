//! Regression tests verifying extension state decoupling from `CsrFile` onto `RiscvCore` (W2-6).

use super::*;
use crate::csr::{mstatus, supervisor, CsrError, CsrSideEffects};
use crate::ext::{
    rvv_extension_128, CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange,
    CsrWriteOutcome, ExtensionClass, ExtensionDescriptor, ExtensionId, ExtensionState,
    ExtensionStatus, IsaExtension, TransactionBudget,
};
use crate::isa::IsaProfile;
use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};

const CSR_CTRL: u16 = 0x801;
const CSR_READ_MUTATE: u16 = 0x802;
const CSR_RO_INFO: u16 = 0xCC0;
const FAIL_WRITE_SENTINEL: u64 = 0xDEAD;

const fn enc_csr(funct3: u32, rd: u32, csr: u16, rs1_or_zimm: u32) -> u32 {
    ((csr as u32) << 20) | (rs1_or_zimm << 15) | (funct3 << 12) | (rd << 7) | 0x73
}

const fn enc_vsetivli(rd: u32, uimm: u32, vtypei: u32) -> u32 {
    (0b11 << 30)
        | ((vtypei & 0x3FF) << 20)
        | ((uimm & 0x1F) << 15)
        | (0b111 << 12)
        | (rd << 7)
        | 0x57
}

#[derive(Debug, Clone)]
struct CountingExtState {
    clone_count: Arc<AtomicUsize>,
    ctrl: u64,
    read_side_effects: u64,
    xs: ExtensionStatus,
    last_write_ctx: Option<(PrivilegeMode, bool)>,
}

impl ExtensionState for CountingExtState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        self.clone_count.fetch_add(1, Ordering::SeqCst);
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn xs_status(&self) -> ExtensionStatus {
        self.xs
    }
}

#[derive(Debug)]
struct CountingExt {
    desc: ExtensionDescriptor,
    clone_count: Arc<AtomicUsize>,
}

impl CountingExt {
    fn new(clone_count: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("w2_6_counting", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![],
                csrs: vec![
                    CsrRange::single(CSR_CTRL),
                    CsrRange::single(CSR_READ_MUTATE),
                    CsrRange::single(CSR_RO_INFO),
                ],
                has_state: true,
                context_status: ContextStatusClass::UserCustomXs,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
            clone_count,
        })
    }
}

impl IsaExtension for CountingExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(CountingExtState {
            clone_count: self.clone_count.clone(),
            ctrl: 11,
            read_side_effects: 0,
            xs: ExtensionStatus::Initial,
            last_write_ctx: None,
        })
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        let st = state.as_any().downcast_ref::<CountingExtState>().unwrap();
        match addr {
            CSR_CTRL => Ok(st.ctrl),
            CSR_READ_MUTATE => Ok(st.read_side_effects),
            CSR_RO_INFO => Ok(0xCAFE),
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }

    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        let st = state
            .as_any_mut()
            .downcast_mut::<CountingExtState>()
            .unwrap();
        match addr {
            CSR_CTRL => Ok(st.ctrl),
            CSR_READ_MUTATE => {
                st.read_side_effects += 1;
                Ok(st.read_side_effects)
            }
            CSR_RO_INFO => Ok(0xCAFE),
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }

    fn write_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        value: u64,
        ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, CsrError> {
        let st = state
            .as_any_mut()
            .downcast_mut::<CountingExtState>()
            .unwrap();
        st.last_write_ctx = Some((ctx.privilege, ctx.is_debug_abstract));
        match addr {
            CSR_CTRL => {
                // Mutate first, then fail on sentinel to prove Hart atomic rollback.
                st.ctrl = value;
                if value == FAIL_WRITE_SENTINEL {
                    return Err(CsrError::InvalidAddress(addr));
                }
                st.xs = ExtensionStatus::from_bits(value);
                Ok(CsrWriteOutcome {
                    new_value: st.ctrl,
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                })
            }
            CSR_READ_MUTATE => {
                st.read_side_effects += 100;
                if (value & 0xFFFF) == FAIL_WRITE_SENTINEL {
                    return Err(CsrError::InvalidAddress(addr));
                }
                Ok(CsrWriteOutcome {
                    new_value: st.read_side_effects,
                    side_effects: CsrSideEffects::default(),
                })
            }
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }
}

fn setup_base_program(
    clone_count: Arc<AtomicUsize>,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>, usize) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let program: &[u32] = &[
        0x3403_d0f3, // csrrwi x1, mscratch, 7
        0x0070_0093, // addi x1, x0, 7
        0x3000_a173, // csrrs x2, mstatus, x1
        0x1401_5073, // csrrwi x0, sscratch, 2
        0x1800_91f3, // csrrw x3, satp, x1
        0x1005_322f, // lr.d x4, (x10)
        0x1845_32af, // sc.d x5, x4, (x10)
        0x0015_332f, // amoadd.d x6, x1, (x10)
        0x0085_3087, // fld f1, 8(x10)
        0x0210_8153, // fadd.d f2, f1, f1
        0x0025_3827, // fsd f2, 16(x10)
        0x0030_d3f3, // csrrwi x7, fcsr, 1
        0x0000_0073, // ecall (traps to mtvec=0x800, mret advances mepc by 4)
        0x0015_2403, // lw x8, 1(x10) (misaligned load trap)
        0xffff_ffff, // illegal instruction trap
    ];

    {
        let mut m = ram.lock().unwrap();
        for (idx, &word) in program.iter().enumerate() {
            m.write_word((idx * 4) as u64, word).unwrap();
        }
        // Trap handler at 0x800: mepc += 4 via x31, then mret.
        m.write_word(0x800, 0x3410_2ff3).unwrap(); // csrrs x31, mepc, x0
        m.write_word(0x804, 0x004f_8f93).unwrap(); // addi x31, x31, 4
        m.write_word(0x808, 0x341f_9073).unwrap(); // csrrw x0, mepc, x31
        m.write_word(0x80c, 0x3020_0073).unwrap(); // mret
        m.write_dword(0x1000, 100).unwrap();
        m.write_dword(0x1008, 1.5f64.to_bits()).unwrap();
    }

    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    core.set_extensions(
        vec![rvv_extension_128(), CountingExt::new(clone_count)],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0, 0);
    core.state_mut().csr.write(machine::MTVEC, 0x800).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut().regs[10] = 0x1000;
    // 12 non-trapping + 3 * (1 trap + 4 handler) = 27 steps.
    (core, ram, 27)
}

#[test]
fn base_csr_amo_fp_and_traps_perform_zero_extension_state_clones() {
    for observe in [false, true] {
        let clone_count = Arc::new(AtomicUsize::new(0));
        let (mut core, ram, total_steps) = setup_base_program(clone_count.clone());

        // Even direct CoreState::clone() must never clone extension states.
        let _ = core.state().clone();
        assert_eq!(
            clone_count.load(Ordering::SeqCst),
            0,
            "CoreState::clone() must copy zero extension states (observe={observe})"
        );

        for step in 0..total_steps {
            let outcome = if observe {
                core.step_transition(true).outcome
            } else {
                core.step_outcome()
            };
            assert!(
                !matches!(outcome, StepOutcome::SimulatorFailure(_)),
                "step {step} failed unexpectedly: {outcome:?}"
            );
        }

        assert_eq!(
            clone_count.load(Ordering::SeqCst),
            0,
            "base CSR, AMO, FP, and trap steps must perform ZERO ExtensionState::clone_box() calls (observe={observe})"
        );
        assert_eq!(core.state().pc, 15 * 4);
        assert_eq!(core.state().regs[5], 0); // sc.d succeeded
        assert_eq!(core.state().regs[6], 100);
        assert_eq!(ram.lock().unwrap().read_dword(0x1000).unwrap(), 107);
        assert_eq!(
            ram.lock().unwrap().read_dword(0x1010).unwrap(),
            3.0f64.to_bits()
        );
    }
}

#[test]
fn extension_csr_rw_xs_synthesis_trap_rollback_and_reset() {
    use crate::ext::rvv::{CSR_VL, CSR_VLENB, CSR_VSTART, CSR_VTYPE, VTYPE_VILL};

    let clone_count = Arc::new(AtomicUsize::new(0));
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let program: &[u32] = &[
        enc_vsetivli(10, 3, 0x00),              // 0: vsetivli x10, 3, e8, m1
        enc_csr(0b101, 0, CSR_VSTART, 2),       // 1: csrrwi x0, vstart, 2
        enc_csr(0b010, 11, CSR_VLENB, 0),       // 2: csrrs x11, vlenb, x0
        enc_csr(0b101, 12, CSR_CTRL, 3),        // 3: csrrwi x12, CSR_CTRL, 3 (XS=Dirty)
        enc_csr(0b001, 13, CSR_CTRL, 1), // 4: csrrw x13, CSR_CTRL, x1 (x1=0xDEAD -> fail + rollback!)
        enc_csr(0b010, 14, CSR_READ_MUTATE, 2), // 5: csrrs x14, CSR_READ_MUTATE, x2 (x2=0xDEAD -> read mutates, write fails -> rollback both!)
        enc_csr(0b101, 15, CSR_RO_INFO, 1),     // 6: csrrwi x15, CSR_RO_INFO, 1 (RO trap)
    ];

    {
        let mut m = ram.lock().unwrap();
        for (idx, &word) in program.iter().enumerate() {
            m.write_word((idx * 4) as u64, word).unwrap();
        }
    }

    let mut core = RiscvCore::new(ram.clone(), ram);
    core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    core.set_extensions(
        vec![rvv_extension_128(), CountingExt::new(clone_count)],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0, 0);
    core.state_mut().csr.write(machine::MTVEC, 0x800).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut().regs[1] = FAIL_WRITE_SENTINEL;
    core.state_mut().regs[2] = FAIL_WRITE_SENTINEL;
    core.state_mut().regs[13] = 0xAA55;
    core.state_mut().regs[14] = 0xBB66;
    core.state_mut().regs[15] = 0xCC77;

    // Initial XS = Initial, SD = 0.
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
    assert_eq!(core.read_csr(CSR_CTRL).unwrap(), 11);
    assert_eq!(core.read_csr(CSR_RO_INFO).unwrap(), 0xCAFE);

    // 0..=2: RVV vsetivli + vstart + vlenb.
    for _ in 0..3 {
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(core.state().regs[10], 3);
    assert_eq!(core.state().regs[11], 16);
    assert_eq!(core.read_csr(CSR_VL).unwrap(), 3);
    assert_eq!(core.read_csr(CSR_VSTART).unwrap(), 2);
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );

    // 3: CSRRWI x12, CSR_CTRL, 3 -> XS=Dirty, SD=1 in both mstatus and sstatus.
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[12], 11);
    assert_eq!(core.read_csr(CSR_CTRL).unwrap(), 3);
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );

    // Clear VS to Clean and attempt to overwrite XS/SD via mstatus/sstatus: XS=Dirty must keep SD=1!
    let cur = core.read_csr(machine::MSTATUS).unwrap();
    core.write_csr(
        machine::MSTATUS,
        (cur & !mstatus::VS & !mstatus::XS & !mstatus::SD) | mstatus::VS_CLEAN,
    )
    .unwrap();
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    core.write_csr(supervisor::SSTATUS, 0).unwrap();
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );

    // 4: Failing CSRRW x13, CSR_CTRL, x1 traps and rolls back st.ctrl back to 3, x13 untouched.
    let trap1 = core.step_outcome();
    assert!(matches!(
        trap1,
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr(CSR_CTRL).unwrap(), 3);
    assert_eq!(core.state().regs[13], 0xAA55);

    // 5: Failing CSRRS x14, CSR_READ_MUTATE, x2 traps and rolls back read_side_effects back to 0!
    core.state_mut().pc = 5 * 4;
    core.state_mut().privilege = PrivilegeMode::Machine;
    let trap2 = core.step_outcome();
    assert!(matches!(
        trap2,
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr(CSR_READ_MUTATE).unwrap(), 0);
    assert_eq!(core.state().regs[14], 0xBB66);

    // 6: RO extension CSR write traps cleanly.
    core.state_mut().pc = 6 * 4;
    core.state_mut().privilege = PrivilegeMode::Machine;
    let trap3 = core.step_outcome();
    assert!(matches!(
        trap3,
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(core.state().regs[15], 0xCC77);

    // Reset restores both RVV and custom extension state + mstatus.VS/XS/SD.
    core.reset(0, 0);
    assert_eq!(core.read_csr(CSR_VTYPE).unwrap(), VTYPE_VILL);
    assert_eq!(core.read_csr(CSR_VL).unwrap(), 0);
    assert_eq!(core.read_csr(CSR_VSTART).unwrap(), 0);
    assert_eq!(core.read_csr(CSR_CTRL).unwrap(), 11);
    assert_eq!(core.read_csr(CSR_READ_MUTATE).unwrap(), 0);
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::VS | mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
}

#[test]
fn csr_helpers_use_live_privilege_non_debug_ctx_resync_xs_and_support_fp_csrs() {
    let clones = Arc::new(AtomicUsize::new(0));
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    // 0: csrr x10, mstatus
    mem.lock()
        .unwrap()
        .write_word(0, enc_csr(0b010, 10, machine::MSTATUS, 0))
        .unwrap();
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_isa_profile(IsaProfile::Rv64imafd).unwrap();
    core.set_extensions(vec![CountingExt::new(clones)], CompositionRoute::Bounded)
        .expect("install custom XS extension");
    core.reset(0, 0);

    // P2-1: Architectural FP CSRs (`fflags`, `frm`, `fcsr`) work via `read_csr*`/`write_csr*`,
    // enforcing `mstatus.FS != Off` on non-debug `write_csr` and dirtying `FS` on write.
    assert_eq!(
        core.write_csr(0x002, 0b011),
        Err(CsrError::FpStateDisabled(0x002))
    );
    core.write_csr(machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core.write_csr(0x002, 0b011).unwrap();
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::FS | mstatus::SD),
        mstatus::FS_DIRTY | mstatus::SD
    );
    assert_eq!(core.read_csr(0x002).unwrap(), 0b011);
    assert_eq!(core.read_csr_as_machine(0x003).unwrap(), 0b011 << 5);
    core.write_csr_as_machine(0x001, 0b1_0101).unwrap();
    assert_eq!(core.read_csr(0x001).unwrap(), 0b1_0101);

    // P1-1: Mutating `CoreState::privilege` without stepping must immediately enforce
    // U-mode privilege checks in `read_csr`/`write_csr` AND pass `is_debug_abstract == false`
    // with `PrivilegeMode::User` to extension `write_csr`.
    core.state_mut().privilege = PrivilegeMode::User;
    assert_eq!(
        core.read_csr(machine::MSTATUS),
        Err(CsrError::PrivilegeViolation(machine::MSTATUS))
    );
    assert_eq!(
        core.write_csr(machine::MSCRATCH, 1),
        Err(CsrError::PrivilegeViolation(machine::MSCRATCH))
    );
    core.write_csr(CSR_CTRL, 2).unwrap();
    let st = core
        .ext_state(0)
        .as_any()
        .downcast_ref::<CountingExtState>()
        .unwrap();
    assert_eq!(st.last_write_ctx, Some((PrivilegeMode::User, false)));
    core.write_csr_as_machine(CSR_CTRL, 1).unwrap();
    let st = core
        .ext_state(0)
        .as_any()
        .downcast_ref::<CountingExtState>()
        .unwrap();
    assert_eq!(st.last_write_ctx, Some((PrivilegeMode::Machine, true)));

    // P1-2: Restoring an earlier `CoreState` snapshot (`XS = Initial`) while extension state
    // has since transitioned to `Dirty` must resync `mstatus.XS`/`SD` before executing a turn.
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.write_csr(machine::MSTATUS, 0).unwrap();
    let snap = core.state().clone();
    assert_eq!(
        snap.csr.read_as_machine(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
    core.write_csr(CSR_CTRL, 3).unwrap();
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    *core.state_mut() = snap;
    // P2-3: Even before stepping a turn, `read_csr(MSTATUS/SSTATUS)` overlays live XS/SD.
    assert_eq!(
        core.read_csr(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.state().regs[10] & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
}
