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
        core.read_csr(0x800).unwrap(),
        0xCAFE_BABE,
        "enabling hypervisor in-place must preserve live ext_states"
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

    // In V=0 (bare/unobserved), fast batch eligibility is allowed; in V=1, forced single-step.
    assert!(core.can_run_fast_batch());
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.sync_csr_extension_metadata();
    assert!(!core.can_run_fast_batch());
    assert!(!core.software_tlb_enabled());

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

    // VSEI beats VSSI, VSTI, and LCOFI when vsstatus.SIE == 1.
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorExternal)
    );
    // When vsstatus.SIE == 0 in VS-mode, VS interrupts are masked, so HS LCOFI is taken!
    core.write_csr_as_machine(virtualization::VSSTATUS, 0)
        .unwrap();
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::LocalCounterOverflow)
    );
    // In VU-mode, VS interrupts are always enabled regardless of vsstatus.SIE.
    core.state_mut().privilege = PrivilegeMode::User;
    assert_eq!(
        core.accepted_interrupt(),
        Some(InterruptCause::VirtualSupervisorExternal)
    );
    // When V == false, VS-level interrupts (2, 6, 10) are never taken even if hideleg == 0.
    core.state_mut().virtualized = false;
    core.sync_csr_extension_metadata();
    core.write_csr_as_machine(hypervisor::HIDELEG, 0).unwrap();
    core.write_csr_as_machine(machine::MIP, (1 << 10) | (1 << 2) | (1 << 6))
        .unwrap();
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
