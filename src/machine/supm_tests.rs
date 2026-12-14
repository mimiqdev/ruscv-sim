use super::*;
use crate::core::PrivilegeMode;
use crate::csr::{envcfg, machine, mstatus, supervisor, SATP_MODE_SV39, SATP_MODE_SV48};
use crate::executor::observation_fixture as elf;
use crate::isa::IsaProfile;

const BASE: u64 = 0x8000_0000;
const PAGE: u64 = 0x1000;
const RAM_SIZE: usize = 0x20_0000;
const PROG_PA: u64 = 0x8000_0000;
const DATA_LO_PA: u64 = 0x8002_0000;
const DATA_HI_PA: u64 = 0x8002_1000;
const ROOT_PPN: u64 = 0x80010;
const L2_LO_PPN: u64 = 0x80011;
const L1_LO_PPN: u64 = 0x80012;
const L0_LO_PPN: u64 = 0x80013;
const L2_HI_PPN: u64 = 0x80014;
const L1_HI_PPN: u64 = 0x80015;
const L0_HI_PPN: u64 = 0x80016;

mod pte_flag {
    pub const V: u64 = 1 << 0;
    pub const R: u64 = 1 << 1;
    pub const W: u64 = 1 << 2;
    pub const X: u64 = 1 << 3;
    pub const U: u64 = 1 << 4;
    pub const A: u64 = 1 << 6;
    pub const D: u64 = 1 << 7;
}

fn encode_words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn nop() -> u32 {
    0x0000_0013
}

fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sd(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
}

fn addi(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x13
}

fn add(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x33
}

fn blt(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3f;
    let b4_1 = (imm >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b100 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn csrw(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (1 << 12) | 0x73
}

#[test]
fn owned_machine_pointer_masking_defaults_and_overrides() {
    let image =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &elf::nop().to_le_bytes()).unwrap());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
    assert!(!owned.pointer_masking());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
    assert!(!owned.pointer_masking());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23U64;
    let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
    assert!(owned.pointer_masking());

    let mut cfg = MachineConfig::new(PlatformKind::Native).with_pointer_masking(true);
    cfg.isa = IsaProfile::Rv64ima;
    let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
    assert!(owned.pointer_masking());

    let mut cfg = MachineConfig::new(PlatformKind::Native).with_pointer_masking(false);
    cfg.isa = IsaProfile::Rva23U64;
    let owned = OwnedMachine::new(cfg, image).unwrap();
    assert!(!owned.pointer_masking());
}

#[test]
fn set_hart_state_syncs_pointer_masking_and_clears_pmm_when_disabled() {
    let image =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &elf::nop().to_le_bytes()).unwrap());

    let mut src_cfg = MachineConfig::new(PlatformKind::Native).with_pointer_masking(true);
    src_cfg.isa = IsaProfile::Rva23Scalar;
    let src_machine = Machine::new(src_cfg);
    src_machine.install(image.clone()).unwrap();
    let mut imported = src_machine.inspect().unwrap().hart;
    imported
        .csr
        .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    imported
        .csr
        .write_as_machine(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    let prev_epoch = imported.csr.translation_epoch();

    // Target machine has pointer_masking = false: importing must reset capability & zero PMM.
    let mut dst_cfg = MachineConfig::new(PlatformKind::Native).with_pointer_masking(false);
    dst_cfg.isa = IsaProfile::Rva23Scalar;
    let dst_machine = Machine::new(dst_cfg);
    dst_machine.install(image).unwrap();
    dst_machine.set_hart_state(imported).unwrap();

    let after = dst_machine.inspect().unwrap().hart;
    assert!(!after.csr.pointer_masking());
    assert_eq!(
        after.csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        after.csr.read_as_machine(supervisor::SENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert!(after.csr.translation_epoch() > prev_epoch);
}

#[test]
fn set_hart_state_cross_isa_preserves_or_clears_pmm_with_epoch_bump() {
    let image =
        Arc::new(LoadImage::from_raw_binary(BASE, BASE, &elf::nop().to_le_bytes()).unwrap());

    // Source state originates from Rva23U64 with non-zero PMM in both menvcfg and senvcfg.
    let mut src_cfg = MachineConfig::new(PlatformKind::Native);
    src_cfg.isa = IsaProfile::Rva23U64;
    let src_machine = Machine::new(src_cfg);
    src_machine.install(image.clone()).unwrap();
    let mut imported = src_machine.inspect().unwrap().hart;
    imported
        .csr
        .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    imported
        .csr
        .write_as_machine(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    let prev_epoch = imported.csr.translation_epoch();

    // Case A: cross-ISA import onto Rva23Scalar with orthogonal pointer_masking = true
    // MUST preserve imported PMM bits instead of wiping them via Rva23Scalar's default.
    let mut dst_enabled_cfg = MachineConfig::new(PlatformKind::Native).with_pointer_masking(true);
    dst_enabled_cfg.isa = IsaProfile::Rva23Scalar;
    let dst_enabled = Machine::new(dst_enabled_cfg);
    dst_enabled.install(image.clone()).unwrap();
    dst_enabled.set_hart_state(imported.clone()).unwrap();

    let after_enabled = dst_enabled.inspect().unwrap().hart;
    assert!(after_enabled.csr.pointer_masking());
    assert_eq!(
        after_enabled.csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        3u64 << envcfg::PMM_SHIFT,
        "cross-ISA import onto pointer_masking=true must preserve menvcfg.PMM"
    );
    assert_eq!(
        after_enabled
            .csr
            .read_as_machine(supervisor::SENVCFG)
            .unwrap()
            & envcfg::PMM,
        2u64 << envcfg::PMM_SHIFT,
        "cross-ISA import onto pointer_masking=true must preserve senvcfg.PMM"
    );

    // Case B: cross-ISA import onto Rva23Scalar with pointer_masking = false
    // MUST clear PMM AND bump translation_epoch (> prev_epoch).
    let mut dst_disabled_cfg = MachineConfig::new(PlatformKind::Native);
    dst_disabled_cfg.isa = IsaProfile::Rva23Scalar;
    let dst_disabled = Machine::new(dst_disabled_cfg);
    dst_disabled.install(image).unwrap();
    dst_disabled.set_hart_state(imported).unwrap();

    let after_disabled = dst_disabled.inspect().unwrap().hart;
    assert!(!after_disabled.csr.pointer_masking());
    assert_eq!(
        after_disabled
            .csr
            .read_as_machine(machine::MENVCFG)
            .unwrap()
            & envcfg::PMM,
        0
    );
    assert_eq!(
        after_disabled
            .csr
            .read_as_machine(supervisor::SENVCFG)
            .unwrap()
            & envcfg::PMM,
        0
    );
    assert!(
        after_disabled.csr.translation_epoch() > prev_epoch,
        "cross-ISA PMM downgrade must bump translation_epoch"
    );
}

#[test]
fn fast_batch_vs_single_step_parity_across_bare_mprv_sv39_and_sv48() {
    #[derive(Clone, Copy)]
    enum Scenario {
        BareMprvSupervisorPmlen7,
        BareMprvUserPmlen16,
        Sv39SupervisorPmlen7,
        Sv39UserPmlen16,
        Sv48SupervisorPmlen16,
        Sv48UserPmlen7,
    }

    let scenarios = [
        Scenario::BareMprvSupervisorPmlen7,
        Scenario::BareMprvUserPmlen16,
        Scenario::Sv39SupervisorPmlen7,
        Scenario::Sv39UserPmlen16,
        Scenario::Sv48SupervisorPmlen16,
        Scenario::Sv48UserPmlen7,
    ];

    for scenario in scenarios {
        // Loop 4 times: load from x10 (lo), load from x11 (hi), accumulate into x5, store to 8(x10).
        let prog = [
            ld(7, 10, 0),     // +0x00
            add(5, 5, 7),     // +0x04
            ld(8, 11, 0),     // +0x08
            add(5, 5, 8),     // +0x0C
            sd(5, 10, 8),     // +0x10
            addi(12, 12, 1),  // +0x14
            blt(12, 13, -24), // +0x18 -> +0x00
            nop(),            // +0x1C
        ];
        let image =
            Arc::new(LoadImage::from_raw_binary(PROG_PA, PROG_PA, &encode_words(&prog)).unwrap());

        let mut results = Vec::new();
        for use_fast_batch in [false, true] {
            let mut cfg = MachineConfig::new(PlatformKind::Native);
            cfg.isa = IsaProfile::Rva23U64;
            cfg.ram_size_override = Some(RAM_SIZE);
            let mut owned = OwnedMachine::new(cfg, image.clone()).unwrap();

            {
                let mem = owned.memory();
                let mut ram = mem.lock().unwrap();
                ram.write_dword(DATA_LO_PA - BASE, 10).unwrap();
                ram.write_dword(DATA_HI_PA - BASE, 25).unwrap();
                let user_bit = match scenario {
                    Scenario::Sv39UserPmlen16 | Scenario::Sv48UserPmlen7 => pte_flag::U,
                    _ => 0,
                };
                match scenario {
                    Scenario::Sv39SupervisorPmlen7 | Scenario::Sv39UserPmlen16 => {
                        ram.write_dword(
                            ROOT_PPN * PAGE + 2 * 8 - BASE,
                            (0x80000 << 10)
                                | pte_flag::R
                                | pte_flag::W
                                | pte_flag::X
                                | user_bit
                                | pte_flag::A
                                | pte_flag::D
                                | pte_flag::V,
                        )
                        .unwrap();
                        ram.write_dword(
                            ROOT_PPN * PAGE + 511 * 8 - BASE,
                            (L1_HI_PPN << 10) | pte_flag::V,
                        )
                        .unwrap();
                        ram.write_dword(L1_HI_PPN * PAGE - BASE, (L0_HI_PPN << 10) | pte_flag::V)
                            .unwrap();
                        ram.write_dword(
                            L0_HI_PPN * PAGE - BASE,
                            ((DATA_HI_PA >> 12) << 10)
                                | pte_flag::R
                                | pte_flag::W
                                | user_bit
                                | pte_flag::A
                                | pte_flag::D
                                | pte_flag::V,
                        )
                        .unwrap();
                    }
                    Scenario::Sv48SupervisorPmlen16 | Scenario::Sv48UserPmlen7 => {
                        ram.write_dword(
                            ROOT_PPN * PAGE - BASE,
                            pte_flag::R
                                | pte_flag::W
                                | pte_flag::X
                                | user_bit
                                | pte_flag::A
                                | pte_flag::D
                                | pte_flag::V,
                        )
                        .unwrap();
                        let va_lo: u64 = 0x0000_0080_0000_0000;
                        ram.write_dword(
                            ROOT_PPN * PAGE + ((va_lo >> 39) & 0x1ff) * 8 - BASE,
                            (L2_LO_PPN << 10) | pte_flag::V,
                        )
                        .unwrap();
                        ram.write_dword(L2_LO_PPN * PAGE - BASE, (L1_LO_PPN << 10) | pte_flag::V)
                            .unwrap();
                        ram.write_dword(L1_LO_PPN * PAGE - BASE, (L0_LO_PPN << 10) | pte_flag::V)
                            .unwrap();
                        ram.write_dword(
                            L0_LO_PPN * PAGE - BASE,
                            ((DATA_LO_PA >> 12) << 10)
                                | pte_flag::R
                                | pte_flag::W
                                | user_bit
                                | pte_flag::A
                                | pte_flag::D
                                | pte_flag::V,
                        )
                        .unwrap();

                        ram.write_dword(
                            ROOT_PPN * PAGE + 511 * 8 - BASE,
                            (L2_HI_PPN << 10) | pte_flag::V,
                        )
                        .unwrap();
                        ram.write_dword(L2_HI_PPN * PAGE - BASE, (L1_HI_PPN << 10) | pte_flag::V)
                            .unwrap();
                        ram.write_dword(L1_HI_PPN * PAGE - BASE, (L0_HI_PPN << 10) | pte_flag::V)
                            .unwrap();
                        ram.write_dword(
                            L0_HI_PPN * PAGE - BASE,
                            ((DATA_HI_PA >> 12) << 10)
                                | pte_flag::R
                                | pte_flag::W
                                | user_bit
                                | pte_flag::A
                                | pte_flag::D
                                | pte_flag::V,
                        )
                        .unwrap();
                    }
                    _ => {}
                }
            }

            {
                let state = owned.state_mut();
                state.pc = PROG_PA;
                state.regs[5] = 0;
                state.regs[12] = 0;
                state.regs[13] = 4;
                state
                    .csr
                    .write(machine::MENVCFG, 2u64 << envcfg::PMM_SHIFT)
                    .unwrap();
                state
                    .csr
                    .write(supervisor::SENVCFG, 3u64 << envcfg::PMM_SHIFT)
                    .unwrap();

                match scenario {
                    Scenario::BareMprvSupervisorPmlen7 => {
                        state.privilege = PrivilegeMode::Machine;
                        state.csr.set_privilege(PrivilegeMode::Machine);
                        state
                            .csr
                            .write(
                                machine::MSTATUS,
                                mstatus::MPRV
                                    | ((PrivilegeMode::Supervisor as u64) << mstatus::MPP_SHIFT),
                            )
                            .unwrap();
                        state.regs[10] = 0xFE00_0000_0000_0000 | DATA_LO_PA;
                        state.regs[11] = 0xAA00_0000_0000_0000 | DATA_HI_PA;
                    }
                    Scenario::BareMprvUserPmlen16 => {
                        state.privilege = PrivilegeMode::Machine;
                        state.csr.set_privilege(PrivilegeMode::Machine);
                        state.csr.write(machine::MSTATUS, mstatus::MPRV).unwrap();
                        state.regs[10] = 0xDEAD_0000_0000_0000 | DATA_LO_PA;
                        state.regs[11] = 0xBEEF_0000_0000_0000 | DATA_HI_PA;
                    }
                    Scenario::Sv39SupervisorPmlen7 => {
                        state.privilege = PrivilegeMode::Supervisor;
                        state.csr.set_privilege(PrivilegeMode::Supervisor);
                        state
                            .csr
                            .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
                            .unwrap();
                        state.regs[10] = 0xFE00_0000_0000_0000 | DATA_LO_PA;
                        state.regs[11] = 0x01FF_FFFF_C000_0000;
                    }
                    Scenario::Sv39UserPmlen16 => {
                        state
                            .csr
                            .write_as_machine(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
                            .unwrap();
                        state.privilege = PrivilegeMode::User;
                        state.csr.set_privilege(PrivilegeMode::User);
                        state.regs[10] = 0x1234_0000_0000_0000 | DATA_LO_PA;
                        state.regs[11] = 0x7777_FFFF_C000_0000;
                    }
                    Scenario::Sv48SupervisorPmlen16 => {
                        state.privilege = PrivilegeMode::Supervisor;
                        state.csr.set_privilege(PrivilegeMode::Supervisor);
                        state
                            .csr
                            .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
                            .unwrap();
                        state
                            .csr
                            .write(supervisor::SATP, (SATP_MODE_SV48 << 60) | ROOT_PPN)
                            .unwrap();
                        state.regs[10] = 0x5555_0080_0000_0000;
                        state.regs[11] = 0x1111_FF80_0000_0000;
                    }
                    Scenario::Sv48UserPmlen7 => {
                        state
                            .csr
                            .write_as_machine(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
                            .unwrap();
                        state
                            .csr
                            .write_as_machine(supervisor::SATP, (SATP_MODE_SV48 << 60) | ROOT_PPN)
                            .unwrap();
                        state.privilege = PrivilegeMode::User;
                        state.csr.set_privilege(PrivilegeMode::User);
                        state.regs[10] = 0xFE00_0080_0000_0000;
                        state.regs[11] = 0x01FF_FF80_0000_0000;
                    }
                }
            }

            if use_fast_batch {
                for _ in 0..7 {
                    let t = owned.step(false).unwrap();
                    assert!(
                        matches!(
                            t.hart.outcome,
                            crate::core::StepOutcome::InstructionRetired(_)
                        ),
                        "unexpected warmup outcome: {:?}",
                        t.hart.outcome
                    );
                }
                let mut fast_executed = 0u64;
                let mut guard = 0u32;
                while owned.state().pc < PROG_PA + 0x1C {
                    guard += 1;
                    assert!(
                        guard < 100,
                        "runaway loop in fast_batch at pc={:#x}",
                        owned.state().pc
                    );
                    let b = owned.run_fast_batch(64, BASE + 0x1F_0000).unwrap();
                    fast_executed += b.outcome.executed;
                    if b.outcome.executed == 0 {
                        let t = owned.step(false).unwrap();
                        assert!(
                            matches!(
                                t.hart.outcome,
                                crate::core::StepOutcome::InstructionRetired(_)
                            ),
                            "unexpected fast fallback outcome: {:?}",
                            t.hart.outcome
                        );
                    }
                }
                assert!(
                    fast_executed >= 20,
                    "expected fast_batch execution, got {fast_executed}"
                );
            } else {
                let mut guard = 0u32;
                while owned.state().pc < PROG_PA + 0x1C {
                    guard += 1;
                    assert!(
                        guard < 100,
                        "runaway loop in single-step at pc={:#x}",
                        owned.state().pc
                    );
                    let t = owned.step(false).unwrap();
                    assert!(
                        matches!(
                            t.hart.outcome,
                            crate::core::StepOutcome::InstructionRetired(_)
                        ),
                        "unexpected single-step outcome: {:?}",
                        t.hart.outcome
                    );
                }
            }

            let stored = owned
                .memory()
                .lock()
                .unwrap()
                .read_dword(DATA_LO_PA + 8 - BASE)
                .unwrap();
            results.push((owned.state().regs[5], stored));
        }

        assert_eq!(results[0], (140, 140));
        assert_eq!(
            results[0], results[1],
            "fast_batch vs single-step parity mismatch"
        );
    }

    // Dynamic PMM change (csrw menvcfg) inside fast-batch vs single-step parity check.
    let prog_dyn = [
        csrw(machine::MENVCFG, 15), // +0x00: switch PMM=2 -> PMM=3
        ld(7, 10, 0),               // +0x04
        sd(7, 10, 8),               // +0x08
        nop(),                      // +0x0C
    ];
    let image_dyn =
        Arc::new(LoadImage::from_raw_binary(PROG_PA, PROG_PA, &encode_words(&prog_dyn)).unwrap());
    let mut dyn_results = Vec::new();
    for use_fast_batch in [false, true] {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rva23U64;
        cfg.ram_size_override = Some(RAM_SIZE);
        let mut owned = OwnedMachine::new(cfg, image_dyn.clone()).unwrap();
        owned
            .memory()
            .lock()
            .unwrap()
            .write_dword(DATA_LO_PA - BASE, 0xCAFE_1234)
            .unwrap();
        {
            let state = owned.state_mut();
            state.pc = PROG_PA;
            state
                .csr
                .write(machine::MENVCFG, 2u64 << envcfg::PMM_SHIFT)
                .unwrap();
            state
                .csr
                .write(
                    machine::MSTATUS,
                    mstatus::MPRV | ((PrivilegeMode::Supervisor as u64) << mstatus::MPP_SHIFT),
                )
                .unwrap();
            state.regs[10] = 0xAA50_0000_0000_0000 | DATA_LO_PA;
            state.regs[15] = 3u64 << envcfg::PMM_SHIFT;
        }
        if use_fast_batch {
            while owned.state().pc < PROG_PA + 0x0C {
                let b = owned.run_fast_batch(16, BASE + 0x1F_0000).unwrap();
                if b.outcome.executed == 0 {
                    owned.step(false).unwrap();
                }
            }
        } else {
            while owned.state().pc < PROG_PA + 0x0C {
                owned.step(false).unwrap();
            }
        }
        let stored = owned
            .memory()
            .lock()
            .unwrap()
            .read_dword(DATA_LO_PA + 8 - BASE)
            .unwrap();
        dyn_results.push((owned.state().regs[7], stored));
    }
    assert_eq!(dyn_results[0], (0xCAFE_1234, 0xCAFE_1234));
    assert_eq!(dyn_results[0], dyn_results[1]);
}
