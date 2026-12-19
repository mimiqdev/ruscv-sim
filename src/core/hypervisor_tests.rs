use super::*;
use crate::csr::{hstatus, hypervisor, machine, mstatus, supervisor, virtualization, MISA_H_BIT};
use crate::ext::{
    CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange, CsrWriteOutcome,
    ExtensionClass, ExtensionConfigError, ExtensionDescriptor, ExtensionExecError,
    ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction, ExtensionRegistry,
    ExtensionState, ExtensionStatus, IsaExtension, TransactionBudget,
};
use crate::isa::{IsaProfile, MaxPagingMode};
use crate::memory::SimpleMemory;
use std::any::Any;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
struct CustomDummyState {
    val: u64,
}

impl ExtensionState for CustomDummyState {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn xs_status(&self) -> ExtensionStatus {
        if self.val == 0 {
            ExtensionStatus::Initial
        } else {
            ExtensionStatus::Dirty
        }
    }

    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
}

#[derive(Debug)]
struct CustomDummyExt {
    desc: ExtensionDescriptor,
}

impl IsaExtension for CustomDummyExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(CustomDummyState { val: 77 })
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        _addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        Ok(state
            .as_any()
            .downcast_ref::<CustomDummyState>()
            .unwrap()
            .val)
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
        state
            .as_any_mut()
            .downcast_mut::<CustomDummyState>()
            .unwrap()
            .val = value;
        Ok(CsrWriteOutcome {
            new_value: value,
            side_effects: crate::csr::CsrSideEffects::default(),
        })
    }

    fn execute(
        &self,
        _instruction: ExtensionInstruction,
        _host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        Err(ExtensionExecError::illegal_instruction())
    }
}

fn new_core() -> RiscvCore {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    RiscvCore::new(mem.clone(), mem)
}

#[test]
fn set_hypervisor_preserves_live_ext_states_and_rejects_conflicting_extension() {
    let custom = Arc::new(CustomDummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("vendor.dummy", "0.1"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(0x800)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mut core = new_core();
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![custom],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.write_csr(0x800, 0xCAFE_BABE).unwrap();
    assert_eq!(core.read_csr(0x800).unwrap(), 0xCAFE_BABE);
    assert_eq!(core.read_csr(machine::MISA).unwrap() & MISA_H_BIT, 0);

    core.set_hypervisor(true).unwrap();
    assert!(core.hypervisor());
    assert_eq!(
        core.read_csr(machine::MISA).unwrap() & MISA_H_BIT,
        MISA_H_BIT
    );
    assert_eq!(
        core.extensions().unwrap().composed_misa() & MISA_H_BIT,
        MISA_H_BIT,
        "set_hypervisor(true) must update live ExtensionRegistry::composed_misa()"
    );
    assert_eq!(
        core.read_csr(0x800).unwrap(),
        0xCAFE_BABE,
        "enabling hypervisor in-place must preserve live ext_states"
    );

    core.set_hypervisor(false).unwrap();
    assert!(!core.hypervisor());
    assert_eq!(core.read_csr(machine::MISA).unwrap() & MISA_H_BIT, 0);
    assert_eq!(
        core.extensions().unwrap().composed_misa() & MISA_H_BIT,
        0,
        "set_hypervisor(false) must clear MISA_H_BIT in ExtensionRegistry::composed_misa()"
    );
    assert_eq!(
        core.read_csr(0x800).unwrap(),
        0xCAFE_BABE,
        "disabling hypervisor in-place must preserve live ext_states"
    );

    // Custom/draft extension claiming HSTATUS must be rejected when enabling hypervisor.
    let conflict = Arc::new(CustomDummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("vendor.hconflict", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "vendor.hconflict".into(),
                spec_version: "0.1".into(),
                ratified: false,
                misa_bit: None,
            },
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(hypervisor::HSTATUS)],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let reg = ExtensionRegistry::build_with_all_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        false,
        false,
        CompositionRoute::Bounded,
        vec![conflict],
    );
    assert!(matches!(
        reg,
        Err(ExtensionConfigError::CsrOutOfSpace {
            addr: hypervisor::HSTATUS,
            ..
        })
    ));
}

#[test]
fn virtualized_fast_batch_exclusion_and_interrupt_priority_in_v_mode() {
    let mut core = new_core().with_hypervisor(true).unwrap();
    core.set_ssstateen(true).unwrap();
    core.set_sscofpmf(true).unwrap();
    core.reset(0x0, 0x0);

    // In V=0 and bare V=1 (unobserved, no active IRQ), fast batch eligibility is allowed (M6-C);
    // mixed M-mode MPRV=1, MPP!=M, MPV=1 remains excluded.
    assert!(core.can_run_fast_batch());
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();
    assert!(core.can_run_fast_batch());
    assert!(!core.software_tlb_enabled());

    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut()
        .csr
        .set_mstatus(mstatus::MPRV | (1 << mstatus::MPP_SHIFT) | mstatus::MPV);
    core.sync_csr_extension_metadata();
    assert!(!core.can_run_fast_batch());

    core.state_mut().csr.set_mstatus(0);
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();

    // Priority in V=1: VSEI > VSSI > VSTI > LCOFI, HS interrupts always globally enabled in V=1.
    core.write_csr_as_machine(
        machine::MIDELEG,
        (1 << 9) | (1 << 13) | (1 << 10) | (1 << 2) | (1 << 6),
    )
    .unwrap();
    core.write_csr_as_machine(hypervisor::HIDELEG, (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
    core.write_csr_as_machine(machine::MIE, (1 << 13) | (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
    core.write_csr_as_machine(machine::MIP, 1 << 13).unwrap();
    core.write_csr_as_machine(hypervisor::HVIP, (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SIE)
        .unwrap();

    // Target privilege selects M -> HS -> VS first, then priority within that target privilege.
    // Here LCOFI is HS-targeted (mideleg=1, hideleg=0) while VSEI/VSSI/VSTI are VS-targeted
    // (mideleg=1, hideleg=1), so HS-targeted LCOFI beats VS-targeted VSEI even when vsstatus.SIE=1.
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::LocalCounterOverflow)
    );
    // Clearing LCOFI leaves only VS-targeted interrupts: VSEI beats VSSI and VSTI when vsstatus.SIE=1.
    core.write_csr_as_machine(machine::MIP, 0).unwrap();
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorExternal)
    );
    // A non-hideleg HS-targeted VSSI also beats VS-targeted VSEI.
    core.write_csr_as_machine(hypervisor::HVIP, (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
    core.write_csr_as_machine(hypervisor::HIDELEG, (1 << 10) | (1 << 6))
        .unwrap();
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorSoftware)
    );
    core.write_csr_as_machine(hypervisor::HIDELEG, (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
    // When vsstatus.SIE == 0 in VS-mode, VS interrupts are masked; HS LCOFI is still taken.
    core.write_csr_as_machine(machine::MIP, 1 << 13).unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, 0)
        .unwrap();
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::LocalCounterOverflow)
    );
    core.write_csr_as_machine(machine::MIP, 0).unwrap();
    assert_eq!(core.accepted_interrupt(), None);
    // In VU-mode, VS interrupts are always enabled regardless of vsstatus.SIE.
    core.state_mut().privilege = PrivilegeMode::User;
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorExternal)
    );
    // When V == false: hideleg-delegated virtual interrupts are not taken,
    // whereas non-hideleg virtual interrupts (hideleg == 0) ARE HS-targeted and taken!
    core.state_mut().virtualized = false;
    core.sync_csr_extension_metadata();
    assert_eq!(core.accepted_interrupt(), None);

    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.write_csr_as_machine(hypervisor::HIDELEG, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HIE, 1 << 2).unwrap();
    core.write_csr_as_machine(hypervisor::HVIP, 1 << 2).unwrap();
    core.write_csr_as_machine(machine::MSTATUS, mstatus::SIE)
        .unwrap();
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorSoftware)
    );
    core.write_csr_as_machine(machine::MSTATUS, 0).unwrap();
    assert_eq!(core.accepted_interrupt(), None);
}

#[test]
fn trap_handler_routes_m_hs_vs_traps_and_sets_mpv_spv_spvp_gva() {
    let mut core = new_core().with_hypervisor(true).unwrap();
    core.reset(0x1000, 0);
    core.write_csr_as_machine(machine::MTVEC, 0x2000).unwrap();
    core.write_csr_as_machine(supervisor::STVEC, 0x3000)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSTVEC, 0x4000)
        .unwrap();
    core.write_csr_as_machine(machine::MEDELEG, 1 << 13)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HEDELEG, 1 << 8)
        .unwrap();

    // Load page fault in VU-mode with V=1 delegating to HS (not VS): sets V=0, SPV=1, SPVP=0, GVA=1.
    let mut handler = TrapHandler::new();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();
    let next = handler
        .handle_trap_checked(
            Trap::Exception(ExceptionCause::LoadPageFault),
            0x1004,
            0xDEAD_BEEF,
            core.state_mut(),
        )
        .unwrap();
    assert_eq!(next, 0x3000);
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert!(!core.state().virtualized);
    assert_eq!(
        core.state().csr.hstatus() & (hstatus::SPV | hstatus::SPVP | hstatus::GVA),
        hstatus::SPV | hstatus::GVA
    );
    assert_eq!(core.read_csr(supervisor::STVAL).unwrap(), 0xDEAD_BEEF);

    // VirtualInstruction from VS-mode is NOT delegated by medeleg -> M-mode sets MPV=1, GVA=0, MPP=S.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();
    let next_m = handler
        .handle_trap_checked(
            Trap::Exception(ExceptionCause::VirtualInstruction),
            0x1008,
            0x1050_0073,
            core.state_mut(),
        )
        .unwrap();
    assert_eq!(next_m, 0x2000);
    assert_eq!(core.state().privilege, PrivilegeMode::Machine);
    assert!(!core.state().virtualized);
    let mstatus_val = core.state().csr.mstatus();
    assert_ne!(mstatus_val & mstatus::MPV, 0);
    assert_eq!(mstatus_val & mstatus::GVA, 0);
    assert_eq!((mstatus_val >> mstatus::MPP_SHIFT) & 0b11, 1);

    // VSEI delegated through mideleg + hideleg enters VS-mode with vscause = 9 | (1<<63) and stays V=1.
    core.write_csr_as_machine(machine::MEDELEG, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HIDELEG, 1 << 10)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();
    let next_vs = handler
        .handle_trap_checked(
            Trap::Interrupt(InterruptCause::VirtualSupervisorExternal),
            0x100C,
            0,
            core.state_mut(),
        )
        .unwrap();
    assert_eq!(next_vs, 0x4000);
    assert!(core.state().virtualized);
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert_eq!(core.read_csr(supervisor::SCAUSE).unwrap(), (1u64 << 63) | 9);
    assert_eq!(
        core.read_csr(virtualization::VSCAUSE),
        Err(crate::csr::CsrError::VirtualInstruction(
            virtualization::VSCAUSE
        ))
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        (1u64 << 63) | 9
    );
}

#[test]
fn mprv_mpv_uses_vsatp_vsstatus_excludes_fast_path_and_sets_gva() {
    use crate::memory::MemoryInterface;
    use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
    use crate::IsaProfile;

    let ram_size = 0x40000usize;
    let mem = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = mem.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), 0, ram_size),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), 0, ram_size),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    let gen = mem.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(gen, 0, ram_size);
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        Vec::new(),
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_hypervisor(true).unwrap();
    core.reset(0x0, 0x0);

    // M-mode: satp=Bare, hgatp=Bare, vsatp=Sv39 pointing to an empty root page at 0x10000.
    core.write_csr_as_machine(machine::MTVEC, 0x2000).unwrap();
    core.write_csr_as_machine(supervisor::SATP, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, 0).unwrap();
    core.write_csr_as_machine(virtualization::VSATP, (8u64 << 60) | 0x10)
        .unwrap();
    core.write_csr_as_machine(
        machine::MSTATUS,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    )
    .unwrap();

    // Fast batch must remain excluded when MPRV+MPV is active, while VMID/V-tagged
    // SoftwareTlb may now operate safely.
    assert!(core.state().effective_data_virtualized());
    assert!(!core.effective_virtualized(crate::core::translation::AccessKind::Fetch));
    assert!(!core.can_run_fast_batch());
    assert!(core.software_tlb_enabled());

    // 1. Load in M-mode with MPRV=1, MPV=1, MPP=S must walk vsatp (not Bare satp) and fault with
    //    mcause=13 (LoadPageFault), mstatus.GVA=1, mstatus.MPV=0.
    {
        let mut guard = mem.lock().unwrap();
        // 0x0: ld t0, 0(t1) -> 0x0003_3283
        guard.write_word(0x0, 0x0003_3283).unwrap();
        // 0x4: lw t0, 1(t1) -> 0x0013_2283 (misaligned)
        guard.write_word(0x4, 0x0013_2283).unwrap();
        // 0x8: jalr x0, 0(t1) (with t1 = 0x12, while Rva23Scalar has C so use RV64IMA or offset 1)
        // Physical sentinel at 0x12000 that Bare would have read.
        guard
            .write_dword(0x12000, 0xDEAD_BEEF_CAFE_BABEu64)
            .unwrap();
    }
    core.state_mut().regs[6] = 0x12000; // t1
    core.state_mut().pc = 0x0;
    let out = core.step_outcome();
    assert!(matches!(out, StepOutcome::TrapEntered(_)));
    assert_eq!(core.state().pc, 0x2000);
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x12000);
    let ms = core.read_csr_as_machine(machine::MSTATUS).unwrap();
    assert_ne!(ms & mstatus::GVA, 0);
    assert_eq!(ms & mstatus::MPV, 0);

    // 2. Misaligned load under MPRV=1, MPV=1, MPP=S raises LoadAddressMisaligned (4) with GVA=1, MPV=0.
    core.write_csr_as_machine(
        machine::MSTATUS,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    )
    .unwrap();
    core.state_mut().regs[6] = 0x12000;
    core.state_mut().pc = 0x4;
    let out_mis = core.step_outcome();
    assert!(matches!(out_mis, StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 4);
    let ms_mis = core.read_csr_as_machine(machine::MSTATUS).unwrap();
    assert_ne!(ms_mis & mstatus::GVA, 0);
    assert_eq!(ms_mis & mstatus::MPV, 0);

    // 3. InstructionAccessFault under MPRV=1, MPV=1, MPP=S must NOT set GVA (fetch is not V).
    core.write_csr_as_machine(
        machine::MSTATUS,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    )
    .unwrap();
    core.state_mut().pc = 0x1000_0000;
    let out_fetch = core.step_outcome();
    assert!(matches!(out_fetch, StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 1);
    let ms_fetch = core.read_csr_as_machine(machine::MSTATUS).unwrap();
    assert_eq!(ms_fetch & mstatus::GVA, 0);
    assert_eq!(ms_fetch & mstatus::MPV, 0);

    // 4. Verify vsstatus.SUM controls Sv39 U-page access under MPRV+MPV, not mstatus.SUM.
    {
        let mut guard = mem.lock().unwrap();
        // Sv39 1GiB gigapage at VPN[2]=0 (VA 0x0..0x3fff_ffff -> PA 0x0), V|R|U|A (0x53)
        guard.write_dword(0x10000, 0x53).unwrap();
    }
    // mstatus.SUM=1, vsstatus.SUM=0 -> MUST fault (cause 13).
    core.write_csr_as_machine(virtualization::VSSTATUS, 0)
        .unwrap();
    core.write_csr_as_machine(
        machine::MSTATUS,
        mstatus::MPRV | mstatus::MPV | mstatus::SUM | (1 << mstatus::MPP_SHIFT),
    )
    .unwrap();
    core.state_mut().regs[5] = 0;
    core.state_mut().regs[6] = 0x12000;
    core.state_mut().pc = 0x0;
    let _ = core.step_outcome();
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);

    // mstatus.SUM=0, vsstatus.SUM=1 -> MUST succeed and read sentinel!
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SUM)
        .unwrap();
    core.write_csr_as_machine(
        machine::MSTATUS,
        mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
    )
    .unwrap();
    core.state_mut().regs[5] = 0;
    core.state_mut().regs[6] = 0x12000;
    core.state_mut().pc = 0x0;
    let ok_out = core.step_outcome();
    assert!(matches!(ok_out, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[5], 0xDEAD_BEEF_CAFE_BABEu64);
}

#[test]
fn mret_sret_and_debug_synchronize_virtualized_csr_view() {
    use crate::memory::MemoryInterface;

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut guard = mem.lock().unwrap();
        // 0x1000: mret (0x3020_0073)
        guard.write_word(0x1000, 0x3020_0073).unwrap();
        // 0x1004: sret (0x1020_0073)
        guard.write_word(0x1004, 0x1020_0073).unwrap();
        // 0x2000: nop (0x0000_0013)
        guard.write_word(0x2000, 0x0000_0013).unwrap();
    }
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_hypervisor(true).unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(supervisor::SSCRATCH, 0x1111_2222)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSCRATCH, 0xAAAA_BBBB)
        .unwrap();

    // 1. mret into VS-mode must synchronize state.csr.virtualized() immediately.
    core.write_csr_as_machine(machine::MSTATUS, mstatus::MPV | (1 << mstatus::MPP_SHIFT))
        .unwrap();
    core.write_csr_as_machine(machine::MEPC, 0x2000).unwrap();
    core.state_mut().pc = 0x1000;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert!(core.state().virtualized);
    assert!(core.state().csr.virtualized());
    assert_eq!(
        core.read_csr(supervisor::SSCRATCH).unwrap(),
        0xAAAA_BBBB,
        "core.read_csr(sscratch) immediately after mret into VS-mode must read vsscratch"
    );

    // 2. debug_execute while halted in VS-mode must preserve V=1 on state and csr.
    core.set_haltreq(true);
    let _ = core.step_outcome();
    core.set_haltreq(false);
    assert!(core.in_debug_mode());
    let dbg_out = core.debug_execute(0x0000_0013); // nop in program buffer
    assert_eq!(dbg_out, crate::core::DebugExecOutcome::Completed);
    assert!(core.state().virtualized);
    assert!(core.state().csr.virtualized());

    // 3. debug_resume into PrivilegeMode::Machine must force virtualized = false on both state & csr.
    let dcsr = (core.dcsr() & !0b11) | 0b11;
    core.write_dcsr(dcsr);
    assert!(core.debug_resume());
    assert_eq!(core.state().privilege, PrivilegeMode::Machine);
    assert!(!core.state().virtualized);
    assert!(!core.state().csr.virtualized());
    assert_eq!(
        core.read_csr(supervisor::SSCRATCH).unwrap(),
        0x1111_2222,
        "after debug_resume into M-mode, sscratch must read HS sscratch"
    );

    // 4. sret from M-mode with hstatus.SPV=1 into VS-mode must synchronize state.csr.virtualized().
    core.write_csr_as_machine(hypervisor::HSTATUS, hstatus::SPV)
        .unwrap();
    core.write_csr_as_machine(machine::MSTATUS, mstatus::SPP)
        .unwrap();
    core.write_csr_as_machine(supervisor::SEPC, 0x2000).unwrap();
    core.state_mut().pc = 0x1004;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert!(core.state().virtualized);
    assert!(core.state().csr.virtualized());
    assert_eq!(core.read_csr(supervisor::SSCRATCH).unwrap(), 0xAAAA_BBBB);
}

#[test]
fn draft_extension_owning_mtval2_executes_when_hypervisor_disabled() {
    use crate::memory::MemoryInterface;

    let mtval2_ext = Arc::new(CustomDummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("draft.mtval2", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "draft.mtval2".into(),
                spec_version: "0.1".into(),
                ratified: false,
                misa_bit: None,
            },
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(machine::MTVAL2)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut guard = mem.lock().unwrap();
        // 0x0: csrrw x5, 0x34B, x6  -> 0x34B3_12F3
        guard.write_word(0x0, 0x34B3_12F3).unwrap();
        // 0x4: csrr  x7, 0x34A      -> 0x34A0_23F3 (unowned -> IllegalInstruction)
        guard.write_word(0x4, 0x34A0_23F3).unwrap();
    }
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.compose_isa(
        crate::IsaProfile::Rv64imafdc,
        vec![mtval2_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MTVEC, 0x1000).unwrap();
    core.state_mut().regs[6] = 0x1234_5678;

    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 77);
    assert_eq!(core.read_csr(machine::MTVAL2).unwrap(), 0x1234_5678);

    // Unowned 0x34A when !hypervisor still traps with IllegalInstruction.
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);

    // Toggling hypervisor on must be rejected because 0x34B is owned by the draft extension.
    assert!(core.set_hypervisor(true).is_err());
    assert!(!core.hypervisor());
}

#[test]
fn debug_mode_dcsr_v_ebreakvs_ebreakvu_and_non_h_fixed_zero() {
    use crate::memory::MemoryInterface;

    const DCSR_V: u64 = 1 << 5;
    const DCSR_EBREAKU: u64 = 1 << 12;
    const DCSR_EBREAKS: u64 = 1 << 13;
    const DCSR_EBREAKVU: u64 = 1 << 16;
    const DCSR_EBREAKVS: u64 = 1 << 17;
    const EBREAK_WORD: u32 = 0x0010_0073;
    const NOP_WORD: u32 = 0x0000_0013;

    // 4. When hypervisor == false, dcsr.v, ebreakvs, and ebreakvu remain fixed-zero.
    let mem_no_h = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    mem_no_h.lock().unwrap().write_word(0x0, NOP_WORD).unwrap();
    let mut no_h = RiscvCore::new(mem_no_h.clone(), mem_no_h);
    no_h.reset(0x0, 0x0);
    let written_no_h = no_h.write_dcsr(DCSR_V | DCSR_EBREAKVS | DCSR_EBREAKVU | 0b11);
    assert_eq!(written_no_h & (DCSR_V | DCSR_EBREAKVS | DCSR_EBREAKVU), 0);
    assert_eq!(no_h.dcsr() & (DCSR_V | DCSR_EBREAKVS | DCSR_EBREAKVU), 0);

    // Hypervisor enabled: test dcsr.v capture/resume and ebreakvs/ebreakvu gating.
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut guard = mem.lock().unwrap();
        // 0x0: nop; 0x4: ebreak; 0x8: nop; 0xC: ebreak
        guard.write_word(0x0, NOP_WORD).unwrap();
        guard.write_word(0x4, EBREAK_WORD).unwrap();
        guard.write_word(0x8, NOP_WORD).unwrap();
        guard.write_word(0xC, EBREAK_WORD).unwrap();
    }
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_hypervisor(true).unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MTVEC, 0x2000).unwrap();

    // 1. Halting in VS-mode captures dcsr.v == 1 and dcsr.prv == S.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    core.set_haltreq(false);
    let dcsr = core.dcsr();
    assert_eq!(dcsr & 0b11, PrivilegeMode::Supervisor as u64);
    assert_ne!(dcsr & DCSR_V, 0, "halting in VS-mode must set dcsr.v = 1");

    // 2. Writing dcsr.prv = S, dcsr.v = 0 and resuming transitions state & csr to V=0 (HS-mode).
    core.write_dcsr((dcsr & !(DCSR_V | 0b11)) | (PrivilegeMode::Supervisor as u64));
    assert!(core.debug_resume());
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert!(!core.state().virtualized);
    assert!(!core.state().csr.virtualized());

    // Halt again in HS-mode (dcsr.v == 0), then set dcsr.v = 1 and resume into VS-mode.
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    core.set_haltreq(false);
    assert_eq!(core.dcsr() & DCSR_V, 0);
    core.write_dcsr((core.dcsr() & !0b11) | (PrivilegeMode::Supervisor as u64) | DCSR_V);
    assert!(core.debug_resume());
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert!(core.state().virtualized);
    assert!(core.state().csr.virtualized());

    // Resuming into M-mode with dcsr.v = 1 forces virtualized = false and clears dcsr.v.
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    core.set_haltreq(false);
    core.write_dcsr(core.dcsr() | 0b11 | DCSR_V);
    assert!(core.debug_resume());
    assert_eq!(core.state().privilege, PrivilegeMode::Machine);
    assert!(!core.state().virtualized);
    assert!(!core.state().csr.virtualized());
    assert_eq!(core.dcsr() & DCSR_V, 0);

    // 3. VS-mode ebreak enters Debug Mode iff ebreakvs == 1 (not ebreaks).
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x4;
    core.write_dcsr(DCSR_EBREAKS);
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert!(!core.in_debug_mode());
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 3);

    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x4;
    core.write_dcsr(DCSR_EBREAKVS);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted {
            cause: crate::core::DebugCause::Ebreak,
            ..
        }
    ));
    assert_ne!(core.dcsr() & DCSR_V, 0);
    assert_eq!(core.dcsr() & 0b11, PrivilegeMode::Supervisor as u64);
    assert!(core.debug_resume());

    // 3b. VU-mode ebreak enters Debug Mode iff ebreakvu == 1 (not ebreaku).
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0xC;
    core.write_dcsr(DCSR_EBREAKU);
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert!(!core.in_debug_mode());
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 3);

    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0xC;
    core.write_dcsr(DCSR_EBREAKVU);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted {
            cause: crate::core::DebugCause::Ebreak,
            ..
        }
    ));
    assert_ne!(core.dcsr() & DCSR_V, 0);
    assert_eq!(core.dcsr() & 0b11, PrivilegeMode::User as u64);
}

#[test]
fn vu_mode_supervisor_extension_csr_traps_virtual_instruction_unless_mstateen_or_absent() {
    use crate::memory::MemoryInterface;

    const CUSTOM_S_CSR: u16 = 0x5C0;
    const ABSENT_S_CSR: u16 = 0x5C1;
    let custom_ext = Arc::new(CustomDummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.supcsr", "1.0"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(CUSTOM_S_CSR)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut guard = mem.lock().unwrap();
        // 0x0: csrr x5, 0x5C0
        guard
            .write_word(
                0x0,
                (u32::from(CUSTOM_S_CSR) << 20) | (0b010 << 12) | (5 << 7) | 0x73,
            )
            .unwrap();
        // 0x4: csrr x6, 0x5C1 (absent)
        guard
            .write_word(
                0x4,
                (u32::from(ABSENT_S_CSR) << 20) | (0b010 << 12) | (6 << 7) | 0x73,
            )
            .unwrap();
    }

    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.compose_isa(
        crate::IsaProfile::Rv64imafdc,
        vec![custom_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MTVEC, 0x2000).unwrap();
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(supervisor::SSTATEEN0, crate::csr::stateen::C)
        .unwrap();

    // 1. HS-mode read succeeds.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = false;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(false);
    core.state_mut().pc = 0x0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 77);

    // 2. VS-mode read succeeds.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x0;
    core.state_mut().regs[5] = 0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 77);

    // 3. VU-mode read of 0x5C0 raises VirtualInstruction (cause 22) and read_csr agrees.
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x0;
    assert_eq!(
        core.read_csr(CUSTOM_S_CSR),
        Err(crate::csr::CsrError::VirtualInstruction(CUSTOM_S_CSR))
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 22);

    // 3b. VU-mode read of 0x5C0 with sstateen0.C == 0 (mstateen0.C == 1, hstateen0.C == 1)
    //     is STILL HS-qualified -> must raise VirtualInstruction (cause 22), NOT cause 2!
    core.write_csr_as_machine(supervisor::SSTATEEN0, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x0;
    assert_eq!(
        core.read_csr(CUSTOM_S_CSR),
        Err(crate::csr::CsrError::VirtualInstruction(CUSTOM_S_CSR))
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 22);
    core.write_csr_as_machine(supervisor::SSTATEEN0, crate::csr::stateen::C)
        .unwrap();

    // 4. VU-mode read of absent 0x5C1 raises IllegalInstruction (cause 2).
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);

    // 5. VU-mode read of 0x5C0 denied by mstateen0.C == 0 raises IllegalInstruction (cause 2).
    core.write_csr_as_machine(machine::MSTATEEN0, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x0;
    assert_eq!(
        core.read_csr(CUSTOM_S_CSR),
        Err(crate::csr::CsrError::PrivilegeViolation(CUSTOM_S_CSR))
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);
}

#[test]
fn guest_machine_only_custom_csr_and_vu_sstateen_c_raise_illegal_instruction() {
    use crate::memory::MemoryInterface;

    const CUSTOM_M_CSR: u16 = 0xBC0; // machine-only custom RW CSR (addr[9:8] == 0b11)
    const CUSTOM_U_CSR: u16 = 0x800; // unprivileged custom RW CSR (addr[9:8] == 0b00)
    let custom_ext = Arc::new(CustomDummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.mcsr.stateen", "1.0"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: vec![
                CsrRange::single(CUSTOM_M_CSR),
                CsrRange::single(CUSTOM_U_CSR),
            ],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut guard = mem.lock().unwrap();
        // 0x0: csrr x5, 0xBC0 (machine-only custom CSR)
        guard
            .write_word(
                0x0,
                (u32::from(CUSTOM_M_CSR) << 20) | (0b010 << 12) | (5 << 7) | 0x73,
            )
            .unwrap();
        // 0x4: csrr x6, 0x800 (unprivileged custom CSR)
        guard
            .write_word(
                0x4,
                (u32::from(CUSTOM_U_CSR) << 20) | (0b010 << 12) | (6 << 7) | 0x73,
            )
            .unwrap();
    }

    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.compose_isa(
        crate::IsaProfile::Rv64imafdc,
        vec![custom_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MTVEC, 0x2000).unwrap();
    core.write_csr_as_machine(supervisor::STVEC, 0x3000)
        .unwrap();
    // Delegate VirtualInstruction (22) to HS-mode; do NOT delegate IllegalInstruction (2).
    core.write_csr_as_machine(machine::MEDELEG, 1u64 << 22)
        .unwrap();

    // 1. mstateen0.C = 1, hstateen0.C = 0: VS and VU reads of machine-only 0xBC0 MUST raise
    //    IllegalInstruction (cause 2 -> M-mode at 0x2000), NEVER VirtualInstruction (cause 22 -> HS)!
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, 0).unwrap();
    for priv_mode in [PrivilegeMode::Supervisor, PrivilegeMode::User] {
        core.state_mut().privilege = priv_mode;
        core.state_mut().virtualized = true;
        core.state_mut().csr.set_privilege(priv_mode);
        core.state_mut().csr.set_virtualized(true);
        core.state_mut().pc = 0x0;
        assert_eq!(
            core.read_csr(CUSTOM_M_CSR),
            Err(crate::csr::CsrError::PrivilegeViolation(CUSTOM_M_CSR))
        );
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::TrapEntered(crate::core::TrapEntered {
                cause: crate::core::Trap::Exception(
                    crate::core::ExceptionCause::IllegalInstruction
                ),
                vector_pc: 0x2000,
                ..
            })
        ));
        assert_eq!(core.state().privilege, PrivilegeMode::Machine);
        assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);
    }

    // 2. VU-mode access to unprivileged custom CSR 0x800:
    //    - mstateen0.C=1, hstateen0.C=0 -> VirtualInstruction (cause 22 -> HS at 0x3000).
    //    - mstateen0.C=1, hstateen0.C=1, sstateen0.C=0 -> IllegalInstruction (cause 2 -> M at 0x2000).
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x4;
    assert_eq!(
        core.read_csr(CUSTOM_U_CSR),
        Err(crate::csr::CsrError::VirtualInstruction(CUSTOM_U_CSR))
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            vector_pc: 0x3000,
            ..
        })
    ));

    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(supervisor::SSTATEEN0, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_privilege(PrivilegeMode::User);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = 0x4;
    assert_eq!(
        core.read_csr(CUSTOM_U_CSR),
        Err(crate::csr::CsrError::PrivilegeViolation(CUSTOM_U_CSR))
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::IllegalInstruction),
            vector_pc: 0x2000,
            ..
        })
    ));
}

#[test]
fn vs_mode_user_custom_xs_mutation_updates_both_mstatus_and_vsstatus_xs_and_sd() {
    use crate::ext::EncodingClaim;
    use crate::memory::MemoryInterface;

    #[derive(Debug)]
    struct XsMutateExt {
        desc: ExtensionDescriptor,
    }

    impl IsaExtension for XsMutateExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CustomDummyState { val: 0 })
        }

        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.state_mut()
                .as_any_mut()
                .downcast_mut::<CustomDummyState>()
                .unwrap()
                .val = 1;
            Ok(ExtensionExecOutcome {
                in_progress: false,
                side_effects: crate::csr::CsrSideEffects {
                    xs_status_changed: true,
                    ..crate::csr::CsrSideEffects::default()
                },
            })
        }
    }

    let ext = Arc::new(XsMutateExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.vsxs", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    mem.lock().unwrap().write_word(0x0, 0x0000_000B).unwrap();

    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_hypervisor(true).unwrap();
    core.compose_isa(
        crate::IsaProfile::Rv64imafdc,
        vec![ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(0x0, 0x0);

    // Initially val == 0 -> XS == Initial, SD == 0 on both mstatus and vsstatus.
    assert_eq!(
        core.state().csr.mstatus() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
    assert_eq!(
        core.state().csr.vsstatus() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );

    // Execute the UserCustomXs instruction in VS-mode.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    assert_eq!(
        core.state().csr.mstatus() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD,
        "mstatus must reflect XS=Dirty and SD=1"
    );
    assert_eq!(
        core.state().csr.vsstatus() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD,
        "vsstatus must reflect XS=Dirty and SD=1"
    );
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
}

#[test]
fn vs_mode_vsetvli_and_nop_observations_record_vsstatus_and_virtualization() {
    use crate::core::observation::Observation;
    use crate::memory::MemoryInterface;

    const VSETVLI: u32 = 0x0000_72D7; // vsetvli t0, x0, e8, m1, ta, ma
    const NOP: u32 = 0x0000_0013;

    let setup = || {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
        {
            let mut guard = mem.lock().unwrap();
            guard.write_word(0x0, VSETVLI).unwrap();
            guard.write_word(0x4, NOP).unwrap();
        }
        let mut core = RiscvCore::new(mem.clone(), mem);
        core.compose_isa(
            crate::IsaProfile::Rva23U64,
            Vec::new(),
            CompositionRoute::Bounded,
        )
        .unwrap();
        core.set_hypervisor(true).unwrap();
        core.reset(0x0, 0x0);
        // Set both mstatus.VS = Initial and vsstatus.VS = Initial.
        let mstatus_init = (core.state().csr.mstatus() & !mstatus::VS) | mstatus::VS_INITIAL;
        core.write_csr_as_machine(machine::MSTATUS, mstatus_init)
            .unwrap();
        let vsstatus_init = (core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL;
        core.write_csr_as_machine(virtualization::VSSTATUS, vsstatus_init)
            .unwrap();
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = true;
        core.state_mut()
            .csr
            .set_privilege(PrivilegeMode::Supervisor);
        core.state_mut().csr.set_virtualized(true);
        (core, vsstatus_init)
    };

    let (mut observed_core, vsstatus_before) = setup();
    let (mut unobserved_core, _) = setup();

    // 1. Observed vs unobserved vsetvli in VS-mode.
    let transition = observed_core.step_transition(true);
    assert!(matches!(
        unobserved_core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    assert_eq!(
        observed_core.state().csr.mstatus(),
        unobserved_core.state().csr.mstatus()
    );
    assert_eq!(
        observed_core.state().csr.vsstatus(),
        unobserved_core.state().csr.vsstatus()
    );

    let Some(Observation::Commit(commit)) = transition.observation else {
        panic!("expected Commit observation for vsetvli");
    };
    assert!(commit.virtualized);
    assert!(commit.next_virtualized);
    let vs_delta = commit
        .effects
        .csr
        .iter()
        .find(|c| c.addr == virtualization::VSSTATUS)
        .expect("CommitRecord must observe implicit vsstatus VS/SD transition");
    assert_eq!(vs_delta.old_value, Some(vsstatus_before));
    assert_eq!(vs_delta.new_value, observed_core.state().csr.vsstatus());
    assert_eq!(
        vs_delta.new_value & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );

    // 2. HS-mode vs VS-mode NOP observations carry distinct virtualization context.
    let vs_nop = observed_core.step_transition(true);
    let Some(Observation::Commit(vs_commit)) = vs_nop.observation else {
        panic!("expected Commit observation for VS NOP");
    };
    assert!(vs_commit.virtualized);
    assert!(vs_commit.next_virtualized);

    observed_core.state_mut().pc = 0x4;
    observed_core.state_mut().virtualized = false;
    observed_core.state_mut().csr.set_virtualized(false);
    let hs_nop = observed_core.step_transition(true);
    let Some(Observation::Commit(hs_commit)) = hs_nop.observation else {
        panic!("expected Commit observation for HS NOP");
    };
    assert!(!hs_commit.virtualized);
    assert!(!hs_commit.next_virtualized);
    assert_ne!(vs_commit, hs_commit);

    // 3. M-mode with stale virtualized=true normalizes before capturing observation snapshot.
    observed_core.state_mut().pc = 0x4;
    observed_core.state_mut().privilege = PrivilegeMode::Machine;
    observed_core.state_mut().virtualized = true;
    let m_nop = observed_core.step_transition(true);
    let Some(Observation::Commit(m_commit)) = m_nop.observation else {
        panic!("expected Commit observation for M-mode NOP");
    };
    assert!(!m_commit.virtualized);
    assert!(!m_commit.next_virtualized);

    // 4. Counter overflow observation includes pending virtual interrupts from hvip in MIP.
    let mem2 = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    mem2.lock().unwrap().write_word(0x0, 0x0000_000F).unwrap(); // fence
    let mut hpm_core = RiscvCore::new(mem2.clone(), mem2);
    hpm_core.set_hypervisor(true).unwrap();
    hpm_core.set_sscofpmf(true).unwrap();
    hpm_core.reset(0x0, 0x0);
    hpm_core
        .write_csr_as_machine(hypervisor::HVIP, 0x444)
        .unwrap();
    hpm_core
        .write_csr_as_machine(machine::MHPMEVENT3, crate::csr::mhpmevent::EVENT_FENCE)
        .unwrap();
    hpm_core
        .write_csr_as_machine(machine::MHPMCOUNTER3, u64::MAX)
        .unwrap();
    hpm_core.state_mut().privilege = PrivilegeMode::User;
    hpm_core.state_mut().virtualized = true;
    hpm_core.state_mut().sync_csr_mode();
    let hpm_tr = hpm_core.step_transition(true);
    let Some(Observation::Commit(hpm_commit)) = hpm_tr.observation else {
        panic!("expected Commit observation for HPM overflow fence");
    };
    let mip_obs = hpm_commit
        .effects
        .csr
        .iter()
        .find(|c| c.addr == machine::MIP)
        .expect("CommitRecord must record MIP update on counter overflow");
    assert_eq!(mip_obs.old_value, Some(0x444));
    assert_eq!(mip_obs.new_value, 0x2444);

    // 5. Substituted SSTATUS writes (VS csrw sstatus & delegated VU ECALL) must not produce
    //    duplicate VSSTATUS entries, and partial vector fault must order implicit VSSTATUS
    //    dirtying BEFORE trap-entry SSTATUS write.
    let mem3 = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut g = mem3.lock().unwrap();
        // 0x0: csrw sstatus, x5
        g.write_word(
            0x0,
            (u32::from(supervisor::SSTATUS) << 20) | (5 << 15) | (0b001 << 12) | 0x73,
        )
        .unwrap();
        // 0x4: ecall
        g.write_word(0x4, 0x0000_0073).unwrap();
        // 0x8: vle8.v v0, (x6) -> 0x0203_0007
        g.write_word(0x8, 0x0203_0007).unwrap();
        // 0xC: vsetvli x0, x7, e8, m1 -> 0x0003_F057
        g.write_word(0xC, 0x0003_F057).unwrap();
        g.write_word(0xFFFC, 0x1234_5678).unwrap();
    }
    let port = || {
        Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
            crate::physical::NativeRamBackend::new(mem3.clone(), 0, 0x10000),
        )))
    };
    let mut obs_core =
        RiscvCore::new_with_physical_ports(mem3.clone(), mem3.clone(), port(), port());
    obs_core.set_ram_window(0, 0x10000);
    obs_core
        .compose_isa(
            crate::IsaProfile::Rva23U64,
            Vec::new(),
            CompositionRoute::Bounded,
        )
        .unwrap();
    obs_core.set_hypervisor(true).unwrap();
    obs_core.reset(0x0, 0x0);
    obs_core
        .write_csr_as_machine(machine::MEDELEG, (1 << 8) | (1 << 5))
        .unwrap();
    obs_core
        .write_csr_as_machine(hypervisor::HEDELEG, (1 << 8) | (1 << 5))
        .unwrap();
    obs_core
        .write_csr_as_machine(machine::PMPADDR0, u64::MAX)
        .unwrap();
    obs_core
        .write_csr_as_machine(machine::PMPCFG0, 0x1F)
        .unwrap();
    obs_core
        .write_csr_as_machine(virtualization::VSTVEC, 0x2000)
        .unwrap();
    let ms_init = (obs_core.state().csr.mstatus() & !mstatus::VS) | mstatus::VS_INITIAL;
    obs_core
        .write_csr_as_machine(machine::MSTATUS, ms_init)
        .unwrap();
    let vs_init = (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL;
    obs_core
        .write_csr_as_machine(virtualization::VSSTATUS, vs_init)
        .unwrap();

    // 5a. VS `csrw sstatus, x5` -> only one status write (no duplicate VSSTATUS).
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().regs[5] = mstatus::SIE | mstatus::VS_INITIAL;
    let csrw_tr = obs_core.step_transition(true);
    let Some(Observation::Commit(csrw_c)) = csrw_tr.observation else {
        panic!("expected Commit for VS csrw sstatus");
    };
    let status_writes: Vec<_> = csrw_c
        .effects
        .csr
        .iter()
        .filter(|c| matches!(c.addr, supervisor::SSTATUS | virtualization::VSSTATUS))
        .collect();
    assert_eq!(
        status_writes.len(),
        1,
        "no duplicate VSSTATUS on VS csrw sstatus"
    );

    // 5b. Delegated VU ECALL -> only one status write (no duplicate VSSTATUS).
    obs_core.state_mut().privilege = PrivilegeMode::User;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().pc = 0x4;
    let ecall_tr = obs_core.step_transition(true);
    let Some(Observation::Trap(ecall_t)) = ecall_tr.observation else {
        panic!("expected Trap for delegated VU ECALL");
    };
    let ecall_status_writes: Vec<_> = ecall_t
        .effects
        .csr
        .iter()
        .filter(|c| matches!(c.addr, supervisor::SSTATUS | virtualization::VSSTATUS))
        .collect();
    assert_eq!(
        ecall_status_writes.len(),
        1,
        "no duplicate VSSTATUS on delegated VU ECALL"
    );

    // 5c. Partial `vle8.v` at 0xFFFE faulting into VS: implicit VSSTATUS dirtying must precede
    //     trap-entry SSTATUS write!
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().regs[7] = 4;
    obs_core.state_mut().pc = 0xC;
    assert!(matches!(
        obs_core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    // Reset both FS/VS to Initial and enable SIE before executing faulting vle8.v at 0xFFFE.
    obs_core
        .write_csr_as_machine(machine::MSTATUS, ms_init)
        .unwrap();
    let vs_before_vle = vs_init | mstatus::SIE;
    obs_core
        .write_csr_as_machine(virtualization::VSSTATUS, vs_before_vle)
        .unwrap();
    obs_core.state_mut().regs[6] = 0xFFFE;
    obs_core.state_mut().pc = 0x8;
    let vle_tr = obs_core.step_transition(true);
    let Some(Observation::Trap(vle_t)) = vle_tr.observation else {
        panic!("expected Trap for partial vle8.v load access fault");
    };
    let vle_status_writes: Vec<_> = vle_t
        .effects
        .csr
        .iter()
        .filter(|c| matches!(c.addr, supervisor::SSTATUS | virtualization::VSSTATUS))
        .collect();
    assert_eq!(
        vle_t.trap.cause,
        crate::core::Trap::Exception(crate::core::ExceptionCause::LoadAccessFault)
    );
    assert_eq!(
        vle_status_writes.len(),
        2,
        "partial vector fault must record implicit VSSTATUS dirtying then trap-entry SSTATUS write; got {vle_status_writes:?}"
    );
    assert_eq!(vle_status_writes[0].addr, virtualization::VSSTATUS);
    assert_eq!(vle_status_writes[0].old_value, Some(vs_before_vle));
    assert_eq!(
        vle_status_writes[0].new_value & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
    assert_eq!(vle_status_writes[1].addr, supervisor::SSTATUS);
    assert_eq!(
        vle_status_writes[1].old_value,
        Some(vle_status_writes[0].new_value)
    );

    // 5d. VS-to-HS trap (`ecall` from VS delegated to HS via medeleg[10], NOT hedeleg):
    //     host SSTATUS is written in V=0 while vsstatus is unchanged — must NOT fabricate a
    //     VSSTATUS write!
    obs_core
        .write_csr_as_machine(machine::MEDELEG, (1 << 10) | (1 << 5))
        .unwrap();
    obs_core
        .write_csr_as_machine(hypervisor::HEDELEG, 0)
        .unwrap();
    obs_core
        .write_csr_as_machine(supervisor::STVEC, 0x3000)
        .unwrap();
    obs_core
        .write_csr_as_machine(supervisor::SSTATUS, 0)
        .unwrap();
    let vs_sie_only = (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::SIE;
    obs_core
        .write_csr_as_machine(virtualization::VSSTATUS, vs_sie_only)
        .unwrap();
    let vs_before_ecall = obs_core.state().csr.vsstatus();
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().pc = 0x4; // ecall -> EcallVs (cause 10 -> HS)
    let vs_hs_tr = obs_core.step_transition(true);
    let Some(Observation::Trap(vs_hs_t)) = vs_hs_tr.observation else {
        panic!("expected Trap for VS->HS ecall");
    };
    assert!(vs_hs_t.faulting_virtualized);
    assert!(!vs_hs_t.handler_virtualized);
    assert_eq!(obs_core.state().csr.vsstatus(), vs_before_ecall);
    assert!(
        !vs_hs_t
            .effects
            .csr
            .iter()
            .any(|c| c.addr == virtualization::VSSTATUS),
        "VS->HS trap must not fabricate a VSSTATUS write when vsstatus did not change"
    );

    // 5e. Partial `vle8.v` load access fault from VS delegated to HS (`medeleg[5]=1, hedeleg[5]=0`):
    //     implicit MSTATUS and VSSTATUS dirty transitions must be recorded BEFORE trap-entry CSRs,
    //     and the pre-trap MSTATUS write must not include post-trap SPP.
    obs_core
        .write_csr_as_machine(machine::MEDELEG, 1 << 5)
        .unwrap();
    obs_core
        .write_csr_as_machine(hypervisor::HEDELEG, 0)
        .unwrap();
    obs_core
        .write_csr_as_machine(crate::ext::rvv::CSR_VSTART, 0)
        .unwrap();
    obs_core
        .write_csr_as_machine(
            machine::MSTATUS,
            (obs_core.state().csr.mstatus() & !(mstatus::VS | mstatus::SPP)) | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    let mstatus_before_hs_vle = obs_core.state().csr.mstatus();
    let vsstatus_before_hs_vle = obs_core.state().csr.vsstatus();
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().regs[6] = 0xFFFE;
    obs_core.state_mut().pc = 0x8;
    let hs_vle_tr = obs_core.step_transition(true);
    let Some(Observation::Trap(hs_vle_t)) = hs_vle_tr.observation else {
        panic!("expected Trap for VS->HS partial vle8.v fault");
    };
    assert!(hs_vle_t.faulting_virtualized);
    assert!(!hs_vle_t.handler_virtualized);
    assert_eq!(hs_vle_t.trap.handler_privilege, PrivilegeMode::Supervisor);
    let hs_mstatus_idx = hs_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == machine::MSTATUS)
        .expect("MSTATUS dirty transition must be recorded");
    let hs_vsstatus_idx = hs_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == virtualization::VSSTATUS)
        .expect("VSSTATUS dirty transition must be recorded");
    let hs_sepc_idx = hs_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == supervisor::SEPC)
        .expect("SEPC trap write must be recorded");
    let hs_sstatus_idx = hs_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == supervisor::SSTATUS)
        .expect("SSTATUS trap write must be recorded");
    assert!(
        hs_mstatus_idx < hs_sepc_idx && hs_vsstatus_idx < hs_sepc_idx,
        "pre-trap MSTATUS/VSSTATUS dirty writes must precede trap-entry SEPC/SSTATUS; got {:?}",
        hs_vle_t.effects.csr
    );
    assert!(hs_sepc_idx < hs_sstatus_idx);
    assert_eq!(
        hs_vle_t.effects.csr[hs_mstatus_idx].old_value,
        Some(mstatus_before_hs_vle)
    );
    assert_eq!(
        hs_vle_t.effects.csr[hs_mstatus_idx].new_value & (mstatus::VS | mstatus::SD | mstatus::SPP),
        mstatus::VS_DIRTY | mstatus::SD,
        "pre-trap MSTATUS dirty transition must not contain post-trap SPP"
    );
    assert_eq!(
        hs_vle_t.effects.csr[hs_vsstatus_idx].old_value,
        Some(vsstatus_before_hs_vle)
    );
    assert_eq!(
        hs_vle_t.effects.csr[hs_vsstatus_idx].new_value & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
    let hs_vstart_idx = hs_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == crate::ext::rvv::CSR_VSTART)
        .expect("VSTART partial-progress write must be recorded");
    assert!(
        hs_vstart_idx < hs_mstatus_idx && hs_vstart_idx < hs_sepc_idx,
        "VSTART must precede dirty status and trap-entry CSRs; got {:?}",
        hs_vle_t.effects.csr
    );

    // 5f. Partial `vle8.v` load access fault from VS trapping to M (`medeleg[5]=0`):
    //     implicit MSTATUS and VSSTATUS dirty transitions must precede MEPC and trap-entry MSTATUS.
    obs_core.write_csr_as_machine(machine::MEDELEG, 0).unwrap();
    obs_core
        .write_csr_as_machine(machine::MTVEC, 0x2000)
        .unwrap();
    obs_core
        .write_csr_as_machine(crate::ext::rvv::CSR_VSTART, 0)
        .unwrap();
    obs_core
        .write_csr_as_machine(
            machine::MSTATUS,
            (obs_core.state().csr.mstatus() & !(mstatus::VS | mstatus::MPP | mstatus::MPV))
                | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    let mstatus_before_m_vle = obs_core.state().csr.mstatus();
    let vsstatus_before_m_vle = obs_core.state().csr.vsstatus();
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().regs[6] = 0xFFFE;
    obs_core.state_mut().pc = 0x8;
    let m_vle_tr = obs_core.step_transition(true);
    let Some(Observation::Trap(m_vle_t)) = m_vle_tr.observation else {
        panic!("expected Trap for VS->M partial vle8.v fault");
    };
    assert!(m_vle_t.faulting_virtualized);
    assert!(!m_vle_t.handler_virtualized);
    assert_eq!(m_vle_t.trap.handler_privilege, PrivilegeMode::Machine);
    let m_mstatus_indices: Vec<usize> = m_vle_t
        .effects
        .csr
        .iter()
        .enumerate()
        .filter_map(|(i, c)| (c.addr == machine::MSTATUS).then_some(i))
        .collect();
    let m_vsstatus_idx = m_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == virtualization::VSSTATUS)
        .expect("VSSTATUS dirty transition must be recorded");
    let m_mepc_idx = m_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == machine::MEPC)
        .expect("MEPC trap write must be recorded");
    assert_eq!(
        m_mstatus_indices.len(),
        2,
        "VS->M partial vector fault must record pre-trap MSTATUS dirty then trap-entry MSTATUS; got {:?}",
        m_vle_t.effects.csr
    );
    assert!(m_mstatus_indices[0] < m_mepc_idx && m_vsstatus_idx < m_mepc_idx);
    assert!(m_mepc_idx < m_mstatus_indices[1]);
    assert_eq!(
        m_vle_t.effects.csr[m_mstatus_indices[0]].old_value,
        Some(mstatus_before_m_vle)
    );
    assert_eq!(
        m_vle_t.effects.csr[m_mstatus_indices[0]].new_value
            & (mstatus::VS | mstatus::SD | mstatus::MPV),
        mstatus::VS_DIRTY | mstatus::SD,
        "pre-trap MSTATUS dirty transition must not contain post-trap MPV"
    );
    assert_eq!(
        m_vle_t.effects.csr[m_vsstatus_idx].old_value,
        Some(vsstatus_before_m_vle)
    );
    assert_eq!(
        m_vle_t.effects.csr[m_vsstatus_idx].new_value & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
    let m_vstart_idx = m_vle_t
        .effects
        .csr
        .iter()
        .position(|c| c.addr == crate::ext::rvv::CSR_VSTART)
        .expect("VSTART partial-progress write must be recorded");
    assert!(
        m_vstart_idx < m_mstatus_indices[0] && m_vstart_idx < m_mepc_idx,
        "VSTART must precede dirty status and M-mode trap-entry CSRs; got {:?}",
        m_vle_t.effects.csr
    );

    // 5g. VS-mode `vsetvli` and `csrrwi x0, vxsat, 1` must record extension CSR writes
    //     in execution order: extension CSR -> implicit MSTATUS/VSSTATUS dirty -> MINSTRET -> MCYCLE,
    //     and `csrrwi x0, vxsat, 1` must preserve `old_value: None` (suppressed read for rd=x0).
    let csrrwi_x0_vxsat_1 = (0x009u32 << 20) | (1u32 << 15) | (0b101u32 << 12) | 0x73;
    mem3.lock()
        .unwrap()
        .write_word(0x10, csrrwi_x0_vxsat_1)
        .unwrap();
    obs_core
        .write_csr_as_machine(
            machine::MSTATUS,
            (obs_core.state().csr.mstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().regs[7] = 6;
    obs_core.state_mut().pc = 0xC; // vsetvli x0, x7, e8, m1
    let vset_order_tr = obs_core.step_transition(true);
    let Some(Observation::Commit(vset_order_c)) = vset_order_tr.observation else {
        panic!("expected Commit for VS vsetvli");
    };
    let vset_addrs: Vec<u16> = vset_order_c.effects.csr.iter().map(|c| c.addr).collect();
    let vset_vstart = vset_addrs
        .iter()
        .position(|&a| a == crate::ext::rvv::CSR_VSTART)
        .expect("vsetvli clears vstart=2->0");
    let vset_vl = vset_addrs
        .iter()
        .position(|&a| a == crate::ext::rvv::CSR_VL)
        .expect("vsetvli updates vl=4->6");
    let vset_mstatus = vset_addrs
        .iter()
        .position(|&a| a == machine::MSTATUS)
        .expect("vsetvli dirties MSTATUS");
    let vset_vsstatus = vset_addrs
        .iter()
        .position(|&a| a == virtualization::VSSTATUS)
        .expect("vsetvli dirties VSSTATUS");
    let vset_minstret = vset_addrs
        .iter()
        .position(|&a| a == machine::MINSTRET)
        .expect("vsetvli increments MINSTRET");
    let vset_mcycle = vset_addrs
        .iter()
        .position(|&a| a == machine::MCYCLE)
        .expect("vsetvli increments MCYCLE");
    assert!(
        vset_vstart < vset_mstatus
            && vset_vl < vset_mstatus
            && vset_mstatus < vset_vsstatus
            && vset_vsstatus < vset_minstret
            && vset_minstret < vset_mcycle,
        "vsetvli CSR order violated: {vset_addrs:?}"
    );

    obs_core
        .write_csr_as_machine(
            machine::MSTATUS,
            (obs_core.state().csr.mstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            (obs_core.state().csr.vsstatus() & !mstatus::VS) | mstatus::VS_INITIAL,
        )
        .unwrap();
    obs_core.state_mut().privilege = PrivilegeMode::Supervisor;
    obs_core.state_mut().virtualized = true;
    obs_core.state_mut().sync_csr_mode();
    obs_core.state_mut().pc = 0x10; // csrrwi x0, vxsat, 1
    let vxsat_tr = obs_core.step_transition(true);
    let Some(Observation::Commit(vxsat_c)) = vxsat_tr.observation else {
        panic!("expected Commit for csrrwi x0, vxsat, 1");
    };
    let vxsat_addrs: Vec<u16> = vxsat_c.effects.csr.iter().map(|c| c.addr).collect();
    assert_eq!(
        vxsat_addrs,
        vec![
            crate::ext::rvv::CSR_VXSAT,
            machine::MSTATUS,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ],
        "csrrwi x0, vxsat, 1 must record VXSAT -> MSTATUS -> VSSTATUS -> MINSTRET -> MCYCLE"
    );
    assert_eq!(
        vxsat_c.effects.csr[0].old_value, None,
        "csrrwi with rd=x0 must preserve suppressed CSR read (old_value: None)"
    );
    assert_eq!(vxsat_c.effects.csr[0].new_value, 1);
}

#[test]
fn public_write_csr_enforces_dual_fs_vs_gates_and_propagates_dirty_in_vs_mode() {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_isa_profile(IsaProfile::Rva23U64).unwrap();
    core.set_hypervisor(true).unwrap();
    core.reset(0, 0);

    // Host FS/VS = Initial, guest vsstatus.FS/VS = Off.
    core.write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, 0)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();

    // Public read_csr and write_csr must both reject fcsr (0x003) and vxsat (0x009)
    // when guest FS/VS is Off, without mutating state.
    assert_eq!(
        core.read_csr(0x003),
        Err(crate::csr::CsrError::FpStateDisabled(0x003))
    );
    assert_eq!(
        core.read_csr(0x009),
        Err(crate::csr::CsrError::PrivilegeViolation(0x009))
    );
    assert_eq!(
        core.write_csr(0x003, 1),
        Err(crate::csr::CsrError::FpStateDisabled(0x003))
    );
    assert_eq!(core.read_csr_as_machine(0x003).unwrap(), 0);
    assert_eq!(
        core.write_csr(0x009, 1),
        Err(crate::csr::CsrError::PrivilegeViolation(0x009))
    );
    assert_eq!(core.read_csr_as_machine(0x009).unwrap(), 0);

    // Machine-mode abstract access still bypasses guest gates and does not dirty guest status.
    core.write_csr_as_machine(0x003, 2).unwrap();
    assert_eq!(core.read_csr_as_machine(0x003).unwrap(), 2);
    assert_eq!(core.read_csr_as_machine(0x009).unwrap(), 0);
    assert_eq!(core.state().csr.vsstatus() & (mstatus::FS | mstatus::SD), 0);

    // With both host and guest FS/VS = Initial, public write_csr succeeds and dirties both status CSRs.
    core.write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    core.write_csr_as_machine(
        virtualization::VSSTATUS,
        mstatus::FS_INITIAL | mstatus::VS_INITIAL,
    )
    .unwrap();
    core.write_csr(0x003, 1).unwrap();
    assert_eq!(core.read_csr_as_machine(0x003).unwrap(), 1);
    assert_eq!(
        core.state().csr.mstatus() & (mstatus::FS | mstatus::SD),
        mstatus::FS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.state().csr.vsstatus() & (mstatus::FS | mstatus::SD),
        mstatus::FS_DIRTY | mstatus::SD
    );

    core.write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    core.write_csr_as_machine(
        virtualization::VSSTATUS,
        mstatus::FS_INITIAL | mstatus::VS_INITIAL,
    )
    .unwrap();
    core.write_csr(0x009, 1).unwrap();
    assert_eq!(core.read_csr_as_machine(0x009).unwrap(), 1);
    assert_eq!(
        core.state().csr.mstatus() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.state().csr.vsstatus() & (mstatus::VS | mstatus::SD),
        mstatus::VS_DIRTY | mstatus::SD
    );
}

#[test]
fn guest_vsstatus_xs_and_sd_respect_stateen_c_gates_and_read_side_effect_order() {
    use crate::core::observation::{Observation, VectorRegisterWrite};
    use crate::ext::{CsrAccessContext, CsrWriteOutcome, ExtensionStatus};
    use crate::memory::MemoryInterface;

    const CUSTOM_U_CSR: u16 = 0x800;

    #[derive(Clone, Debug)]
    struct SideEffectCsrState {
        val: u64,
    }

    impl ExtensionState for SideEffectCsrState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }

        fn xs_status(&self) -> ExtensionStatus {
            if self.val == 0 {
                ExtensionStatus::Initial
            } else {
                ExtensionStatus::Dirty
            }
        }

        fn observe_delta(
            &self,
            before: &dyn ExtensionState,
            csr_writes: &mut Vec<crate::csr::CsrAccess>,
            _vrf_writes: &mut Vec<VectorRegisterWrite>,
        ) {
            let Some(before) = before.as_any().downcast_ref::<SideEffectCsrState>() else {
                return;
            };
            if before.val != self.val && !csr_writes.iter().any(|c| c.addr == CUSTOM_U_CSR) {
                csr_writes.push(crate::csr::CsrAccess {
                    addr: CUSTOM_U_CSR,
                    old_value: Some(before.val),
                    new_value: self.val,
                    wrote: true,
                });
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct SideEffectCsrExt {
        desc: ExtensionDescriptor,
    }

    impl IsaExtension for SideEffectCsrExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(SideEffectCsrState { val: 0 })
        }

        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            if addr == CUSTOM_U_CSR {
                Ok(state
                    .as_any()
                    .downcast_ref::<SideEffectCsrState>()
                    .unwrap()
                    .val)
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }

        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            if addr == CUSTOM_U_CSR {
                let st = state
                    .as_any_mut()
                    .downcast_mut::<SideEffectCsrState>()
                    .unwrap();
                let old = st.val;
                st.val = st.val.wrapping_add(1);
                Ok(old)
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }

        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
            if addr == CUSTOM_U_CSR {
                let st = state
                    .as_any_mut()
                    .downcast_mut::<SideEffectCsrState>()
                    .unwrap();
                st.val = value;
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: crate::csr::CsrSideEffects {
                        xs_status_changed: true,
                        ..crate::csr::CsrSideEffects::default()
                    },
                })
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }
    }

    let ext = Arc::new(SideEffectCsrExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.stateen_xs", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![CsrRange::single(CUSTOM_U_CSR)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    // 0x0:  csrrs x5, 0x800, x0 (read-only Zicsr with read side effect)
    // 0x4:  csrrc x6, mstateen0, x7 (clear C via read-modify-write)
    // 0x8:  csrrs x6, mstateen0, x7 (set C via read-modify-write)
    // 0xC:  csrrc x6, hstateen0, x7 (clear C via read-modify-write)
    // 0x10: csrrs x6, hstateen0, x7 (set C via read-modify-write)
    // 0x14: csrrw x6, mstateen0, x0 (clear C via CSRRW rd != x0)
    let csrrs_x5_800_x0 = (u32::from(CUSTOM_U_CSR) << 20) | (0b010u32 << 12) | (5u32 << 7) | 0x73;
    let csrrc_x6_mstateen0_x7 = (u32::from(machine::MSTATEEN0) << 20)
        | (7u32 << 15)
        | (0b011u32 << 12)
        | (6u32 << 7)
        | 0x73;
    let csrrs_x6_mstateen0_x7 = (u32::from(machine::MSTATEEN0) << 20)
        | (7u32 << 15)
        | (0b010u32 << 12)
        | (6u32 << 7)
        | 0x73;
    let csrrc_x6_hstateen0_x7 = (u32::from(hypervisor::HSTATEEN0) << 20)
        | (7u32 << 15)
        | (0b011u32 << 12)
        | (6u32 << 7)
        | 0x73;
    let csrrs_x6_hstateen0_x7 = (u32::from(hypervisor::HSTATEEN0) << 20)
        | (7u32 << 15)
        | (0b010u32 << 12)
        | (6u32 << 7)
        | 0x73;
    let csrrw_x6_mstateen0_x0 =
        (u32::from(machine::MSTATEEN0) << 20) | (0b001u32 << 12) | (6u32 << 7) | 0x73;
    {
        let mut g = mem.lock().unwrap();
        g.write_word(0x0, csrrs_x5_800_x0).unwrap();
        g.write_word(0x4, csrrc_x6_mstateen0_x7).unwrap();
        g.write_word(0x8, csrrs_x6_mstateen0_x7).unwrap();
        g.write_word(0xC, csrrc_x6_hstateen0_x7).unwrap();
        g.write_word(0x10, csrrs_x6_hstateen0_x7).unwrap();
        g.write_word(0x14, csrrw_x6_mstateen0_x0).unwrap();
    }

    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0x0, 0x0);

    // 1. mstateen0.C = 1, hstateen0.C = 0: HS mutates custom CSR -> mstatus.XS=Dirty/SD=1,
    //    but guest vsstatus.XS and vsstatus.SD must stay 0 (host custom state is inaccessible to VS).
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.write_csr(CUSTOM_U_CSR, 42).unwrap();
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0,
        "vsstatus must not expose host custom XS/SD when hstateen0.C == 0"
    );
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0,
        "VS sstatus read must not expose host custom XS/SD when hstateen0.C == 0"
    );

    // 2. Enabling hstateen0.C = 1 makes XS/SD visible to VS; clearing mstateen0.C = 0 hides it again.
    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    core.write_csr_as_machine(machine::MSTATEEN0, 0).unwrap();
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0,
        "VS sstatus must hide XS/SD when mstateen0.C == 0"
    );

    // 3. Re-enable both C gates, reset custom state to 0 (Initial), and execute `csrrs x5, 0x800, x0`
    //    in VS mode: read-side-effecting CSR mutation must appear BEFORE MSTATUS/VSSTATUS/MINSTRET/MCYCLE.
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(CUSTOM_U_CSR, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = 0x0;
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for read-side-effecting csrrs x5, 0x800, x0");
    };
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            CUSTOM_U_CSR,
            machine::MSTATUS,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ],
        "read-side-effecting custom CSR must be recorded before MSTATUS/VSSTATUS/MINSTRET/MCYCLE"
    );
    assert_eq!(c.effects.csr[0].old_value, Some(0));
    assert_eq!(c.effects.csr[0].new_value, 1);

    // 4. Instruction-level CSRRC / CSRRS / CSRRW(rd!=x0) on mstateen0 and hstateen0 must
    //    immediately update guest vsstatus.XS/SD and record [stateen, VSSTATUS, MINSTRET, MCYCLE].
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[7] = crate::csr::stateen::C;

    // 4a. csrrc x6, mstateen0, x7 (disables C -> vsstatus.XS/SD cleared)
    core.state_mut().pc = 0x4;
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for csrrc mstateen0");
    };
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0
    );
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            machine::MSTATEEN0,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ]
    );

    // 4b. csrrs x6, mstateen0, x7 (re-enables C -> vsstatus.XS=Dirty, SD=1)
    core.state_mut().pc = 0x8;
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for csrrs mstateen0");
    };
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            machine::MSTATEEN0,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ]
    );

    // 4c. csrrc x6, hstateen0, x7 (disables C -> vsstatus.XS/SD cleared)
    core.state_mut().pc = 0xC;
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for csrrc hstateen0");
    };
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0
    );
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            hypervisor::HSTATEEN0,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ]
    );

    // 4d. csrrs x6, hstateen0, x7 (re-enables C -> vsstatus.XS=Dirty, SD=1) without observation
    core.state_mut().pc = 0x10;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );

    // 4e. csrrw x6, mstateen0, x0 (rd!=x0 clears C -> vsstatus.XS/SD cleared)
    core.state_mut().pc = 0x14;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0
    );
}

#[test]
fn draft_and_mixed_xs_extensions_preserve_guest_vsstatus_visibility_when_stateen_c_clear() {
    use crate::core::observation::Observation;
    use crate::ext::{CsrAccessContext, CsrWriteOutcome, ExtensionStatus};
    use crate::memory::MemoryInterface;

    const DRAFT_CSR: u16 = 0x001;
    const CUSTOM_CSR: u16 = 0x800;

    #[derive(Clone, Debug)]
    struct SimpleXsState {
        val: u64,
    }

    impl ExtensionState for SimpleXsState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }

        fn xs_status(&self) -> ExtensionStatus {
            if self.val == 0 {
                ExtensionStatus::Initial
            } else {
                ExtensionStatus::Dirty
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct SimpleXsExt {
        desc: ExtensionDescriptor,
        csr_addr: u16,
    }

    impl IsaExtension for SimpleXsExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(SimpleXsState { val: 0 })
        }

        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            if addr == self.csr_addr {
                Ok(state.as_any().downcast_ref::<SimpleXsState>().unwrap().val)
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }

        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
            if addr == self.csr_addr {
                let st = state.as_any_mut().downcast_mut::<SimpleXsState>().unwrap();
                st.val = value;
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: crate::csr::CsrSideEffects {
                        xs_status_changed: true,
                        ..crate::csr::CsrSideEffects::default()
                    },
                })
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }
    }

    let make_draft = || {
        Arc::new(SimpleXsExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("draft.xs", "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: "Zdraftxs".to_string(),
                    spec_version: "0.1".to_string(),
                    ratified: false,
                    misa_bit: None,
                },
                encodings: vec![],
                csrs: vec![CsrRange::single(DRAFT_CSR)],
                has_state: true,
                context_status: ContextStatusClass::UserCustomXs,
                program_buffer_eligible: false,
                budget: TransactionBudget::ZERO,
            },
            csr_addr: DRAFT_CSR,
        })
    };
    let make_custom = || {
        Arc::new(SimpleXsExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("custom.xs", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![],
                csrs: vec![CsrRange::single(CUSTOM_CSR)],
                has_state: true,
                context_status: ContextStatusClass::UserCustomXs,
                program_buffer_eligible: false,
                budget: TransactionBudget::ZERO,
            },
            csr_addr: CUSTOM_CSR,
        })
    };

    // 1. Draft-only: rv64ima + H + Ssstateen (mstateen0.C = 0, hstateen0.C = 0).
    //    VS-mode `csrrwi x0, 0x001, 1` must retire, dirty both mstatus.XS and vsstatus.XS,
    //    and record VSSTATUS in the commit observation.
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let csrrwi_x0_draft_1 = (u32::from(DRAFT_CSR) << 20) | (1u32 << 15) | (0b101u32 << 12) | 0x73;
    mem.lock()
        .unwrap()
        .write_word(0x0, csrrwi_x0_draft_1)
        .unwrap();
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_isa_profile(IsaProfile::Rv64ima).unwrap();
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_extensions(vec![make_draft()], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MSTATEEN0, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for VS csrrwi x0, 0x001, 1 on draft extension");
    };
    assert_eq!(core.read_csr(DRAFT_CSR).unwrap(), 1);
    assert_eq!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            DRAFT_CSR,
            machine::MSTATUS,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ]
    );

    // 2. Mixed (StandardOrDraft = Initial, Custom = Dirty) with mstateen0.C = 1, hstateen0.C = 0:
    //    host mstatus shows Dirty+SD, while guest vsstatus/sstatus shows Initial (SD=0) without
    //    leaking the inaccessible Dirty custom extension.
    let mem2 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut mixed = RiscvCore::new(mem2.clone(), mem2);
    mixed.set_isa_profile(IsaProfile::Rv64ima).unwrap();
    mixed.set_ssstateen(true).unwrap();
    mixed.set_hypervisor(true).unwrap();
    mixed
        .set_extensions(vec![make_draft(), make_custom()], CompositionRoute::Bounded)
        .unwrap();
    mixed.reset(0x0, 0x0);
    mixed
        .write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    mixed
        .write_csr_as_machine(hypervisor::HSTATEEN0, 0)
        .unwrap();
    mixed.state_mut().privilege = PrivilegeMode::Supervisor;
    mixed.state_mut().virtualized = false;
    mixed.state_mut().sync_csr_mode();
    mixed.write_csr(CUSTOM_CSR, 99).unwrap();

    assert_eq!(
        mixed.read_csr_as_machine(machine::MSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    assert_eq!(
        mixed.read_csr_as_machine(virtualization::VSSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
    mixed.state_mut().virtualized = true;
    mixed.state_mut().sync_csr_mode();
    assert_eq!(
        mixed.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );

    // Enabling hstateen0.C exposes the Dirty custom extension to guest; clearing hides it again.
    mixed
        .write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    assert_eq!(
        mixed.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_DIRTY | mstatus::SD
    );
    mixed
        .write_csr_as_machine(hypervisor::HSTATEEN0, 0)
        .unwrap();
    assert_eq!(
        mixed.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        mstatus::XS_INITIAL
    );
}

#[test]
fn combined_read_write_ext_csr_orders_read_side_effect_before_explicit_write() {
    use crate::core::observation::{Observation, VectorRegisterWrite};
    use crate::ext::{CsrAccessContext, CsrWriteOutcome};
    use crate::memory::MemoryInterface;

    const CSR_DATA: u16 = 0x800;
    const CSR_READ_COUNT: u16 = 0x801;

    #[derive(Clone, Debug)]
    struct PairedCsrState {
        data: u64,
        reads: u64,
    }

    impl ExtensionState for PairedCsrState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }

        fn observe_delta(
            &self,
            before: &dyn ExtensionState,
            csr_writes: &mut Vec<crate::csr::CsrAccess>,
            _vrf_writes: &mut Vec<VectorRegisterWrite>,
        ) {
            let Some(before) = before.as_any().downcast_ref::<PairedCsrState>() else {
                return;
            };
            if before.reads != self.reads && !csr_writes.iter().any(|c| c.addr == CSR_READ_COUNT) {
                csr_writes.push(crate::csr::CsrAccess {
                    addr: CSR_READ_COUNT,
                    old_value: Some(before.reads),
                    new_value: self.reads,
                    wrote: true,
                });
            }
            if before.data != self.data && !csr_writes.iter().any(|c| c.addr == CSR_DATA) {
                csr_writes.push(crate::csr::CsrAccess {
                    addr: CSR_DATA,
                    old_value: Some(before.data),
                    new_value: self.data,
                    wrote: true,
                });
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct PairedCsrExt {
        desc: ExtensionDescriptor,
    }

    impl IsaExtension for PairedCsrExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(PairedCsrState { data: 0, reads: 0 })
        }

        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            let st = state.as_any().downcast_ref::<PairedCsrState>().unwrap();
            match addr {
                CSR_DATA => Ok(st.data),
                CSR_READ_COUNT => Ok(st.reads),
                _ => Err(crate::csr::CsrError::InvalidAddress(addr)),
            }
        }

        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            let st = state.as_any_mut().downcast_mut::<PairedCsrState>().unwrap();
            match addr {
                CSR_DATA => {
                    st.reads += 1;
                    Ok(st.data)
                }
                CSR_READ_COUNT => Ok(st.reads),
                _ => Err(crate::csr::CsrError::InvalidAddress(addr)),
            }
        }

        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
            let st = state.as_any_mut().downcast_mut::<PairedCsrState>().unwrap();
            match addr {
                CSR_DATA => {
                    if value == 0xDEAD {
                        return Err(crate::csr::CsrError::InvalidAddress(addr));
                    }
                    st.data = value;
                    if value == 0x42 {
                        st.reads += 10;
                    }
                    Ok(CsrWriteOutcome {
                        new_value: value,
                        side_effects: crate::csr::CsrSideEffects::default(),
                    })
                }
                _ => Err(crate::csr::CsrError::InvalidAddress(addr)),
            }
        }
    }

    let ext = Arc::new(PairedCsrExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.paired", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![CsrRange::inclusive(CSR_DATA, CSR_READ_COUNT)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    // 0x0: csrrw x5, 0x800, x1 (read 0x800 increments 0x801, then write 0x800 = x1)
    let csrrw_x5_800_x1 =
        (u32::from(CSR_DATA) << 20) | (1u32 << 15) | (0b001u32 << 12) | (5u32 << 7) | 0x73;
    // 0x4: csrrw x0, 0x800, x1 (suppressed read: 0x801 NOT incremented, old_value == None)
    let csrrw_x0_800_x1 = (u32::from(CSR_DATA) << 20) | (1u32 << 15) | (0b001u32 << 12) | 0x73;
    {
        let mut g = mem.lock().unwrap();
        g.write_word(0x0, csrrw_x5_800_x1).unwrap();
        g.write_word(0x4, csrrw_x0_800_x1).unwrap();
    }

    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[1] = 0x42;

    // 1. Combined read+write records read-phase 0x801 (0->1), explicit 0x800 (0->0x42),
    //    AND write-phase 0x801 (1->11) in exact execution order.
    let tr = core.step_transition(true);
    let Some(Observation::Commit(c)) = tr.observation else {
        panic!("expected Commit for csrrw x5, 0x800, x1");
    };
    let addrs: Vec<u16> = c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        addrs,
        vec![
            CSR_READ_COUNT,
            CSR_DATA,
            CSR_READ_COUNT,
            machine::MINSTRET,
            machine::MCYCLE
        ]
    );
    assert_eq!(c.effects.csr[0].old_value, Some(0));
    assert_eq!(c.effects.csr[0].new_value, 1);
    assert_eq!(c.effects.csr[1].old_value, Some(0));
    assert_eq!(c.effects.csr[1].new_value, 0x42);
    assert_eq!(c.effects.csr[2].old_value, Some(1));
    assert_eq!(c.effects.csr[2].new_value, 11);

    // 2. Suppressed read (rd=x0) does NOT emit 0x801 and preserves old_value: None on 0x800.
    core.state_mut().regs[1] = 0x77;
    let tr2 = core.step_transition(true);
    let Some(Observation::Commit(c2)) = tr2.observation else {
        panic!("expected Commit for csrrw x0, 0x800, x1");
    };
    let addrs2: Vec<u16> = c2.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(addrs2, vec![CSR_DATA, machine::MINSTRET, machine::MCYCLE]);
    assert_eq!(c2.effects.csr[0].old_value, None);
    assert_eq!(c2.effects.csr[0].new_value, 0x77);
    assert_eq!(core.read_csr_as_machine(CSR_READ_COUNT).unwrap(), 11);

    // 3. Failing write rolls back read-phase 0x801 increment and emits no extension CSR writes.
    core.state_mut().regs[1] = 0xDEAD;
    core.state_mut().pc = 0x0;
    let tr3 = core.step_transition(true);
    let Some(Observation::Trap(t3)) = tr3.observation else {
        panic!("expected Trap when write_csr fails");
    };
    assert_eq!(core.read_csr_as_machine(CSR_READ_COUNT).unwrap(), 11);
    assert_eq!(core.read_csr_as_machine(CSR_DATA).unwrap(), 0x77);
    assert!(
        !t3.effects
            .csr
            .iter()
            .any(|w| matches!(w.addr, CSR_DATA | CSR_READ_COUNT)),
        "rolled-back write must not emit read-phase or write-phase extension CSR writes"
    );
}

#[test]
fn guest_mode_sinval_vma_and_cbo_enforce_virtualization_gates_and_suppress_denied_effects() {
    use crate::csr::{envcfg, hstatus};
    use crate::memory::MemoryInterface;

    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut g = mem.lock().unwrap();
        // 0x0: sinval.vma x0, x0 (0x1600_0073)
        g.write_word(0x0, 0x1600_0073).unwrap();
        // 0x4: cbo.zero (x5) -> imm=0x004, rs1=5, funct3=0b010, rd=0, opcode=0x0F
        g.write_word(
            0x4,
            (0x004u32 << 20) | (5u32 << 15) | (0b010u32 << 12) | 0x0F,
        )
        .unwrap();
        // 0x8: cbo.clean (x5) -> imm=0x001
        g.write_word(
            0x8,
            (0x001u32 << 20) | (5u32 << 15) | (0b010u32 << 12) | 0x0F,
        )
        .unwrap();
        // 0xC: cbo.inval (x5) -> imm=0x000
        g.write_word(0xC, (5u32 << 15) | (0b010u32 << 12) | 0x0F)
            .unwrap();
        // Sentinel bytes in cache block at 0x2000..0x2040
        g.write_dword(0x2000, 0x1122_3344_5566_7788).unwrap();
    }

    let mut core = RiscvCore::new(mem.clone(), mem.clone());
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_svinval(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MTVEC, 0x3000).unwrap();
    core.write_csr_as_machine(machine::MEDELEG, 0).unwrap();

    // 1. sinval.vma in VS: TVM=1 is ignored when VTVM=0 -> retires; VTVM=1 -> cause 22.
    core.write_csr_as_machine(machine::MSTATUS, mstatus::TVM)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATUS, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = 0x0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    core.write_csr_as_machine(hypervisor::HSTATUS, hstatus::VTVM)
        .unwrap();
    core.state_mut().pc = 0x0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));

    // sinval.vma in VU -> cause 22 (VirtualInstruction).
    core.write_csr_as_machine(hypervisor::HSTATUS, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = 0x0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));

    // 2. cbo.zero in VS: menvcfg.CBZE=0 -> cause 2 (IllegalInstruction), memory untouched.
    core.write_csr_as_machine(machine::MENVCFG, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0x2000;
    core.state_mut().pc = 0x4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert_eq!(
        mem.lock().unwrap().read_dword(0x2000).unwrap(),
        0x1122_3344_5566_7788
    );

    // 3. cbo.zero in VS: menvcfg.CBZE=1, henvcfg.CBZE=0 -> cause 22, memory untouched.
    core.write_csr_as_machine(
        machine::MENVCFG,
        envcfg::CBZE | envcfg::CBCFE | envcfg::CBIE,
    )
    .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0x2000;
    core.state_mut().pc = 0x4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));
    assert_eq!(
        mem.lock().unwrap().read_dword(0x2000).unwrap(),
        0x1122_3344_5566_7788
    );

    // 4. cbo.zero / cbo.clean / cbo.inval in VU: menvcfg+henvcfg enabled, senvcfg=0 -> cause 22
    //    (VirtualInstruction, since HS-qualified under menvcfg=1), memory untouched;
    //    enabling senvcfg allows all three to retire and zeroes 0x2000.
    core.write_csr_as_machine(
        hypervisor::HENVCFG,
        envcfg::CBZE | envcfg::CBCFE | envcfg::CBIE,
    )
    .unwrap();
    core.write_csr_as_machine(supervisor::SENVCFG, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0x2000;
    core.state_mut().pc = 0x4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(crate::core::TrapEntered {
            cause: crate::core::Trap::Exception(crate::core::ExceptionCause::VirtualInstruction),
            ..
        })
    ));
    assert_eq!(
        mem.lock().unwrap().read_dword(0x2000).unwrap(),
        0x1122_3344_5566_7788
    );

    core.write_csr_as_machine(
        supervisor::SENVCFG,
        envcfg::CBZE | envcfg::CBCFE | envcfg::CBIE,
    )
    .unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0x2000;
    for pc in [0x4u64, 0x8, 0xC] {
        core.state_mut().pc = pc;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(mem.lock().unwrap().read_dword(0x2000).unwrap(), 0);

    // 5. Direct TrapHandler::handle_trap_checked normalizes interrupt tval to 0 for HS and VS delivery.
    let mut handler = crate::core::TrapHandler::new();
    let mut state = CoreState::default();
    state.csr.set_hypervisor(true);
    state
        .csr
        .write_as_machine(machine::MIDELEG, 1 << 2)
        .unwrap();
    state.csr.write_as_machine(hypervisor::HIDELEG, 0).unwrap();
    state
        .csr
        .write_as_machine(supervisor::STVEC, 0x4000)
        .unwrap();
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.sync_csr_mode();
    handler
        .handle_trap_checked(
            crate::core::Trap::Interrupt(crate::core::InterruptCause::VirtualSupervisorSoftware),
            0x100,
            0xDEAD,
            &mut state,
        )
        .unwrap();
    assert_eq!(state.csr.read_as_machine(supervisor::STVAL).unwrap(), 0);

    state
        .csr
        .write_as_machine(hypervisor::HIDELEG, 1 << 2)
        .unwrap();
    state
        .csr
        .write_as_machine(virtualization::VSTVEC, 0x5000)
        .unwrap();
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.sync_csr_mode();
    handler
        .handle_trap_checked(
            crate::core::Trap::Interrupt(crate::core::InterruptCause::VirtualSupervisorSoftware),
            0x100,
            0xDEAD,
            &mut state,
        )
        .unwrap();
    assert_eq!(
        state.csr.read_as_machine(virtualization::VSTVAL).unwrap(),
        0
    );
}

#[test]
fn snapshot_restore_nop_and_vfmv_fs_observations_and_stale_h_read_consistency() {
    use crate::core::observation::Observation;
    use crate::ext::{CsrAccessContext, CsrWriteOutcome, ExtensionStatus};
    use crate::memory::MemoryInterface;

    const CUSTOM_U_CSR: u16 = 0x800;

    #[derive(Clone, Debug)]
    struct XsSnapState {
        val: u64,
    }

    impl ExtensionState for XsSnapState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }

        fn xs_status(&self) -> ExtensionStatus {
            if self.val == 0 {
                ExtensionStatus::Initial
            } else {
                ExtensionStatus::Dirty
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct XsSnapExt {
        desc: ExtensionDescriptor,
    }

    impl IsaExtension for XsSnapExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(XsSnapState { val: 0 })
        }

        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
            if addr == CUSTOM_U_CSR {
                state
                    .as_any_mut()
                    .downcast_mut::<XsSnapState>()
                    .unwrap()
                    .val = value;
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: crate::csr::CsrSideEffects {
                        xs_status_changed: true,
                        ..crate::csr::CsrSideEffects::default()
                    },
                })
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }
    }

    // 1. Restoring a snapshot with Initial XS while extension is Dirty must NOT fabricate
    //    MSTATUS/VSSTATUS writes on a subsequent guest NOP observation.
    let ext = Arc::new(XsSnapExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.snapxs", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![CsrRange::single(CUSTOM_U_CSR)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    mem.lock().unwrap().write_word(0x0, 0x0000_0013).unwrap(); // addi x0, x0, 0 (NOP)
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0x0, 0x0);
    core.write_csr_as_machine(machine::MSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HSTATEEN0, crate::csr::stateen::C)
        .unwrap();
    core.write_csr_as_machine(supervisor::SSCRATCH, 0xAAAA)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSCRATCH, 0xBBBB)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    let snap = core.state().clone();

    // Dirty the custom extension, then restore the earlier CoreState snapshot.
    core.write_csr(CUSTOM_U_CSR, 1).unwrap();
    *core.state_mut() = snap.clone();
    let nop_tr = core.step_transition(true);
    let Some(Observation::Commit(nop_c)) = nop_tr.observation else {
        panic!("expected Commit for guest NOP after snapshot restore");
    };
    let nop_addrs: Vec<u16> = nop_c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        nop_addrs,
        vec![machine::MINSTRET, machine::MCYCLE],
        "guest NOP after snapshot restore must not fabricate MSTATUS/VSSTATUS writes"
    );

    // 2. Disabling H then restoring a VS snapshot via state_mut() must immediately respect
    //    core.hypervisor() == false on immutable read_csr / read_csr_as_machine.
    core.set_hypervisor(false).unwrap();
    *core.state_mut() = snap;
    assert!(!core.hypervisor());
    assert!(core.read_csr_as_machine(hypervisor::HSTATUS).is_err());
    assert_eq!(
        core.read_csr_as_machine(machine::MISA).unwrap() & crate::csr::MISA_H_BIT,
        0
    );
    assert_eq!(
        core.read_csr_as_machine(supervisor::SSCRATCH).unwrap(),
        0xAAAA
    );

    // 3. VS-mode `vfmv.f.s f4, v1` with vstart=2 and FS/VS Initial must record
    //    VSTART (2->0) BEFORE MSTATUS/VSSTATUS FS Dirty BEFORE MSTATUS/VSSTATUS VS Dirty.
    let mem2 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut g = mem2.lock().unwrap();
        // 0x0: vsetvli x0, x5, e32, m1 -> 0x0102_F057
        g.write_word(0x0, 0x0102_F057).unwrap();
        // 0x4: vfmv.f.s f4, v1 -> funct6=010000, vm=1, vs2=1, vs1=0, funct3=001, vd=4, op=1010111
        let vfmv_f_s = (0b010000u32 << 26)
            | (1u32 << 25)
            | (1u32 << 20)
            | (0b001u32 << 12)
            | (4u32 << 7)
            | 0x57;
        g.write_word(0x4, vfmv_f_s).unwrap();
    }
    let mut vcore = RiscvCore::new(mem2.clone(), mem2);
    vcore.set_isa_profile(IsaProfile::Rva23U64).unwrap();
    vcore.set_hypervisor(true).unwrap();
    vcore.reset(0x0, 0x0);
    vcore
        .write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    vcore
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            mstatus::FS_INITIAL | mstatus::VS_INITIAL,
        )
        .unwrap();
    vcore.state_mut().privilege = PrivilegeMode::Supervisor;
    vcore.state_mut().virtualized = true;
    vcore.state_mut().sync_csr_mode();
    vcore.state_mut().regs[5] = 4;
    assert!(matches!(
        vcore.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    vcore
        .write_csr_as_machine(crate::ext::rvv::CSR_VSTART, 2)
        .unwrap();
    vcore
        .write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL | mstatus::VS_INITIAL)
        .unwrap();
    vcore
        .write_csr_as_machine(
            virtualization::VSSTATUS,
            mstatus::FS_INITIAL | mstatus::VS_INITIAL,
        )
        .unwrap();
    vcore.state_mut().pc = 0x4;
    let vfmv_tr = vcore.step_transition(true);
    let Some(Observation::Commit(vfmv_c)) = vfmv_tr.observation else {
        panic!("expected Commit for VS vfmv.f.s f4, v1");
    };
    let vfmv_addrs: Vec<u16> = vfmv_c.effects.csr.iter().map(|w| w.addr).collect();
    assert_eq!(
        vfmv_addrs,
        vec![
            crate::ext::rvv::CSR_VSTART,
            machine::MSTATUS,
            virtualization::VSSTATUS,
            machine::MSTATUS,
            virtualization::VSSTATUS,
            machine::MINSTRET,
            machine::MCYCLE,
        ],
        "vfmv.f.s must record VSTART(2->0) before FS dirty before VS dirty before counters"
    );
    assert_eq!(vfmv_c.effects.csr[0].old_value, Some(2));
    assert_eq!(vfmv_c.effects.csr[0].new_value, 0);

    // 4. Snapshot taken before enabling Ssstateen, then restored via state_mut() after
    //    enabling Ssstateen (with H still enabled), must immediately enforce Ssstateen
    //    on immutable read_csr (hiding custom CSR 0x800 and guest sstatus.XS/SD).
    let mem3 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let ext3 = Arc::new(XsSnapExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.snapstateen", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![CsrRange::single(CUSTOM_U_CSR)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mut score = RiscvCore::new(mem3.clone(), mem3);
    score.set_hypervisor(true).unwrap();
    score
        .set_extensions(vec![ext3], CompositionRoute::Bounded)
        .unwrap();
    score.reset(0x0, 0x0);
    score.state_mut().privilege = PrivilegeMode::Supervisor;
    score.state_mut().virtualized = true;
    score.state_mut().sync_csr_mode();
    score.write_csr(CUSTOM_U_CSR, 7).unwrap();
    let pre_stateen_snap = score.state().clone();

    score.set_ssstateen(true).unwrap();
    *score.state_mut() = pre_stateen_snap;
    assert_eq!(
        score.read_csr(CUSTOM_U_CSR),
        Err(crate::csr::CsrError::PrivilegeViolation(CUSTOM_U_CSR)),
        "immutable read_csr must enforce current core ssstateen capability after stale snapshot restore"
    );
    assert_eq!(
        score.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::XS | mstatus::SD),
        0,
        "immutable VS sstatus read must hide custom XS/SD when ssstateen is enabled with C=0"
    );

    // 5. Atomic extension rollback after mutating extension state + calling write_fpr (FP
    //    checkpoint) + returning IllegalInstruction must NOT fabricate a rollback CSR write.
    #[derive(Clone, Debug)]
    struct RollbackCsrState {
        val: u64,
    }
    impl ExtensionState for RollbackCsrState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn observe_delta(
            &self,
            before: &dyn ExtensionState,
            csr_writes: &mut Vec<crate::csr::CsrAccess>,
            _vrf_writes: &mut Vec<crate::core::observation::VectorRegisterWrite>,
        ) {
            let Some(before) = before.as_any().downcast_ref::<RollbackCsrState>() else {
                return;
            };
            if before.val != self.val {
                csr_writes.push(crate::csr::CsrAccess {
                    addr: CUSTOM_U_CSR,
                    old_value: Some(before.val),
                    new_value: self.val,
                    wrote: true,
                });
            }
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }
    #[derive(Debug)]
    struct RollbackAfterFprExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for RollbackAfterFprExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(RollbackCsrState { val: 0 })
        }
        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            if addr == CUSTOM_U_CSR {
                Ok(state
                    .as_any()
                    .downcast_ref::<RollbackCsrState>()
                    .unwrap()
                    .val)
            } else {
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.state_mut()
                .as_any_mut()
                .downcast_mut::<RollbackCsrState>()
                .unwrap()
                .val = 57;
            host.write_fpr(4, 0x1234_5678);
            Err(ExtensionExecError::Trap {
                cause: crate::core::ExceptionCause::IllegalInstruction,
                tval: Some(0x0000_000B),
            })
        }
    }
    let rb_ext = Arc::new(RollbackAfterFprExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.rbfpr", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![crate::ext::EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![CsrRange::single(CUSTOM_U_CSR)],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let mem4 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    mem4.lock().unwrap().write_word(0x0, 0x0000_000B).unwrap();
    let mut rb_core = RiscvCore::new(mem4.clone(), mem4);
    rb_core.set_isa_profile(IsaProfile::Rv64imafd).unwrap();
    rb_core.set_hypervisor(true).unwrap();
    rb_core
        .set_extensions(vec![rb_ext], CompositionRoute::Bounded)
        .unwrap();
    rb_core.reset(0x0, 0x0);
    rb_core
        .write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    rb_core
        .write_csr_as_machine(virtualization::VSSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    rb_core.state_mut().privilege = PrivilegeMode::Supervisor;
    rb_core.state_mut().virtualized = true;
    rb_core.state_mut().sync_csr_mode();
    let rb_tr = rb_core.step_transition(true);
    let Some(Observation::Trap(rb_t)) = rb_tr.observation else {
        panic!("expected Trap for rollback-after-write_fpr extension");
    };
    assert_eq!(rb_core.read_csr_as_machine(CUSTOM_U_CSR).unwrap(), 0);
    assert!(
        !rb_t.effects.csr.iter().any(|w| w.addr == CUSTOM_U_CSR),
        "atomic extension rollback after write_fpr must not fabricate CSR writes; got {:?}",
        rb_t.effects.csr
    );

    // 6. VS-mode `SRET` into VU-mode must clear `mstatus.MPRV` and record the MSTATUS clear.
    let mem5 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    mem5.lock().unwrap().write_word(0x0, 0x1020_0073).unwrap(); // sret
    let mut sret_core = RiscvCore::new(mem5.clone(), mem5);
    sret_core.set_hypervisor(true).unwrap();
    sret_core.reset(0x0, 0x0);
    sret_core
        .write_csr_as_machine(machine::MSTATUS, mstatus::MPRV)
        .unwrap();
    sret_core
        .write_csr_as_machine(virtualization::VSEPC, 0x100)
        .unwrap();
    sret_core
        .write_csr_as_machine(virtualization::VSSTATUS, 0)
        .unwrap();
    sret_core.state_mut().privilege = PrivilegeMode::Supervisor;
    sret_core.state_mut().virtualized = true;
    sret_core.state_mut().sync_csr_mode();
    let sret_tr = sret_core.step_transition(true);
    let Some(Observation::Commit(sret_c)) = sret_tr.observation else {
        panic!("expected Commit for VS sret");
    };
    assert_eq!(sret_core.state().privilege, PrivilegeMode::User);
    assert!(sret_core.state().virtualized);
    assert_eq!(sret_core.state().csr.mstatus() & mstatus::MPRV, 0);
    assert!(
        sret_c
            .effects
            .csr
            .iter()
            .any(|w| w.addr == machine::MSTATUS && (w.new_value & mstatus::MPRV) == 0),
        "VS sret clearing MPRV must record the MSTATUS transition"
    );

    // 7. Restoring an Rv64imafdc guest snapshot via state_mut() after switching core to Rv64ima
    //    must immediately reconcile ISA/extension layout on immutable read_csr / read_csr_as_machine.
    let mem6 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut isa_core = RiscvCore::new(mem6.clone(), mem6);
    isa_core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    isa_core.set_hypervisor(true).unwrap();
    isa_core.reset(0x0, 0x0);
    isa_core
        .write_csr_as_machine(machine::MSTATUS, mstatus::FS_DIRTY)
        .unwrap();
    isa_core
        .write_csr_as_machine(virtualization::VSSTATUS, mstatus::FS_DIRTY)
        .unwrap();
    isa_core.state_mut().privilege = PrivilegeMode::Supervisor;
    isa_core.state_mut().virtualized = true;
    isa_core.state_mut().sync_csr_mode();
    let fp_snap = isa_core.state().clone();

    isa_core.set_isa_profile(IsaProfile::Rv64ima).unwrap();
    *isa_core.state_mut() = fp_snap;
    assert_eq!(
        isa_core.read_csr(supervisor::SSTATUS).unwrap() & (mstatus::FS | mstatus::SD),
        0
    );
    assert_eq!(
        isa_core.read_csr(0x003),
        Err(crate::csr::CsrError::InvalidAddress(0x003))
    );
    let misa_after = isa_core.read_csr_as_machine(machine::MISA).unwrap();
    assert_eq!(misa_after & ((1 << 5) | (1 << 3) | (1 << 2)), 0);
}
