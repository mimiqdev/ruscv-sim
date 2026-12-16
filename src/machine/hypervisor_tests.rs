use super::*;
use crate::core::PrivilegeMode;
use crate::csr::{hypervisor, machine, mstatus, supervisor, virtualization, MISA_H_BIT};
use crate::elf::LoadImage;
use crate::isa::IsaProfile;
use std::sync::Arc;

#[test]
fn owned_machine_and_set_hart_state_sync_and_sanitize_hypervisor() {
    let image =
        Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &[0x13, 0, 0, 0]).unwrap());

    // Hypervisor defaults to false across all existing presets.
    for isa in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
        IsaProfile::Rva23U64,
    ] {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = isa;
        let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
        assert!(!owned.hypervisor());
        assert!(!isa.default_hypervisor());
    }

    let enabled_cfg = MachineConfig::new(PlatformKind::Native).with_hypervisor(true);
    let mut owned = OwnedMachine::new(enabled_cfg, image.clone()).unwrap();
    assert!(owned.hypervisor());
    assert_ne!(owned.read_csr(machine::MISA).unwrap() & MISA_H_BIT, 0);
    owned.write_csr(hypervisor::HTIMEDELTA, 12345).unwrap();
    assert_eq!(owned.read_csr(hypervisor::HTIMEDELTA).unwrap(), 12345);

    owned.fresh_reset().unwrap();
    assert!(owned.hypervisor());
    assert_eq!(owned.read_csr(hypervisor::HTIMEDELTA).unwrap(), 0);

    // Machine::set_hart_state must sanitize virtualized and all H/VS CSRs when importing into !hypervisor.
    let src_machine = Machine::new(MachineConfig::new(PlatformKind::Native).with_hypervisor(true));
    src_machine.install(image.clone()).unwrap();
    src_machine
        .write_csr_as_machine(machine::MSTATUS, mstatus::MPV | mstatus::GVA)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(hypervisor::HTIMEDELTA, 0x9999)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(virtualization::VSTIMECMP, 0x8888)
        .unwrap()
        .unwrap();
    let mut imported = src_machine.inspect().unwrap().hart;
    imported.privilege = PrivilegeMode::Supervisor;
    imported.virtualized = true;

    let disabled_machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    disabled_machine.install(image.clone()).unwrap();
    disabled_machine.set_hart_state(imported.clone()).unwrap();
    let after = disabled_machine.inspect().unwrap().hart;
    assert!(!after.virtualized);
    assert!(!after.csr.hypervisor());
    assert_eq!(after.csr.mstatus() & (mstatus::MPV | mstatus::GVA), 0);
    assert_eq!(after.csr.htimedelta(), 0);
    assert_eq!(after.csr.vstimecmp(), u64::MAX);

    // Importing into a hypervisor-enabled machine keeps virtualized (for S/U) & H/VS CSRs.
    let enabled_machine =
        Machine::new(MachineConfig::new(PlatformKind::Native).with_hypervisor(true));
    enabled_machine.install(image).unwrap();
    enabled_machine.set_hart_state(imported).unwrap();
    let after_en = enabled_machine.inspect().unwrap().hart;
    assert!(after_en.virtualized);
    assert!(after_en.csr.hypervisor());
    assert_eq!(after_en.csr.htimedelta(), 0x9999);
    assert_eq!(after_en.csr.vstimecmp(), 0x8888);

    // Importing a CoreState whose csr.virtualized() was out of sync (false) while
    // state.privilege == Supervisor && state.virtualized == true into a hypervisor-enabled
    // Machine must sync csr.virtualized() immediately.
    let mut stale_src = src_machine.inspect().unwrap().hart;
    stale_src.privilege = PrivilegeMode::Supervisor;
    stale_src.virtualized = true;
    stale_src
        .csr
        .write_as_machine(supervisor::SSCRATCH, 0x1111)
        .unwrap();
    stale_src
        .csr
        .write_as_machine(virtualization::VSSCRATCH, 0x2222)
        .unwrap();
    stale_src.csr.set_privilege(PrivilegeMode::Supervisor);
    stale_src.csr.set_virtualized(false);
    assert!(!stale_src.csr.virtualized());
    enabled_machine.set_hart_state(stale_src).unwrap();
    let synced = enabled_machine.inspect().unwrap().hart;
    assert!(synced.virtualized);
    assert!(synced.csr.hypervisor());
    assert!(synced.csr.virtualized());
    assert_eq!(synced.csr.read(supervisor::SSCRATCH).unwrap(), 0x2222);
}

#[test]
fn vstimecmp_with_htimedelta_wakes_wfi_at_exact_tick() {
    let wfi_word: u32 = 0x1050_0073;
    let nop_word: u32 = 0x0000_0013;
    let mut code = Vec::new();
    code.extend_from_slice(&wfi_word.to_le_bytes());
    code.extend_from_slice(&nop_word.to_le_bytes());
    let image = Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &code).unwrap());

    let mut cfg = MachineConfig::new(PlatformKind::Native).with_hypervisor(true);
    cfg.quantum = 0;
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    let mut state = machine.inspect().unwrap().hart;
    state.privilege = PrivilegeMode::Supervisor;
    state.virtualized = true;
    state.csr.set_hypervisor(true);
    state.csr.set_privilege(PrivilegeMode::Supervisor);
    state.csr.set_virtualized(true);
    state
        .csr
        .write_as_machine(machine::MENVCFG, crate::csr::envcfg::STCE)
        .unwrap();
    state
        .csr
        .write_as_machine(hypervisor::HENVCFG, crate::csr::envcfg::STCE)
        .unwrap();
    state
        .csr
        .write_as_machine(hypervisor::HTIMEDELTA, 1000)
        .unwrap();
    state
        .csr
        .write_as_machine(virtualization::VSTIMECMP, 1500)
        .unwrap();
    state.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
    state
        .csr
        .write_as_machine(hypervisor::HIDELEG, 1 << 6)
        .unwrap();
    state
        .csr
        .write_as_machine(virtualization::VSSTATUS, mstatus::SIE)
        .unwrap();
    state
        .csr
        .write_as_machine(virtualization::VSTVEC, 0x8000_0100)
        .unwrap();
    machine.set_hart_state(state).unwrap();

    machine.resume().unwrap();
    // First step executes WFI and enters waiting state; settle_wait jumps mtime to 500 (= 1500 - 1000).
    let _ = machine.step(false).unwrap();
    let settled = machine.settle_wait().unwrap();
    assert_eq!(settled, WaitSettlement::Jumped);
    let mid = machine.inspect().unwrap().hart;
    let mid_time = mid
        .csr
        .read_as_machine(crate::csr::unprivileged::TIME)
        .unwrap();
    assert!(mid_time >= 500, "expected time >= 500, got {}", mid_time);
    // Next step observes VSTI pending (time 500 + htimedelta 1000 >= 1500) and traps to vstvec.
    let _ = machine.step(false).unwrap();
    let after = machine.inspect().unwrap().hart;
    assert_eq!(after.pc, 0x8000_0100);
    assert!(after.virtualized);
    assert_eq!(
        after
            .csr
            .architectural_value(crate::csr::supervisor::SCAUSE),
        (1u64 << 63) | 5
    );
}

#[test]
fn same_machine_set_hart_state_preserves_masked_henvcfg_hstateen_and_sstateen() {
    use crate::csr::{envcfg, stateen};
    use crate::ext::{
        ContextStatusClass, CsrAccessContext, CsrRange, CsrWriteOutcome, ExtensionClass,
        ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
        ExtensionInstruction, ExtensionState, IsaExtension, TransactionBudget,
    };
    use std::any::Any;

    #[derive(Debug, Clone)]
    struct DummyState;
    impl ExtensionState for DummyState {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
    }

    #[derive(Debug)]
    struct CustomCsrExt(ExtensionDescriptor);
    impl IsaExtension for CustomCsrExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(DummyState)
        }
        fn inspect_csr(
            &self,
            _state: &dyn ExtensionState,
            _addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, crate::csr::CsrError> {
            Ok(0)
        }
        fn write_csr(
            &self,
            _state: &mut dyn ExtensionState,
            _addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
            Ok(CsrWriteOutcome {
                new_value: value,
                side_effects: Default::default(),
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

    let custom_ext = Arc::new(CustomCsrExt(ExtensionDescriptor {
        id: ExtensionId::new("custom.stateen_roundtrip", "1.0"),
        class: ExtensionClass::Custom,
        encodings: Vec::new(),
        csrs: vec![CsrRange::single(0x800)],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));

    let image =
        Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &[0x13, 0, 0, 0]).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_ssstateen(true)
        .with_hypervisor(true);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.extensions = vec![custom_ext];

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();

    // Enable menvcfg.{STCE,PBMTE} and mstateen0..3, then program henvcfg, hstateen0..3, sstateen0.
    machine
        .write_csr_as_machine(machine::MENVCFG, envcfg::STCE | envcfg::PBMTE)
        .unwrap()
        .unwrap();
    machine
        .write_csr_as_machine(hypervisor::HENVCFG, envcfg::STCE | envcfg::PBMTE)
        .unwrap()
        .unwrap();
    machine
        .write_csr_as_machine(
            machine::MSTATEEN0,
            stateen::SE0 | stateen::ENVCFG | stateen::C,
        )
        .unwrap()
        .unwrap();
    for addr in [machine::MSTATEEN1, machine::MSTATEEN2, machine::MSTATEEN3] {
        machine
            .write_csr_as_machine(addr, stateen::SE_HIGH)
            .unwrap()
            .unwrap();
    }
    machine
        .write_csr_as_machine(
            hypervisor::HSTATEEN0,
            stateen::SE0 | stateen::ENVCFG | stateen::C,
        )
        .unwrap()
        .unwrap();
    for addr in [
        hypervisor::HSTATEEN1,
        hypervisor::HSTATEEN2,
        hypervisor::HSTATEEN3,
    ] {
        machine
            .write_csr_as_machine(addr, stateen::SE_HIGH)
            .unwrap()
            .unwrap();
    }
    machine
        .write_csr_as_machine(supervisor::SSTATEEN0, stateen::C)
        .unwrap()
        .unwrap();

    // Temporarily mask all of them at M-level (menvcfg = 0, mstateen0..3 = 0).
    machine
        .write_csr_as_machine(machine::MENVCFG, 0)
        .unwrap()
        .unwrap();
    for addr in [
        machine::MSTATEEN0,
        machine::MSTATEEN1,
        machine::MSTATEEN2,
        machine::MSTATEEN3,
    ] {
        machine.write_csr_as_machine(addr, 0).unwrap().unwrap();
    }
    assert_eq!(
        machine
            .read_csr_as_machine(hypervisor::HENVCFG)
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        machine
            .read_csr_as_machine(hypervisor::HSTATEEN0)
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        machine
            .read_csr_as_machine(supervisor::SSTATEEN0)
            .unwrap()
            .unwrap(),
        0
    );

    // Round-trip through inspect().hart -> set_hart_state().
    let snap = machine.inspect().unwrap().hart;
    machine.set_hart_state(snap).unwrap();

    // Re-enable menvcfg and mstateen0..3: all masked backing bits must still be intact!
    machine
        .write_csr_as_machine(machine::MENVCFG, envcfg::STCE | envcfg::PBMTE)
        .unwrap()
        .unwrap();
    machine
        .write_csr_as_machine(
            machine::MSTATEEN0,
            stateen::SE0 | stateen::ENVCFG | stateen::C,
        )
        .unwrap()
        .unwrap();
    for addr in [machine::MSTATEEN1, machine::MSTATEEN2, machine::MSTATEEN3] {
        machine
            .write_csr_as_machine(addr, stateen::SE_HIGH)
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        machine
            .read_csr_as_machine(hypervisor::HENVCFG)
            .unwrap()
            .unwrap(),
        envcfg::STCE | envcfg::PBMTE
    );
    assert_eq!(
        machine
            .read_csr_as_machine(hypervisor::HSTATEEN0)
            .unwrap()
            .unwrap(),
        stateen::SE0 | stateen::ENVCFG | stateen::C
    );
    for addr in [
        hypervisor::HSTATEEN1,
        hypervisor::HSTATEEN2,
        hypervisor::HSTATEEN3,
    ] {
        assert_eq!(
            machine.read_csr_as_machine(addr).unwrap().unwrap(),
            stateen::SE_HIGH
        );
    }
    assert_eq!(
        machine
            .read_csr_as_machine(supervisor::SSTATEEN0)
            .unwrap()
            .unwrap(),
        stateen::C
    );
}
