//! Phase 2 fast-path lowering unit tests (ADR-0005 §§2.4 & 6.2).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;
use crate::core::trap::{ExceptionCause, Trap};
use crate::core::StepOutcome;
use crate::csr::{machine, mstatus};
use crate::elf::LoadImage;
use crate::machine::{IsaProfile, MachineConfig, OwnedMachine, PlatformKind};

const BASE: u64 = 0x8000_0000;
const TOHOST: u64 = 0x8000_8000;

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn build_owned(
    isa: IsaProfile,
    words: &[u32],
    extensions: Vec<Arc<dyn IsaExtension>>,
) -> OwnedMachine {
    let mut bytes = vec![0u8; 0x10000];
    for (i, &w) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = isa;
    cfg.extensions = extensions;
    OwnedMachine::new(cfg, image).unwrap()
}

#[test]
fn phase2_zicond_runs_in_fast_batch_with_adjacent_op_and_fp_hint_parity() {
    let base_prog = [
        enc_i(42, 0, 0, 1, 0x13),
        enc_i(7, 0, 0, 2, 0x13),
        enc_r(0x00, 2, 1, 0b000, 3, 0x33), // nucleus OP ADD
        enc_r(0x05, 2, 3, 0b111, 4, 0x33), // RVA23 OP MAXU
        enc_r(0x07, 2, 4, 0b101, 5, 0x33), // Zicond czero.eqz -> 49
        enc_r(0x07, 0, 4, 0b101, 6, 0x33), // Zicond czero.eqz -> 0
        enc_r(0x07, 2, 4, 0b111, 7, 0x33), // Zicond czero.nez -> 0
        enc_r(0x07, 0, 4, 0b111, 8, 0x33), // Zicond czero.nez -> 49
    ];
    let fadd_d = enc_r(0x01, 0, 0, 0b000, 0, 0x53);

    for with_fp in [false, true] {
        let mut program = base_prog.to_vec();
        if with_fp {
            program.insert(2, fadd_d);
            program.extend_from_slice(&[base_prog[4], base_prog[7]]);
        }

        let mut m_fast = build_owned(IsaProfile::Rva23Scalar, &program, vec![]);
        let mut m_step = build_owned(IsaProfile::Rva23Scalar, &program, vec![]);
        if with_fp {
            for m in [&mut m_fast, &mut m_step] {
                let st = m.state_mut();
                let cur = st.csr.read(machine::MSTATUS).unwrap();
                st.csr
                    .write(machine::MSTATUS, cur | mstatus::FS_INITIAL)
                    .unwrap();
            }
            // Clear `edited` on first step so run_fast_batch is permitted.
            m_fast.step(false).unwrap();
            m_step.step(false).unwrap();
        }

        let start = if with_fp { 1u64 } else { 0u64 };
        let mut fast_total = start;
        while fast_total < program.len() as u64 {
            let rem = program.len() as u64 - fast_total;
            let b = m_fast.run_fast_batch(rem, TOHOST).unwrap();
            assert!(
                b.outcome.executed > 0,
                "with_fp={with_fp}: migrated Zicond must execute inside run_fast_batch"
            );
            fast_total += b.outcome.executed;
        }
        for _ in start..program.len() as u64 {
            let t = m_step.step(false).unwrap();
            assert!(matches!(
                t.hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }

        assert_eq!(m_fast.state().pc, m_step.state().pc);
        assert_eq!(m_fast.state().regs, m_step.state().regs);
        assert_eq!(
            (
                m_fast.state().regs[5],
                m_fast.state().regs[6],
                m_fast.state().regs[7],
                m_fast.state().regs[8]
            ),
            (49, 0, 0, 49)
        );
        for csr in [machine::MINSTRET, machine::MCYCLE] {
            assert_eq!(
                m_fast.state().csr.read(csr).unwrap(),
                m_step.state().csr.read(csr).unwrap()
            );
        }
    }
}

#[test]
fn phase2_warm_cache_execution_guard_bails_exactly_once_on_vs_and_fs_off() {
    #[derive(Debug)]
    struct GuardedRatifiedExt {
        desc: ExtensionDescriptor,
        guard: FastExecutionGuard,
        slow_hits: Arc<AtomicUsize>,
    }
    impl IsaExtension for GuardedRatifiedExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn supports_fast_lowering(&self) -> bool {
            true
        }
        fn lower_fast(&self, instr: ExtensionInstruction) -> Option<FastLoweredOp> {
            Some(FastLoweredOp::ScalarRr {
                op: FastScalarRrOp::CzeroEqz,
                rd: ((instr.raw >> 7) & 0x1F) as u8,
                rs1: ((instr.raw >> 15) & 0x1F) as u8,
                rs2: ((instr.raw >> 20) & 0x1F) as u8,
                guard: self.guard,
            })
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.slow_hits.fetch_add(1, Ordering::SeqCst);
            if self.guard == FastExecutionGuard::RequiresFsEnabled && !host.fp_state_enabled() {
                return Err(ExtensionExecError::illegal_instruction());
            }
            let rd = ((instr.raw >> 7) & 0x1F) as u8;
            let rs1 = ((instr.raw >> 15) & 0x1F) as u8;
            let rs2 = ((instr.raw >> 20) & 0x1F) as u8;
            let val = FastScalarRrOp::CzeroEqz.eval(host.read_gpr(rs1), host.read_gpr(rs2));
            host.write_gpr(rd, val);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let op_v = enc_r(0x00, 2, 1, 0b000, 3, 0x57);
    let prog = [
        enc_i(0, 0, 0, 0, 0x13), // 0x00: NOP (used to clear `edited` after CSR setup)
        enc_i(11, 0, 0, 1, 0x13), // 0x04: x1 = 11
        enc_i(1, 0, 0, 2, 0x13), // 0x08: x2 = 1
        op_v,                    // 0x0C: guarded op -> x3 = 11
        enc_i(99, 0, 0, 4, 0x13), // 0x10: x4 = 99
    ];

    let run_guard_case = |ext: Arc<dyn IsaExtension>,
                          mask_bit: u64,
                          init_bit: u64,
                          expected_off_hits: usize,
                          hits: Arc<AtomicUsize>| {
        // 1) Pure single-step with status enabled must retire with identical x3 == 11, x4 == 99.
        let mut m_step = build_owned(IsaProfile::Rv64imafdc, &prog, vec![ext.clone()]);
        {
            let st = m_step.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr.write(machine::MSTATUS, cur | init_bit).unwrap();
        }
        for _ in 0..5 {
            assert!(matches!(
                m_step.step(false).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        assert_eq!((m_step.state().regs[3], m_step.state().regs[4]), (11, 99));
        hits.store(0, Ordering::SeqCst);

        // 2) Warm fast-batch with status enabled -> 0 slow hits, identical x3 == 11, x4 == 99.
        let mut m = build_owned(IsaProfile::Rv64imafdc, &prog, vec![ext]);
        {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr.write(machine::MSTATUS, cur | init_bit).unwrap();
        }
        m.step(false).unwrap();
        assert_eq!(m.run_fast_batch(4, TOHOST).unwrap().outcome.executed, 4);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!((m.state().regs[3], m.state().regs[4]), (11, 99));

        // 3) Flip status Off -> fast-batch retires prefix (2 ops) and bails at 0x0C;
        //    single-step traps IllegalInstruction with unchanged x3/x4.
        {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr.write(machine::MSTATUS, cur & !mask_bit).unwrap();
            st.regs[3] = 0xDEAD;
            st.regs[4] = 0xBEEF;
            st.pc = BASE;
        }
        m.step(false).unwrap();
        assert_eq!(m.run_fast_batch(4, TOHOST).unwrap().outcome.executed, 2);
        assert_eq!(
            (m.state().pc, m.state().regs[3], m.state().regs[4]),
            (BASE + 0x0C, 0xDEAD, 0xBEEF)
        );
        let trap_turn = m.step(false).unwrap();
        assert!(matches!(
            trap_turn.hart().outcome,
            StepOutcome::TrapEntered(ref t)
                if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
        ));
        assert_eq!((m.state().regs[3], m.state().regs[4]), (0xDEAD, 0xBEEF));
        assert_eq!(hits.load(Ordering::SeqCst), expected_off_hits);
    };

    let mk_guard_ext = |id: &str,
                        spec: &str,
                        misa_bit: Option<u8>,
                        ctx: ContextStatusClass,
                        guard: FastExecutionGuard,
                        hits: &Arc<AtomicUsize>| {
        Arc::new(GuardedRatifiedExt {
            desc: ExtensionDescriptor {
                id: ExtensionId::new(id, "1.0"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: spec.into(),
                    spec_version: "1.0".into(),
                    ratified: true,
                    misa_bit,
                },
                encodings: vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_0057)],
                csrs: vec![],
                has_state: false,
                context_status: ctx,
                program_buffer_eligible: false,
                budget: TransactionBudget::ZERO,
            },
            guard,
            slow_hits: hits.clone(),
        })
    };

    let vs_hits = Arc::new(AtomicUsize::new(0));
    run_guard_case(
        mk_guard_ext(
            "rvv-guard-test",
            "RVV",
            Some(b'V' - b'A'),
            ContextStatusClass::VectorVs,
            FastExecutionGuard::RequiresVsEnabled,
            &vs_hits,
        ),
        mstatus::VS,
        mstatus::VS_INITIAL,
        0,
        vs_hits,
    );

    let fs_hits = Arc::new(AtomicUsize::new(0));
    run_guard_case(
        mk_guard_ext(
            "fs-guard-test",
            "TestFsGuard",
            None,
            ContextStatusClass::None,
            FastExecutionGuard::RequiresFsEnabled,
            &fs_hits,
        ),
        mstatus::FS,
        mstatus::FS_INITIAL,
        1,
        fs_hits,
    );
}

#[test]
fn phase2_custom_draft_and_invalid_lowerings_are_rejected_by_block_builder() {
    #[derive(Debug)]
    struct BadLowerExt {
        desc: ExtensionDescriptor,
        lowered: FastLoweredOp,
        slow_hits: Arc<AtomicUsize>,
    }
    impl IsaExtension for BadLowerExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn supports_fast_lowering(&self) -> bool {
            true
        }
        fn lower_fast(&self, _instr: ExtensionInstruction) -> Option<FastLoweredOp> {
            Some(self.lowered)
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.slow_hits.fetch_add(1, Ordering::SeqCst);
            host.write_gpr(3, 0x77);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let valid = FastLoweredOp::ScalarRr {
        op: FastScalarRrOp::CzeroEqz,
        rd: 3,
        rs1: 1,
        rs2: 2,
        guard: FastExecutionGuard::None,
    };
    let bad_rd = FastLoweredOp::ScalarRr {
        op: FastScalarRrOp::CzeroEqz,
        rd: 32,
        rs1: 1,
        rs2: 2,
        guard: FastExecutionGuard::None,
    };
    let mk =
        |name: &str, class: ExtensionClass, m: u32, st: ContextStatusClass| ExtensionDescriptor {
            id: ExtensionId::new(name, "1.0"),
            class,
            encodings: vec![EncodingClaim::new_32(0xFE00_707F, m)],
            csrs: vec![],
            has_state: false,
            context_status: st,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        };
    let mk_std = |spec: &str, ver: &str, ratified: bool, misa_bit: Option<u8>| {
        ExtensionClass::StandardOrDraft {
            spec_name: spec.into(),
            spec_version: ver.into(),
            ratified,
            misa_bit,
        }
    };
    let cases = vec![
        (
            enc_r(0, 2, 1, 0, 3, 0x0B),
            mk(
                "custom-no-fast",
                ExtensionClass::Custom,
                0x0000_000B,
                ContextStatusClass::None,
            ),
            valid,
            false,
        ),
        (
            enc_r(0, 2, 1, 0, 3, 0x57),
            mk(
                "draft-no-fast",
                mk_std("DraftP", "0.9", false, None),
                0x0000_0057,
                ContextStatusClass::None,
            ),
            valid,
            false,
        ),
        (
            enc_r(0, 2, 1, 0, 3, 0x57),
            mk(
                "ratified-bad-rd",
                mk_std("BadRd", "1.0", true, None),
                0x0000_0057,
                ContextStatusClass::None,
            ),
            bad_rd,
            false,
        ),
        (
            enc_r(0, 2, 1, 0, 3, 0x57),
            mk(
                "rvv-unguarded",
                mk_std("RVV", "1.0", true, Some(b'V' - b'A')),
                0x0000_0057,
                ContextStatusClass::VectorVs,
            ),
            valid,
            true,
        ),
    ];

    for (word, desc, lowered, enable_vs) in cases {
        let hits = Arc::new(AtomicUsize::new(0));
        let ext = Arc::new(BadLowerExt {
            desc,
            lowered,
            slow_hits: hits.clone(),
        });
        let mut m = build_owned(
            IsaProfile::Rv64imafdc,
            &[enc_i(0, 0, 0, 0, 0x13), enc_i(1, 0, 0, 1, 0x13), word],
            vec![ext],
        );
        if enable_vs {
            let st = m.state_mut();
            let cur = st.csr.read(machine::MSTATUS).unwrap();
            st.csr
                .write(machine::MSTATUS, cur | mstatus::VS_INITIAL)
                .unwrap();
        }
        m.step(false).unwrap(); // 0x00 -> 0x04
        assert_eq!(m.run_fast_batch(2, TOHOST).unwrap().outcome.executed, 1);
        assert_eq!(m.state().pc, BASE + 8);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let t = m.step(false).unwrap();
        assert!(matches!(
            t.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(m.state().regs[3], 0x77);
    }
}
