//! Phase 2 integration tests: migrated `Zicond` module, profile recipe composition,
//! Debug Mode program-buffer eligibility, and public ELF native fast-vs-single-step parity
//! (ADR-0005 §§2.1.1, 2.4, 6.2).

use std::sync::Arc;

use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::StepOutcome;
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::{
    CompositionRoute, ContextStatusClass, EncodingClaim, ExtensionClass, ExtensionConfigError,
    ExtensionDescriptor, ExtensionId, IsaExtension, TransactionBudget,
};
use ruscv_sim::machine::{IsaProfile, MachineConfig, PlatformKind};
use ruscv_sim::memory::SimpleMemory;
use ruscv_sim::{DebugModule, RiscvCore};

const BASE: u64 = 0x8000_0000;
const CZERO_EQZ_X5_X1_X2: u32 =
    (0x07 << 25) | (2 << 20) | (1 << 15) | (0b101 << 12) | (5 << 7) | 0x33;
const CZERO_NEZ_X6_X1_X2: u32 =
    (0x07 << 25) | (2 << 20) | (1 << 15) | (0b111 << 12) | (6 << 7) | 0x33;

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = imm as u32;
    (((u >> 5) & 0x7F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((u & 0x1F) << 7)
        | opcode
}

fn enc_b(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = imm as u32;
    let b12 = (u >> 12) & 1;
    let b11 = (u >> 11) & 1;
    let b10_5 = (u >> 5) & 0x3F;
    let b4_1 = (u >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | opcode
}

fn enc_u(imm20: u32, rd: u32, opcode: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | opcode
}

fn core_with_words(words: &[u32]) -> RiscvCore {
    let mut mem = SimpleMemory::new(4096);
    for (i, &w) in words.iter().enumerate() {
        mem.write_bytes((i * 4) as u64, &w.to_le_bytes()).unwrap();
    }
    let mem = Arc::new(std::sync::Mutex::new(mem));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ram_window(0, 4096);
    core
}

#[test]
fn phase2_zicond_disabled_profiles_recipe_preservation_and_conflict_rejection() {
    let prog = [CZERO_EQZ_X5_X1_X2, CZERO_NEZ_X6_X1_X2];

    // 1. All four non-RVA23 profiles must trap IllegalInstruction with profile-compliant mtval.
    for profile in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
    ] {
        let mut core = core_with_words(&prog);
        core.set_isa_profile(profile).unwrap();
        assert!(core.extensions().is_none());
        for (i, &word) in prog.iter().enumerate() {
            core.state_mut().pc = (i * 4) as u64;
            let out = core.step_outcome();
            assert!(
                matches!(
                    out,
                    StepOutcome::TrapEntered(ref t)
                        if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                            && t.mtval == u64::from(word)
                ),
                "profile {profile:?} must trap IllegalInstruction for {word:#010x}"
            );
        }
    }

    // 2. Switching to Rva23Scalar installs all 11 built-in scalar modules
    //    (Zba, Zbb, Zbs, Zcb, Zcmop, Zfa, Zfhmin, Zicbom/Zicboz, Zicond, Zimop, Zawrs);
    //    empty caller list retains them; switching back to Rv64imafdc drops them cleanly
    //    without leaking or duplicating.
    let mut core = core_with_words(&prog);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    assert_eq!(core.extensions().unwrap().len(), 11);
    assert!(core.extensions().unwrap().caller_extensions().is_empty());

    core.set_extensions(vec![], CompositionRoute::Bounded)
        .unwrap();
    assert_eq!(core.extensions().unwrap().len(), 11);

    core.state_mut().regs[1] = 0x1234;
    core.state_mut().regs[2] = 0;
    core.state_mut().pc = 0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[6], 0x1234);

    // 3. Attempting to register a conflicting claim on czero.eqz fails transactionally.
    #[derive(Debug)]
    struct ConflictingZicond(ExtensionDescriptor);
    impl IsaExtension for ConflictingZicond {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
    }
    let conflict = Arc::new(ConflictingZicond(ExtensionDescriptor {
        id: ExtensionId::new("dup-zicond", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "DupZicond".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: None,
        },
        encodings: vec![EncodingClaim::new_32(0xFE00_707F, 0x0E00_5033)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget::ZERO,
    }));
    let err = core
        .set_extensions(vec![conflict], CompositionRoute::Bounded)
        .unwrap_err();
    assert!(matches!(err, ExtensionConfigError::EncodingConflict { .. }));
    assert_eq!(core.extensions().unwrap().len(), 11);

    // 4. Switching Rva23Scalar -> Rv64imafdc -> Rva23Scalar drops then cleanly restores all 11 built-ins.
    core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    assert!(core.extensions().is_none());
    core.state_mut().pc = 0;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(ref t)
            if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    assert_eq!(core.extensions().unwrap().len(), 11);
}

#[test]
fn phase2_zicond_debug_mode_program_buffer_eligibility() {
    const DMCONTROL: u8 = 0x10;
    const ABSTRACTCS: u8 = 0x16;
    const COMMAND: u8 = 0x17;
    const PROGBUF0: u8 = 0x20;
    const PROGBUF1: u8 = 0x21;
    const EBREAK: u32 = 0x0010_0073;
    const POSTEXEC_CMD: u32 = (3 << 20) | (1 << 18);

    let mut core = core_with_words(&[0x0000_0013]); // NOP
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.state_mut().regs[1] = 0xABCD;
    core.state_mut().regs[2] = 1;

    let mut dm = DebugModule::new();
    dm.dmi_write(&mut core, DMCONTROL, 1 | (1 << 31));
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    let mcycle_before = core.state().csr.read(machine::MCYCLE).unwrap();
    let minstret_before = core.state().csr.read(machine::MINSTRET).unwrap();

    dm.dmi_write(&mut core, PROGBUF0, CZERO_EQZ_X5_X1_X2);
    dm.dmi_write(&mut core, PROGBUF1, EBREAK);
    dm.dmi_write(&mut core, COMMAND, POSTEXEC_CMD);
    while dm.busy() {
        let _ = dm.advance(&mut core);
    }
    assert_eq!((dm.dmi_read(&mut core, ABSTRACTCS) >> 8) & 0b111, 0);
    assert_eq!(core.state().regs[5], 0xABCD);
    assert_eq!(
        core.state().csr.read(machine::MCYCLE).unwrap(),
        mcycle_before
    );
    assert_eq!(
        core.state().csr.read(machine::MINSTRET).unwrap(),
        minstret_before
    );
}

#[test]
fn phase2_public_elf_native_fast_vs_single_step_ab_parity_with_migrated_zicond() {
    // Public ELF-style native image running a 64-iteration loop mixing nucleus ADD,
    // RVA23 Zbb MAXU, FP FADD.D (warming fp_hint), and migrated Zicond czero.eqz/czero.nez,
    // then emitting a checksum byte to UART and writing HTIF tohost = 1.
    const TOHOST: u64 = BASE + 0x400;
    let mut prog: Vec<u32> = vec![
        // Enable mstatus.FS = Initial so FADD.D runs in fast mode and warms fp_hint.
        enc_u((mstatus::FS_INITIAL >> 12) as u32, 10, 0x37), // lui x10, FS_INITIAL
        enc_i(machine::MSTATUS as i32, 10, 0b010, 0, 0x73),  // csrrs x0, mstatus, x10
        enc_i(65, 0, 0, 1, 0x13),                            // x1 = 65 (odd loop count)
        enc_i(5, 0, 0, 2, 0x13),                             // x2 = 5 (base value)
        enc_i(1, 0, 0, 3, 0x13),                             // x3 = 1
        enc_i(0, 0, 0, 11, 0x13),                            // x11 = 0 (czero.eqz accumulator)
        enc_i(0, 0, 0, 12, 0x13),                            // x12 = 0 (czero.nez accumulator)
        // Loop @ PC + 28:
        enc_r(0x00, 1, 2, 0b000, 2, 0x33),   // add x2, x2, x1
        enc_r(0x05, 1, 2, 0b111, 4, 0x33),   // maxu x4, x2, x1
        enc_r(0x01, 0, 0, 0b000, 0, 0x53),   // fadd.d f0, f0, f0 (fp_hint)
        enc_i(1, 1, 0b111, 5, 0x13),         // andi x5, x1, 1 (alternates 0 and 1)
        enc_r(0x07, 5, 4, 0b101, 6, 0x33),   // czero.eqz x6, x4, x5 (kept on odd x1)
        enc_r(0x07, 5, 4, 0b111, 7, 0x33),   // czero.nez x7, x4, x5 (kept on even x1)
        enc_r(0x00, 6, 11, 0b000, 11, 0x33), // add x11, x11, x6
        enc_r(0x00, 7, 12, 0b000, 12, 0x33), // add x12, x12, x7
        enc_i(-1, 1, 0b000, 1, 0x13),        // addi x1, x1, -1
        enc_b(-36, 0, 1, 0b001, 0x63),       // bne x1, x0, loop (-9 insns)
        // Emit distinct low bytes of x11 (czero.eqz sum) and x12 (czero.nez sum) to UART
        enc_u(0x10000, 8, 0x37),      // lui x8, 0x10000
        enc_s(0, 11, 8, 0b000, 0x23), // sb x11, 0(x8)
        enc_s(0, 12, 8, 0b000, 0x23), // sb x12, 0(x8)
    ];
    let auipc_off = (prog.len() * 4) as i32;
    prog.push(enc_u(0, 9, 0x17)); // auipc x9, 0 (BASE + auipc_off)
    prog.push(enc_s(0x400 - auipc_off, 3, 9, 0b011, 0x23)); // sd x3, tohost
    prog.push(enc_b(0, 0, 0, 0b000, 0x63)); // beq x0, x0, 0 (spin)

    let mut bytes = vec![0u8; 0x2000];
    for (i, &w) in prog.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());

    let uart_fast = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let uart_step = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));

    let mut cfg_fast = MachineConfig::new(PlatformKind::Native);
    cfg_fast.isa = IsaProfile::Rva23Scalar;
    {
        let sink = uart_fast.clone();
        cfg_fast.uart_output = Some(Arc::new(move |b| sink.lock().unwrap().push(b)));
    }
    let mut cfg_step = MachineConfig::new(PlatformKind::Native);
    cfg_step.isa = IsaProfile::Rva23Scalar;
    {
        let sink = uart_step.clone();
        cfg_step.uart_output = Some(Arc::new(move |b| sink.lock().unwrap().push(b)));
    }

    let log_path = std::env::temp_dir().join(format!(
        "ruscv_phase2_zicond_parity_{}.log",
        std::process::id()
    ));

    let res_fast = load_and_run_image_with_config_and_rx(
        image.clone(),
        cfg_fast,
        Some(10_000),
        Some(TOHOST),
        None,
        false,
        None,
        None,
    )
    .unwrap();
    let res_step = load_and_run_image_with_config_and_rx(
        image,
        cfg_step,
        Some(10_000),
        Some(TOHOST),
        Some(log_path.clone()),
        false,
        None,
        None,
    )
    .unwrap();
    let _ = std::fs::remove_file(&log_path);

    assert!(!res_fast.timed_out && res_fast.error.is_none());
    assert!(!res_step.timed_out && res_step.error.is_none());
    assert_eq!(res_fast.exit_code, 0);
    assert_eq!(res_fast.exit_code, res_step.exit_code);
    assert_eq!(res_fast.cycles, res_step.cycles);
    assert_eq!(res_fast.final_pc, res_step.final_pc);
    // Independently compute expected asymmetric czero.eqz (x11) and czero.nez (x12) sums.
    let mut x2: u64 = 5;
    let mut eqz_sum: u64 = 0;
    let mut nez_sum: u64 = 0;
    for x1 in (1u64..=65).rev() {
        x2 = x2.wrapping_add(x1);
        let x4 = x2.max(x1);
        if (x1 & 1) != 0 {
            eqz_sum = eqz_sum.wrapping_add(x4);
        } else {
            nez_sum = nez_sum.wrapping_add(x4);
        }
    }
    let expected = vec![(eqz_sum & 0xFF) as u8, (nez_sum & 0xFF) as u8];
    assert_ne!(
        expected[0], expected[1],
        "checksum bytes must distinguish eqz vs nez"
    );

    let out_fast = uart_fast.lock().unwrap().clone();
    let out_step = uart_step.lock().unwrap().clone();
    assert_eq!(out_fast, expected);
    assert_eq!(out_step, expected);
}
