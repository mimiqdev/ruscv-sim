use super::*;
use crate::core::fast::FastRamSlice;
use crate::csr::{machine, mhpmevent, mstatus, stateen, supervisor, LCOFI_BIT};
use crate::ext::{
    CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange, CsrWriteOutcome,
    EncodingClaim, ExtensionClass, ExtensionConfigError, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, ExtensionState,
    ExtensionStatus, IsaExtension, TransactionBudget,
};
use crate::isa::IsaProfile;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::any::Any;
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x20_0000;
const PROG_PA: u64 = 0x8000_1000;

fn nop() -> u32 {
    0x0000_0013
}

fn fence() -> u32 {
    0x0FF0_000F
}

fn fence_tso() -> u32 {
    0x8330_000F
}

fn pause_hint() -> u32 {
    0x0100_000F
}

fn wfi() -> u32 {
    0x1050_0073
}

fn jal(rd: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3ff;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xff;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (u32::from(rd) << 7) | 0x6f
}

fn new_test_core(isa: IsaProfile) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let dyn_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = mem.clone();
    let mut core = RiscvCore::new(dyn_mem.clone(), dyn_mem);
    core.set_isa_profile(isa).unwrap();
    core.reset(PROG_PA, RAM_BASE);
    (core, mem)
}

#[derive(Debug, Clone)]
struct LiveDummyState {
    tag: u64,
}

impl ExtensionState for LiveDummyState {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }

    fn xs_status(&self) -> ExtensionStatus {
        if self.tag == 0 {
            ExtensionStatus::Initial
        } else {
            ExtensionStatus::Dirty
        }
    }
}

#[derive(Debug)]
struct StdCsrClaimExt {
    desc: ExtensionDescriptor,
}

impl IsaExtension for StdCsrClaimExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(LiveDummyState { tag: 0 })
    }

    fn execute(
        &self,
        _instr: ExtensionInstruction,
        _host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        Err(ExtensionExecError::illegal_instruction())
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        _addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        let st = state.as_any().downcast_ref::<LiveDummyState>().unwrap();
        Ok(st.tag)
    }

    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        self.inspect_csr(state, addr, ctx)
    }

    fn write_csr(
        &self,
        state: &mut dyn ExtensionState,
        _addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
        let st = state.as_any_mut().downcast_mut::<LiveDummyState>().unwrap();
        st.tag = value;
        Ok(CsrWriteOutcome {
            new_value: value,
            side_effects: crate::csr::CsrSideEffects::default(),
        })
    }
}

#[test]
fn in_place_enable_validates_csr_ownership_without_resetting_live_ext_states() {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let dyn_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = mem;

    // 1. Live custom extension state survives enabling ssstateen + sscofpmf in-place.
    let custom_ext = Arc::new(StdCsrClaimExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.stateful", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_000B)],
            csrs: vec![CsrRange::single(0x800)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mut core = RiscvCore::new(dyn_mem.clone(), dyn_mem.clone());
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![custom_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.write_csr(0x800, 0xDEAD_BEEF).unwrap();
    assert_eq!(core.read_csr(0x800).unwrap(), 0xDEAD_BEEF);

    core.set_ssstateen(true).unwrap();
    core.set_sscofpmf(true).unwrap();
    assert_eq!(
        core.read_csr(0x800).unwrap(),
        0xDEAD_BEEF,
        "enabling ssstateen/sscofpmf in-place must preserve live ext_states"
    );

    // 2. Standard/draft extension claiming mstateen0 or scountovf is rejected on set_ssstateen/set_sscofpmf.
    let shadow_stateen = Arc::new(StdCsrClaimExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("draft.stateen", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "Smstateen".to_string(),
                spec_version: "0.9".to_string(),
                ratified: false,
                misa_bit: None,
            },
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(machine::MSTATEEN0)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mut core2 = RiscvCore::new(dyn_mem.clone(), dyn_mem.clone());
    core2
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![shadow_stateen],
            CompositionRoute::Bounded,
        )
        .unwrap();
    let err = core2.set_ssstateen(true).unwrap_err();
    assert!(matches!(
        err,
        ExtensionConfigError::BaseCsrCollision {
            addr: machine::MSTATEEN0,
            ..
        }
    ));
    assert!(!core2.ssstateen());

    let shadow_scountovf = Arc::new(StdCsrClaimExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("draft.scountovf", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "Sscofpmf".to_string(),
                spec_version: "0.9".to_string(),
                ratified: false,
                misa_bit: None,
            },
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(supervisor::SCOUNTOVF)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mut core3 = RiscvCore::new(dyn_mem.clone(), dyn_mem);
    core3
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![shadow_scountovf],
            CompositionRoute::Bounded,
        )
        .unwrap();
    let err = core3.set_sscofpmf(true).unwrap_err();
    assert!(matches!(
        err,
        ExtensionConfigError::BaseCsrCollision {
            addr: supervisor::SCOUNTOVF,
            ..
        }
    ));
    assert!(!core3.sscofpmf());
}

#[test]
fn fence_variants_hpm_counting_overflow_and_lcofi_priority() {
    // 1. On Rva23Scalar (with Zihintpause), only ordinary FENCE counts as EV_FENCE,
    //    not FENCE.TSO or PAUSE (matching Sail 0.17.1).
    let (mut core, mem) = new_test_core(IsaProfile::Rva23Scalar);
    core.set_sscofpmf(true).unwrap();
    {
        let mut m = mem.lock().unwrap();
        m.write_word(PROG_PA - RAM_BASE, fence()).unwrap();
        m.write_word(PROG_PA - RAM_BASE + 4, fence_tso()).unwrap();
        m.write_word(PROG_PA - RAM_BASE + 8, pause_hint()).unwrap();
        m.write_word(PROG_PA - RAM_BASE + 12, nop()).unwrap();
    }
    core.write_csr(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    core.write_csr(machine::MHPMCOUNTER3, u64::MAX).unwrap();
    core.write_csr(machine::MIE, LCOFI_BIT).unwrap();
    core.write_csr(machine::MTVEC, 0x8000_2000).unwrap();
    let mstatus_mie = core.read_csr(machine::MSTATUS).unwrap() | mstatus::MIE;
    core.write_csr(machine::MSTATUS, mstatus_mie).unwrap();

    // First instruction (FENCE) retires and overflows mhpmcounter3 -> OF=1, mip.LCOFIP=1.
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MHPMCOUNTER3).unwrap(), 0);
    assert_ne!(
        core.read_csr(machine::MHPMEVENT3).unwrap() & mhpmevent::OF,
        0
    );
    assert_ne!(core.read_csr(machine::MIP).unwrap() & LCOFI_BIT, 0);

    // Next step takes LCOFI at PROG_PA + 4!
    let trap = core.step_outcome();
    assert!(matches!(
        trap,
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Interrupt(InterruptCause::LocalCounterOverflow),
            faulting_pc,
            vector_pc: 0x8000_2000,
            ..
        }) if faulting_pc == PROG_PA + 4
    ));
    assert_eq!(
        core.read_csr(machine::MCAUSE).unwrap(),
        InterruptCause::LocalCounterOverflow.code()
    );

    // Clear LCOFIP, reset pc to PROG_PA + 4 (fence.tso) and PROG_PA + 8 (pause).
    core.write_csr(machine::MIP, 0).unwrap();
    core.state_mut().pc = PROG_PA + 4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.read_csr(machine::MHPMCOUNTER3).unwrap(),
        0,
        "FENCE.TSO must not increment EV_FENCE"
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.read_csr(machine::MHPMCOUNTER3).unwrap(),
        0,
        "PAUSE under Rva23Scalar (Zihintpause) must not increment EV_FENCE"
    );

    // 2. Interrupt priority: MEI > MSI > MTI > SEI > SSI > STI > LCOFI in M-mode,
    //    and SEI > SSI > STI > LCOFI in S-mode.
    let (mut prio_core, _) = new_test_core(IsaProfile::Rv64imafdc);
    prio_core.set_sscofpmf(true).unwrap();
    let all_int = (1 << 11) | (1 << 3) | (1 << 7) | (1 << 9) | (1 << 1) | (1 << 5) | LCOFI_BIT;
    prio_core.write_csr(machine::MIE, all_int).unwrap();
    prio_core
        .write_csr(machine::MIP, (1 << 5) | LCOFI_BIT)
        .unwrap();
    let mstatus_mie = prio_core.read_csr(machine::MSTATUS).unwrap() | mstatus::MIE;
    prio_core.write_csr(machine::MSTATUS, mstatus_mie).unwrap();
    assert_eq!(
        prio_core.accepted_interrupt(),
        Some(InterruptCause::SupervisorTimer),
        "STI must outrank LCOFI in M-mode"
    );
    prio_core.write_csr(machine::MIP, LCOFI_BIT).unwrap();
    assert_eq!(
        prio_core.accepted_interrupt(),
        Some(InterruptCause::LocalCounterOverflow)
    );

    // Delegated S-mode priority.
    prio_core
        .write_csr(machine::MIDELEG, (1 << 9) | (1 << 5) | (1 << 1) | LCOFI_BIT)
        .unwrap();
    prio_core.state_mut().privilege = PrivilegeMode::Supervisor;
    prio_core.sync_csr_extension_metadata();
    let sstatus_sie = prio_core.read_csr(supervisor::SSTATUS).unwrap() | mstatus::SIE;
    prio_core
        .write_csr(supervisor::SSTATUS, sstatus_sie)
        .unwrap();
    prio_core
        .state_mut()
        .csr
        .write_as_machine(machine::MIP, (1 << 5) | LCOFI_BIT)
        .unwrap();
    assert_eq!(
        prio_core.accepted_interrupt(),
        Some(InterruptCause::SupervisorTimer),
        "STI must outrank LCOFI in S-mode"
    );
    prio_core
        .state_mut()
        .csr
        .write_as_machine(machine::MIP, LCOFI_BIT)
        .unwrap();
    assert_eq!(
        prio_core.accepted_interrupt(),
        Some(InterruptCause::LocalCounterOverflow)
    );

    // 3. WFI wakes on LCOFIP & LCOFIE even while globally masked.
    let (mut wfi_core, wfi_mem) = new_test_core(IsaProfile::Rv64imafdc);
    wfi_core.set_sscofpmf(true).unwrap();
    wfi_mem
        .lock()
        .unwrap()
        .write_word(PROG_PA - RAM_BASE, wfi())
        .unwrap();
    assert!(matches!(
        wfi_core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(wfi_core.step_outcome(), StepOutcome::Waiting);
    wfi_core.write_csr(machine::MIE, LCOFI_BIT).unwrap();
    wfi_core.write_csr(machine::MIP, LCOFI_BIT).unwrap();
    assert!(matches!(
        wfi_core.step_outcome(),
        StepOutcome::InstructionRetired(_) | StepOutcome::TrapEntered(_)
    ));
}

#[test]
fn fast_batch_admits_base_inhibit_bails_on_active_event_fence_and_matches_single_step() {
    let setup_core = || -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
        let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
        {
            let mut mem = ram.lock().unwrap();
            for (idx, word) in [fence(), fence(), fence(), jal(0, 0)]
                .into_iter()
                .enumerate()
            {
                mem.write_word(PROG_PA - RAM_BASE + (idx as u64) * 4, word)
                    .unwrap();
            }
        }
        let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
        let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
        )));
        let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
        )));
        let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
        core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
        core.set_sscofpmf(true).unwrap();
        core.set_ram_window(RAM_BASE, RAM_SIZE);
        core.set_physical_storage_alignment(RAM_BASE, RAM_SIZE);
        core.reset(PROG_PA, 0);
        (core, ram)
    };

    // When HPM counter 3 is idle (event = 0) and mcountinhibit = 0, fast batch is allowed.
    let (mut fast_core, ram) = setup_core();
    assert!(fast_core.can_run_fast_batch());

    // M6-B: inhibiting base counters mcycle (bit 0) or minstret (bit 2) MUST admit
    // fast batches because add_retired_counters honors CY/IR and neither raises LCOFI.
    fast_core.write_csr(machine::MCOUNTINHIBIT, 1).unwrap();
    assert!(fast_core.can_run_fast_batch());
    fast_core.write_csr(machine::MCOUNTINHIBIT, 0b100).unwrap();
    assert!(fast_core.can_run_fast_batch());
    fast_core.write_csr(machine::MCOUNTINHIBIT, 0b101).unwrap();
    assert!(fast_core.can_run_fast_batch());
    fast_core.write_csr(machine::MCOUNTINHIBIT, 0).unwrap();
    assert!(fast_core.can_run_fast_batch());

    // When counter 3 watches EVENT_FENCE and is uninhibited, fast batch bails so
    // FENCE overflow + OF + LCOFIP match single-step 100%.
    fast_core
        .write_csr(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    fast_core
        .write_csr(machine::MHPMCOUNTER3, u64::MAX - 1)
        .unwrap();
    assert!(
        !fast_core.can_run_fast_batch(),
        "active uninhibited HPM counter must bail out of fast batch"
    );

    // Inhibited by MINH in M-mode: fast batch IS allowed!
    fast_core
        .write_csr(
            machine::MHPMEVENT3,
            mhpmevent::MINH | mhpmevent::EVENT_FENCE,
        )
        .unwrap();
    assert!(fast_core.can_run_fast_batch());

    // Clear MINH and verify fast-attempted runner vs single-step produce identical CSR state.
    fast_core
        .write_csr(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    let (mut ss_core, _) = setup_core();
    ss_core
        .write_csr(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    ss_core
        .write_csr(machine::MHPMCOUNTER3, u64::MAX - 1)
        .unwrap();

    for _ in 0..3 {
        if fast_core.can_run_fast_batch() {
            let guard = ram.lock().unwrap();
            let _ = guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
                let out = fast_core.run_fast_batch_on_ram(
                    FastRamSlice {
                        bytes: slice,
                        base: RAM_BASE,
                        write_gen,
                        tohost_offset: None,
                        track_writes,
                    },
                    1,
                    |off, len| rec.record(off, len),
                );
                (out, out.wrote_ram)
            });
        } else {
            let _ = fast_core.step_outcome();
        }
        let _ = ss_core.step_outcome();
    }

    assert_eq!(
        fast_core.read_csr(machine::MHPMCOUNTER3).unwrap(),
        ss_core.read_csr(machine::MHPMCOUNTER3).unwrap()
    );
    assert_eq!(fast_core.read_csr(machine::MHPMCOUNTER3).unwrap(), 1);
    assert_eq!(
        fast_core.read_csr(machine::MHPMEVENT3).unwrap(),
        ss_core.read_csr(machine::MHPMEVENT3).unwrap()
    );
    assert_ne!(
        fast_core.read_csr(machine::MHPMEVENT3).unwrap() & mhpmevent::OF,
        0
    );
    assert_eq!(
        fast_core.read_csr(machine::MIP).unwrap(),
        ss_core.read_csr(machine::MIP).unwrap()
    );
    assert_ne!(fast_core.read_csr(machine::MIP).unwrap() & LCOFI_BIT, 0);
    assert_eq!(
        fast_core.read_csr(supervisor::SCOUNTOVF).unwrap(),
        ss_core.read_csr(supervisor::SCOUNTOVF).unwrap()
    );
    let _ = stateen::SE0;
}

fn encode_csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
}

fn encode_csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
}

fn encode_csrrsi(rd: u32, csr: u16, uimm: u32) -> u32 {
    ((csr as u32) << 20) | ((uimm & 0x1F) << 15) | (0b110 << 12) | (rd << 7) | 0x73
}

fn encode_csrrci(rd: u32, csr: u16, uimm: u32) -> u32 {
    ((csr as u32) << 20) | ((uimm & 0x1F) << 15) | (0b111 << 12) | (rd << 7) | 0x73
}

#[test]
fn mcountinhibit_transition_takes_effect_after_writing_instruction() {
    let (mut core, mem) = new_test_core(IsaProfile::Rv64imafdc);
    core.set_sscofpmf(true).unwrap();

    // Sequence tests both IR (bit 2, minstret) and CY (bit 0, mcycle) across
    // csrsi/csrci and csrw (rd=x0) transitions.
    let program = [
        // 1. Stop via csrsi mcountinhibit, 5 (CY=1, IR=1): writing instruction STILL increments!
        encode_csrrsi(0, machine::MCOUNTINHIBIT, 5),
        nop(), // inhibited -> no increment
        // 2. Restart via csrci mcountinhibit, 5 (CY=0, IR=0): writing instruction stays inhibited!
        encode_csrrci(0, machine::MCOUNTINHIBIT, 5),
        nop(), // uninhibited -> increments
        // 3. Stop via csrw (rd=x0) mcountinhibit, x1 (x1 = 5): writing instruction STILL increments!
        encode_csrrw(0, machine::MCOUNTINHIBIT, 1),
        nop(), // inhibited -> no increment
        // 4. Restart via csrw (rd=x0) mcountinhibit, x0: writing instruction stays inhibited!
        encode_csrrw(0, machine::MCOUNTINHIBIT, 0),
        nop(), // uninhibited -> increments
    ];
    {
        let mut m = mem.lock().unwrap();
        for (i, &w) in program.iter().enumerate() {
            m.write_word(PROG_PA - RAM_BASE + (i as u64) * 4, w)
                .unwrap();
        }
    }
    core.state_mut().regs[1] = 5;

    // Reset counters to 0 before step 0.
    core.write_csr(machine::MCYCLE, 0).unwrap();
    core.write_csr(machine::MINSTRET, 0).unwrap();

    // 1a. csrsi mcountinhibit, 5: pre-inhibit=0 -> increments to (1, 1).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);

    // 1b. nop while inhibited -> stays (1, 1).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);

    // Reset counters to 0, then 2a. csrci mcountinhibit, 5: pre-inhibit=5 -> stays (0, 0).
    core.write_csr(machine::MCYCLE, 0).unwrap();
    core.write_csr(machine::MINSTRET, 0).unwrap();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 0);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 0);

    // 2b. nop after restart -> increments to (1, 1).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);

    // Reset counters to 0, then 3a. csrw x0, mcountinhibit, x1: pre-inhibit=0 -> increments to (1, 1).
    core.write_csr(machine::MCYCLE, 0).unwrap();
    core.write_csr(machine::MINSTRET, 0).unwrap();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);

    // 3b. nop while inhibited -> stays (1, 1).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);

    // Reset counters to 0, then 4a. csrw x0, mcountinhibit, x0: pre-inhibit=5 -> stays (0, 0).
    core.write_csr(machine::MCYCLE, 0).unwrap();
    core.write_csr(machine::MINSTRET, 0).unwrap();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 0);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 0);

    // 4b. nop after restart -> increments to (1, 1).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr(machine::MINSTRET).unwrap(), 1);
    assert_eq!(core.read_csr(machine::MCYCLE).unwrap(), 1);
}

#[derive(Debug)]
struct TrackedCustomExt {
    desc: ExtensionDescriptor,
    csr_callbacks: Arc<std::sync::atomic::AtomicUsize>,
    exec_callbacks: Arc<std::sync::atomic::AtomicUsize>,
}

impl IsaExtension for TrackedCustomExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }
    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(LiveDummyState { tag: 0xDEAD_BEEF })
    }
    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        _addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        Ok(state.as_any().downcast_ref::<LiveDummyState>().unwrap().tag)
    }
    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        _addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        self.csr_callbacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(state.as_any().downcast_ref::<LiveDummyState>().unwrap().tag)
    }
    fn write_csr(
        &self,
        state: &mut dyn ExtensionState,
        _addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
        self.csr_callbacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state
            .as_any_mut()
            .downcast_mut::<LiveDummyState>()
            .unwrap()
            .tag = value;
        Ok(CsrWriteOutcome {
            new_value: value,
            side_effects: crate::csr::CsrSideEffects::default(),
        })
    }
    fn execute(
        &self,
        _instr: crate::ext::ExtensionInstruction,
        host: &mut dyn crate::ext::ExtensionHost,
    ) -> Result<crate::ext::ExtensionExecOutcome, crate::ext::ExtensionExecError> {
        self.exec_callbacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let s = host
            .state_mut()
            .as_any_mut()
            .downcast_mut::<LiveDummyState>()
            .unwrap();
        s.tag = s.tag.wrapping_add(1);
        let next_tag = s.tag;
        host.write_gpr(10, next_tag);
        Ok(crate::ext::ExtensionExecOutcome::default())
    }
}

#[test]
fn mstateen0_c_gates_custom_extension_csrs_and_instructions() {
    use crate::csr::CsrError;
    use crate::ext::EncodingClaim;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CUSTOM_CSR: u16 = 0x800; // unprivileged custom RW CSR
    const CUSTOM_INSTR: u32 = 0x0000_000B; // custom-0 opcode 0x0B

    let csr_hits = Arc::new(AtomicUsize::new(0));
    let exec_hits = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(TrackedCustomExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.stateen", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0xFFFF_FFFF, CUSTOM_INSTR)],
            csrs: vec![CsrRange::single(CUSTOM_CSR)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
        csr_callbacks: csr_hits.clone(),
        exec_callbacks: exec_hits.clone(),
    });

    let (mut core, mem) = new_test_core(IsaProfile::Rv64imafdc);
    core.compose_isa(IsaProfile::Rv64imafdc, vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.set_ssstateen(true).unwrap();

    // Place `csrw 0x800, x1` at PROG_PA and `CUSTOM_INSTR` at PROG_PA + 4.
    {
        let mut m = mem.lock().unwrap();
        m.write_word(PROG_PA - RAM_BASE, encode_csrrw(0, CUSTOM_CSR, 1))
            .unwrap();
        m.write_word(PROG_PA - RAM_BASE + 4, CUSTOM_INSTR).unwrap();
    }
    core.write_csr(machine::MTVEC, 0x8000_2000).unwrap();
    core.state_mut().regs[1] = 0x1234;

    // 1. With mstateen0 = 0 (C = 0), U-mode and S-mode BOTH trap with IllegalInstruction,
    //    leaving state untouched and invoking ZERO callbacks.
    for priv_mode in [PrivilegeMode::User, PrivilegeMode::Supervisor] {
        // Custom CSR write via guest instruction
        core.state_mut().privilege = priv_mode;
        core.state_mut().pc = PROG_PA;
        core.sync_csr_extension_metadata();
        let out = core.step_outcome();
        assert!(matches!(
            out,
            StepOutcome::TrapEntered(TrapEntered {
                cause: Trap::Exception(ExceptionCause::IllegalInstruction),
                ..
            })
        ));
        assert_eq!(csr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0xDEAD_BEEF);

        // Custom instruction via guest execution
        core.state_mut().privilege = priv_mode;
        core.state_mut().pc = PROG_PA + 4;
        core.sync_csr_extension_metadata();
        let out = core.step_outcome();
        assert!(matches!(
            out,
            StepOutcome::TrapEntered(TrapEntered {
                cause: Trap::Exception(ExceptionCause::IllegalInstruction),
                ..
            })
        ));
        assert_eq!(exec_hits.load(Ordering::SeqCst), 0);
        assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0xDEAD_BEEF);

        // Direct Rust API read_csr/write_csr must also enforce the gate.
        core.state_mut().privilege = priv_mode;
        core.sync_csr_extension_metadata();
        assert_eq!(
            core.read_csr(CUSTOM_CSR),
            Err(CsrError::PrivilegeViolation(CUSTOM_CSR))
        );
        assert_eq!(
            core.write_csr(CUSTOM_CSR, 0x9999),
            Err(CsrError::PrivilegeViolation(CUSTOM_CSR))
        );
    }

    // 2. M-mode always succeeds even with mstateen0.C == 0.
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().pc = PROG_PA;
    core.sync_csr_extension_metadata();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(csr_hits.load(Ordering::SeqCst), 1);
    assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0x1234);

    // 3. Enable mstateen0.C = 1 (and SE0 = 1), keep sstateen0.C = 0:
    //    S-mode succeeds, U-mode STILL traps!
    core.write_csr(machine::MSTATEEN0, stateen::SE0 | stateen::C)
        .unwrap();
    assert_eq!(
        core.read_csr(machine::MSTATEEN0).unwrap(),
        stateen::SE0 | stateen::C
    );
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().regs[1] = 0x5678;
    core.state_mut().pc = PROG_PA;
    core.sync_csr_extension_metadata();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0x5678);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0x5679);

    // U-mode still blocked while sstateen0.C == 0.
    let prev_csr = csr_hits.load(Ordering::SeqCst);
    let prev_exec = exec_hits.load(Ordering::SeqCst);
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().pc = PROG_PA;
    core.sync_csr_extension_metadata();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(csr_hits.load(Ordering::SeqCst), prev_csr);
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().pc = PROG_PA + 4;
    core.sync_csr_extension_metadata();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(exec_hits.load(Ordering::SeqCst), prev_exec);

    // 4. S-mode sets sstateen0.C = 1 -> U-mode now succeeds!
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.sync_csr_extension_metadata();
    core.write_csr(supervisor::SSTATEEN0, stateen::C).unwrap();
    assert_eq!(core.read_csr(supervisor::SSTATEEN0).unwrap(), stateen::C);
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().regs[1] = 0xABCD;
    core.state_mut().pc = PROG_PA;
    core.sync_csr_extension_metadata();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0xABCD);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.read_csr_as_machine(CUSTOM_CSR).unwrap(), 0xABCE);

    // 5. Removing custom extensions sanitizes mstateen0.C / sstateen0.C back to 0.
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.sync_csr_extension_metadata();
    core.compose_isa(IsaProfile::Rv64imafdc, vec![], CompositionRoute::Bounded)
        .unwrap();
    assert_eq!(core.read_csr(machine::MSTATEEN0).unwrap(), stateen::SE0);
    assert_eq!(core.read_csr(supervisor::SSTATEEN0).unwrap(), 0);
}

#[test]
fn draft_csr_owner_accessible_when_builtin_capability_disabled() {
    let draft_mstateen0 = Arc::new(StdCsrClaimExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("draft.stateen.owner", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "Smstateen".to_string(),
                spec_version: "0.9".to_string(),
                ratified: false,
                misa_bit: None,
            },
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(machine::MSTATEEN0)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let (mut core, mem) = new_test_core(IsaProfile::Rv64imafdc);
    assert!(!core.ssstateen());
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![draft_mstateen0],
        CompositionRoute::Bounded,
    )
    .unwrap();

    // Architectural M-mode read_csr and guest CSRR dispatch cleanly to the draft owner.
    assert_eq!(core.read_csr(machine::MSTATEEN0).unwrap(), 0);
    {
        let mut m = mem.lock().unwrap();
        m.write_word(PROG_PA - RAM_BASE, encode_csrrs(10, machine::MSTATEEN0, 0))
            .unwrap();
    }
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[10], 0);

    // S-mode still gets PrivilegeViolation on the M-mode CSR address.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.sync_csr_extension_metadata();
    assert_eq!(
        core.read_csr(machine::MSTATEEN0),
        Err(crate::csr::CsrError::PrivilegeViolation(machine::MSTATEEN0))
    );
}
