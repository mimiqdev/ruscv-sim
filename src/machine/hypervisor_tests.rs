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
    assert_eq!(mid_time, 500, "expected time == 500, got {}", mid_time);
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

#[test]
fn m6_c_vstimecmp_htimedelta_wraparound_hvip_delegation_and_priority() {
    use crate::csr::{envcfg, mstatus, supervisor, virtualization};

    const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;
    let addi_x1_1 = 0x0010_8093u32;
    let wfi = 0x1050_0073u32;
    let jal0 = 0x0000_006Fu32;

    let make_owned = || {
        let mut words = vec![addi_x1_1; 200];
        words.resize(0x400, jal0);
        words[0x400 - 1] = wfi;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let image = Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rva23S64;
        cfg.ram_size_override = Some(2 * 1024 * 1024);
        let mut owned = OwnedMachine::new(cfg, image).unwrap();
        let st = owned.state_mut();
        st.csr
            .write_as_machine(machine::PMPADDR0, ALLOW_ALL_NAPOT)
            .unwrap();
        st.csr.write_as_machine(machine::PMPCFG0, 0x1F).unwrap();
        st.csr
            .write_as_machine(machine::MENVCFG, envcfg::STCE)
            .unwrap();
        st.csr
            .write_as_machine(hypervisor::HENVCFG, envcfg::STCE)
            .unwrap();
        st.csr
            .write_as_machine(machine::MTVEC, 0x8000_0800)
            .unwrap();
        st.csr
            .write_as_machine(supervisor::STVEC, 0x8000_0800)
            .unwrap();
        st.csr
            .write_as_machine(virtualization::VSTVEC, 0x8000_0800)
            .unwrap();
        st.pc = 0x8000_0000;
        owned
    };

    // 1. Mid-batch vstimecmp compare with forward wraparound (mtime = u64::MAX - 10, htimedelta = 20 -> vtime = 9, vstimecmp = 15 -> cap at 6!).
    {
        let mut m = make_owned();
        m.enable_fast_stats();
        let start_mtime = u64::MAX - 10;
        m.test_advance_idle_jump(start_mtime - 1).unwrap();
        {
            let st = m.state_mut();
            st.csr.set_time(start_mtime - 1);
            st.csr.write_as_machine(hypervisor::HTIMEDELTA, 20).unwrap();
            st.csr
                .write_as_machine(virtualization::VSTIMECMP, 15)
                .unwrap();
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 6)
                .unwrap();
            st.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
            st.csr.set_vsstatus(mstatus::SIE);
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
        }
        let _ = m.step(false).unwrap(); // clears `edited` latch; mtime becomes start_mtime
        let turn = m.run_fast_batch(64, 0).unwrap();
        assert_eq!(
            turn.outcome.executed, 6,
            "batch must cap at vstimecmp forward wrap boundary"
        );
        assert_eq!(m.test_read_mtime().unwrap(), start_mtime + 6);
        assert_ne!(
            m.state().csr.mip() & (1 << 6),
            0,
            "VSTIP must assert at compare equality"
        );
        assert!(
            !m.test_can_run_fast_batch(),
            "takeable VSTIP must refuse next batch"
        );
        let stats = m.take_fast_stats().unwrap();
        assert_eq!(stats.timer_caps.vstimecmp, 1);
        assert_eq!(stats.execution.fast_retired_instructions_v1, 6);
    }

    // 2. Negative-offset underflow wraparound (mtime = 10, htimedelta = u64::MAX - 19 -> vtime = u64::MAX - 9, vstimecmp = u64::MAX - 4 -> cap at 5!).
    {
        let mut m = make_owned();
        m.test_advance_idle_jump(9).unwrap();
        {
            let st = m.state_mut();
            st.csr.set_time(9);
            st.csr
                .write_as_machine(hypervisor::HTIMEDELTA, u64::MAX - 19)
                .unwrap();
            st.csr
                .write_as_machine(virtualization::VSTIMECMP, u64::MAX - 4)
                .unwrap();
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 6)
                .unwrap();
            st.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
            st.csr.set_vsstatus(mstatus::SIE);
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
        }
        let _ = m.step(false).unwrap(); // clears `edited` latch; mtime becomes 10
        let turn = m.run_fast_batch(64, 0).unwrap();
        assert_eq!(
            turn.outcome.executed, 5,
            "batch must cap at negative-offset wraparound compare"
        );
        assert_ne!(m.state().csr.mip() & (1 << 6), 0);
    }

    // 3. Masked-pending vstimecmp equality + hvip injection (hideleg=1, vsstatus.SIE=0) MUST run fast,
    //    and flipping vsstatus.SIE=1 or hideleg=0 MUST immediately reject and trap with exact priority!
    {
        let mut m = make_owned();
        {
            let st = m.state_mut();
            st.csr
                .write_as_machine(virtualization::VSTIMECMP, 0)
                .unwrap(); // vtime == 0 == vstimecmp
            st.csr.write_as_machine(hypervisor::HVIP, 1 << 2).unwrap(); // injected VSSIP
            st.csr
                .write_as_machine(hypervisor::HIDELEG, (1 << 2) | (1 << 6) | (1 << 10))
                .unwrap();
            st.csr
                .write_as_machine(machine::MIE, (1 << 2) | (1 << 6) | (1 << 10))
                .unwrap();
            st.csr.set_vsstatus(0);
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
        }
        assert!(
            m.test_can_run_fast_batch(),
            "masked-pending VS interrupts must allow fast batch"
        );
        let _ = m.step(false).unwrap(); // clears `edited` latch
        let out = m.run_fast_batch(16, 0).unwrap();
        assert_eq!(out.outcome.executed, 16);
        drop(out);

        // Unmask in VS -> rejects and takes VSSI (2) over VSTI (6) -> vscause == 1 | (1<<63).
        m.state_mut().csr.set_vsstatus(mstatus::SIE);
        assert!(!m.test_can_run_fast_batch());
        let _ = m.step(false).unwrap();
        assert_eq!(
            m.state()
                .csr
                .read_as_machine(virtualization::VSCAUSE)
                .unwrap(),
            (1u64 << 63) | 1
        );

        // Add VSEI (10) -> outranks VSSI (2) and VSTI (6) -> vscause == 9 | (1<<63).
        {
            let st = m.state_mut();
            st.csr
                .write_as_machine(hypervisor::HVIP, (1 << 2) | (1 << 10))
                .unwrap();
            st.pc = 0x8000_0000;
            st.csr.set_vsstatus(mstatus::SIE);
        }
        let _ = m.step(false).unwrap();
        assert_eq!(
            m.state()
                .csr
                .read_as_machine(virtualization::VSCAUSE)
                .unwrap(),
            (1u64 << 63) | 9
        );

        // HS-targeted (hideleg=0) outranks VS-targeted even when vsstatus.SIE=1.
        {
            let st = m.state_mut();
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                .unwrap();
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
            st.csr.set_vsstatus(mstatus::SIE);
            st.pc = 0x8000_0000;
        }
        let _ = m.step(false).unwrap();
        assert!(
            !m.state().virtualized,
            "HS-targeted VSSI must trap out of V=1 to HS"
        );
        assert_eq!(
            m.state().csr.read_as_machine(supervisor::SCAUSE).unwrap(),
            (1u64 << 63) | 2
        );

        // M-targeted (LCOFI with mideleg[13]=0) outranks HS-targeted VSSI in V=1.
        {
            let st = m.state_mut();
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
            st.csr.write_as_machine(machine::MIDELEG, 0).unwrap();
            st.csr
                .write_as_machine(machine::MIE, (1 << 2) | (1 << 13))
                .unwrap();
            st.csr.write_as_machine(machine::MIP, 1 << 13).unwrap();
            st.pc = 0x8000_0000;
        }
        let _ = m.step(false).unwrap();
        assert_eq!(m.state().privilege, PrivilegeMode::Machine);
        assert!(!m.state().virtualized);
        assert_eq!(
            m.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            (1u64 << 63) | 13
        );
    }

    // 4. Masked-pending negative-offset wraparound (vtime >= vstimecmp at entry, wraps 1 -> 0 -> 1 inside batch).
    {
        let mut m = make_owned();
        m.test_advance_idle_jump(9).unwrap();
        {
            let st = m.state_mut();
            st.csr.set_time(9);
            st.csr
                .write_as_machine(hypervisor::HTIMEDELTA, u64::MAX - 19)
                .unwrap(); // vtime = u64::MAX - 9
            st.csr
                .write_as_machine(virtualization::VSTIMECMP, 5)
                .unwrap(); // vtime >= vstimecmp (VSTIP=1)
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 6)
                .unwrap();
            st.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
            st.csr.set_vsstatus(0); // masked!
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
        }
        let _ = m.step(false).unwrap(); // clears `edited` latch; mtime becomes 10
                                        // Step 12: mtime = 22, vtime = 2 < 5 -> VSTIP drops 1 -> 0 cleanly!
        let turn1 = m.run_fast_batch(12, 0).unwrap();
        assert_eq!(turn1.outcome.executed, 12);
        drop(turn1);
        assert_eq!(
            m.state().csr.mip() & (1 << 6),
            0,
            "VSTIP must clear after wrap below vstimecmp"
        );
        // Next batch caps at delta = 5 - 2 = 3!
        let turn2 = m.run_fast_batch(16, 0).unwrap();
        assert_eq!(turn2.outcome.executed, 3);
        assert_ne!(
            m.state().csr.mip() & (1 << 6),
            0,
            "VSTIP must re-assert at vtime == 5"
        );
    }

    // 5. Genuine VS-mode (V = 1) WFI idle jump (settle_wait) wakes at vstimecmp with
    //    htimedelta wraparound (mtime = 100, htimedelta = u64::MAX - 49 -> wrapped vtime = 50,
    //    vstimecmp = 120 -> delta = 70), asserting exact mtime, wfi_idle_jumps,
    //    wfi_idle_jump_ticks, and zero fast_retired_instructions_v1 (single-step
    //    executor v1_turns is populated by src/executor/native.rs, not OwnedMachine::step).
    {
        let mut m = make_owned();
        m.enable_fast_stats();
        m.test_advance_idle_jump(100).unwrap();
        {
            let st = m.state_mut();
            st.pc = 0x8000_0000 + (0x400 - 1) * 4;
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
            st.csr.set_time(100);
            st.csr
                .write_as_machine(hypervisor::HTIMEDELTA, u64::MAX - 49)
                .unwrap(); // vtime = 50
            st.csr
                .write_as_machine(virtualization::VSTIMECMP, 120)
                .unwrap(); // delta = 70
            st.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 6)
                .unwrap();
            st.csr.set_vsstatus(mstatus::SIE);
        }
        let _ = m.step(false).unwrap();
        let settlement = m.test_settle_wait();
        assert_eq!(settlement, WaitSettlement::Jumped);
        let woke_mtime = m.test_read_mtime().unwrap();
        assert_eq!(woke_mtime.wrapping_add(u64::MAX - 49), 120);
        // Next step observes VSTI pending inside V=1 and delivers to vstvec.
        let _ = m.step(false).unwrap();
        assert!(m.state().virtualized);
        assert_eq!(m.state().pc, 0x8000_0800);
        assert_eq!(
            m.state()
                .csr
                .read_as_machine(virtualization::VSCAUSE)
                .unwrap(),
            (1u64 << 63) | 5
        );
        let stats = m.take_fast_stats().unwrap();
        assert_eq!(stats.execution.wfi_idle_jumps, 1);
        assert_eq!(stats.execution.wfi_idle_jump_ticks, woke_mtime - 101);
        assert_eq!(stats.execution.fast_retired_instructions_v1, 0);
    }

    // 6. Masked-pending VSEI (hvip.VSEIP=1, hideleg[10]=1, mie[10]=1, vsstatus.SIE=0)
    //    MUST admit fast batching; unmasking vsstatus.SIE=1 delivers VSEI immediately.
    {
        let mut m = make_owned();
        m.enable_fast_stats();
        {
            let st = m.state_mut();
            st.csr.write_as_machine(hypervisor::HVIP, 1 << 10).unwrap();
            st.csr
                .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                .unwrap();
            st.csr.write_as_machine(machine::MIE, 1 << 10).unwrap();
            st.csr.set_vsstatus(0); // masked
            st.privilege = PrivilegeMode::Supervisor;
            st.csr.set_privilege(PrivilegeMode::Supervisor);
            st.virtualized = true;
            st.csr.set_virtualized(true);
        }
        assert!(
            m.test_can_run_fast_batch(),
            "masked-pending VSEI must admit fast batching"
        );
        let _ = m.step(false).unwrap(); // clears `edited` latch
        let out = m.run_fast_batch(16, 0).unwrap();
        assert_eq!(out.outcome.executed, 16);
        drop(out);
        m.state_mut().csr.set_vsstatus(mstatus::SIE);
        assert!(
            !m.test_can_run_fast_batch(),
            "unmasked VSEI must reject fast batching"
        );
        let _ = m.step(false).unwrap();
        assert_eq!(m.state().pc, 0x8000_0800);
        assert_eq!(
            m.state()
                .csr
                .read_as_machine(virtualization::VSCAUSE)
                .unwrap(),
            (1u64 << 63) | 9
        );
        let stats = m.take_fast_stats().unwrap();
        assert_eq!(stats.execution.fast_retired_instructions_v1, 16);
    }

    // 7. Fast-vs-single-step parity at VSTI, VSSI, VSEI, and competing M/HS/VS interrupt
    //    delivery boundaries, including modeled time (platform_mtime) and machine-level
    //    fast accounting (executor-level single-step v1_turns is tracked in src/executor/native.rs).
    for (label, setup_fn, run_limit, expect_v, expect_priv, expect_cause_csr, expect_cause) in [
        (
            "parity_vsti_cap",
            (|m: &mut OwnedMachine| {
                let st = m.state_mut();
                st.csr
                    .write_as_machine(virtualization::VSTIMECMP, 10)
                    .unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 6)
                    .unwrap();
                st.csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
                st.csr.set_vsstatus(mstatus::SIE);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            }) as fn(&mut OwnedMachine),
            12u64,
            true,
            PrivilegeMode::Supervisor,
            virtualization::VSCAUSE,
            (1u64 << 63) | 5,
        ),
        (
            "parity_vssi_delivery",
            |m: &mut OwnedMachine| {
                let st = m.state_mut();
                st.csr.write_as_machine(hypervisor::HVIP, 1 << 2).unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 2)
                    .unwrap();
                st.csr.write_as_machine(machine::MIE, 1 << 2).unwrap();
                st.csr.set_vsstatus(0);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            },
            8u64,
            true,
            PrivilegeMode::Supervisor,
            virtualization::VSCAUSE,
            (1u64 << 63) | 1,
        ),
        (
            "parity_vsei_delivery",
            |m: &mut OwnedMachine| {
                let st = m.state_mut();
                st.csr.write_as_machine(hypervisor::HVIP, 1 << 10).unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                    .unwrap();
                st.csr.write_as_machine(machine::MIE, 1 << 10).unwrap();
                st.csr.set_vsstatus(0);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            },
            8u64,
            true,
            PrivilegeMode::Supervisor,
            virtualization::VSCAUSE,
            (1u64 << 63) | 9,
        ),
        (
            "parity_competing_m_hs_vs_irq",
            |m: &mut OwnedMachine| {
                let st = m.state_mut();
                // Write MIP before HVIP because writing MIP aliases/clears hvip.VSSIP (bit 2).
                st.csr.write_as_machine(machine::MIP, 1 << 13).unwrap();
                st.csr
                    .write_as_machine(hypervisor::HVIP, (1 << 2) | (1 << 10))
                    .unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                    .unwrap();
                st.csr.write_as_machine(machine::MIDELEG, 0).unwrap();
                st.csr
                    .write_as_machine(machine::MIE, (1 << 2) | (1 << 10) | (1 << 13))
                    .unwrap();
                // Enable VS interrupts so M, HS, and VS tiers are simultaneously takeable.
                st.csr.set_vsstatus(mstatus::SIE);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            },
            1u64,
            false,
            PrivilegeMode::Machine,
            machine::MCAUSE,
            (1u64 << 63) | 13,
        ),
        (
            "parity_competing_hs_over_vs_irq",
            |m: &mut OwnedMachine| {
                let st = m.state_mut();
                // Write MIP before HVIP so hvip.VSSIP (bit 2) stays set for HS-mode delivery.
                st.csr.write_as_machine(machine::MIP, 1 << 13).unwrap();
                st.csr
                    .write_as_machine(hypervisor::HVIP, (1 << 2) | (1 << 10))
                    .unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                    .unwrap();
                st.csr.write_as_machine(machine::MIDELEG, 0).unwrap();
                // Mask M-mode LCOFI (mie[13]=0) while HS (VSSI) and VS (VSEI) remain takeable.
                st.csr
                    .write_as_machine(machine::MIE, (1 << 2) | (1 << 10))
                    .unwrap();
                st.csr.set_vsstatus(mstatus::SIE);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            },
            1u64,
            false,
            PrivilegeMode::Supervisor,
            supervisor::SCAUSE,
            (1u64 << 63) | 2,
        ),
        (
            "parity_competing_vs_when_m_hs_masked",
            |m: &mut OwnedMachine| {
                let st = m.state_mut();
                st.csr.write_as_machine(machine::MIP, 1 << 13).unwrap();
                st.csr
                    .write_as_machine(hypervisor::HVIP, (1 << 2) | (1 << 10))
                    .unwrap();
                st.csr
                    .write_as_machine(hypervisor::HIDELEG, 1 << 10)
                    .unwrap();
                st.csr.write_as_machine(machine::MIDELEG, 0).unwrap();
                // Mask both M-mode LCOFI (mie[13]=0) and HS-targeted VSSI (mie[2]=0).
                st.csr.write_as_machine(machine::MIE, 1 << 10).unwrap();
                st.csr.set_vsstatus(mstatus::SIE);
                st.privilege = PrivilegeMode::Supervisor;
                st.csr.set_privilege(PrivilegeMode::Supervisor);
                st.virtualized = true;
                st.csr.set_virtualized(true);
            },
            1u64,
            true,
            PrivilegeMode::Supervisor,
            virtualization::VSCAUSE,
            (1u64 << 63) | 9,
        ),
    ] {
        let mut fm = make_owned();
        let mut sm = make_owned();
        fm.enable_fast_stats();
        setup_fn(&mut fm);
        setup_fn(&mut sm);
        let mut f_turns = 0u64;
        let mut s_turns = 0u64;
        let mut f_fast_retired = 0u64;
        if label == "parity_vsti_cap" {
            // Clear `edited` latch on both, then fast runs capped batch vs single-step.
            let _ = fm.step(false).unwrap();
            let _ = sm.step(false).unwrap();
            f_turns += 1;
            s_turns += 1;
            let out = fm.run_fast_batch(run_limit, 0).unwrap();
            let n = out.outcome.executed;
            drop(out);
            f_turns += n;
            f_fast_retired += n;
            for _ in 0..n {
                let _ = sm.step(false).unwrap();
                s_turns += 1;
            }
            // Now take the pending VSTI on both.
            assert!(
                !fm.test_can_run_fast_batch(),
                "{label}: VSTI must stop fast batch"
            );
            let _ = fm.step(false).unwrap();
            let _ = sm.step(false).unwrap();
            f_turns += 1;
            s_turns += 1;
        } else if label.starts_with("parity_competing_") {
            assert!(
                !fm.test_can_run_fast_batch(),
                "{label}: takeable interrupt must reject"
            );
            let _ = fm.step(false).unwrap();
            let _ = sm.step(false).unwrap();
            f_turns += 1;
            s_turns += 1;
        } else {
            // Masked-pending VSSI/VSEI: run fast batch while masked, unmask SIE, deliver on both.
            let _ = fm.step(false).unwrap();
            let _ = sm.step(false).unwrap();
            f_turns += 1;
            s_turns += 1;
            let out = fm.run_fast_batch(run_limit, 0).unwrap();
            assert_eq!(
                out.outcome.executed, run_limit,
                "{label}: masked batch must retire"
            );
            drop(out);
            f_turns += run_limit;
            f_fast_retired += run_limit;
            for _ in 0..run_limit {
                let _ = sm.step(false).unwrap();
                s_turns += 1;
            }
            fm.state_mut().csr.set_vsstatus(mstatus::SIE);
            sm.state_mut().csr.set_vsstatus(mstatus::SIE);
            assert!(
                !fm.test_can_run_fast_batch(),
                "{label}: unmasked IRQ must reject"
            );
            let _ = fm.step(false).unwrap();
            let _ = sm.step(false).unwrap();
            f_turns += 1;
            s_turns += 1;
        }
        assert_eq!(f_turns, s_turns, "{label}: turn count mismatch");
        assert_eq!(fm.state().pc, sm.state().pc, "{label}: pc mismatch");
        assert_eq!(fm.state().pc, 0x8000_0800, "{label}: expected trap vector");
        assert_eq!(fm.state().virtualized, expect_v, "{label}: V mismatch");
        assert_eq!(fm.state().virtualized, sm.state().virtualized);
        assert_eq!(fm.state().privilege, expect_priv, "{label}: priv mismatch");
        assert_eq!(fm.state().privilege, sm.state().privilege);
        assert_eq!(fm.state().regs, sm.state().regs, "{label}: GPR mismatch");
        assert_eq!(
            fm.test_read_mtime().unwrap(),
            sm.test_read_mtime().unwrap(),
            "{label}: modeled mtime mismatch"
        );
        assert_eq!(
            fm.state().csr.read_as_machine(expect_cause_csr).unwrap(),
            expect_cause,
            "{label}: wrong trap cause"
        );
        assert_eq!(
            fm.state().csr.read_as_machine(expect_cause_csr),
            sm.state().csr.read_as_machine(expect_cause_csr),
            "{label}: cause CSR mismatch"
        );
        let stats = fm.take_fast_stats().unwrap();
        assert_eq!(
            stats.execution.fast_retired_instructions_v1, f_fast_retired,
            "{label}: machine-level fast V=1 retired count mismatch"
        );
        // At OwnedMachine level, only fast-batch retirements increment execution.v1_turns;
        // executor-level completed guest turns (including single-step turns) are populated
        // by src/executor/native.rs.
        assert_eq!(
            stats.execution.v1_turns, f_fast_retired,
            "{label}: OwnedMachine fast-only v1_turns mismatch"
        );
    }
}
