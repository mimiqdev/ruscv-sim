//! Phase 2 fast-path lowering unit tests (ADR-0005 §§2.4 & 6.2).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;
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
    };
    let bad_rd = FastLoweredOp::ScalarRr {
        op: FastScalarRrOp::CzeroEqz,
        rd: 32,
        rs1: 1,
        rs2: 2,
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
            true,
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
            true,
        ),
    ];

    for (word, desc, lowered, enable_vs, admits_ext_call) in cases {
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
        if admits_ext_call {
            // Scalar lowering is still rejected (so `valid`/`bad_rd` never run),
            // and the ratified non-memory op executes authoritatively in-batch via ExtCall.
            assert_eq!(m.run_fast_batch(2, TOHOST).unwrap().outcome.executed, 2);
            assert_eq!(m.state().pc, BASE + 12);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert_eq!(m.state().regs[3], 0x77);
        } else {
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
}

#[test]
fn phase2_single_source_scalar_lowered_ops_parity_across_fast_step_and_x0() {
    // Representative lowered ops across Zicond, Zba, Zbb, Zbs, Zimop (32-bit) and Zcb/Zcmop (16-bit),
    // including rd=x0 immutability.
    let prog_32 = [
        enc_i(-1, 0, 0, 10, 0x13),           // x10 = -1 (non-zero before mop.r.0)
        enc_i(0x123, 0, 0, 1, 0x13),         // x1 = 0x123
        enc_i(0x45, 0, 0, 2, 0x13),          // x2 = 0x45
        enc_r(0x07, 2, 1, 0b101, 3, 0x33),   // Zicond: czero.eqz x3, x1, x2
        enc_r(0x10, 2, 1, 0b010, 4, 0x33),   // Zba: sh1add x4, x1, x2
        enc_i(0x080 | 3, 1, 0b001, 5, 0x1B), // Zba: slli.uw x5, x1, 3
        enc_r(0x20, 2, 1, 0b111, 6, 0x33),   // Zbb: andn x6, x1, x2
        enc_i(0x600 | 5, 1, 0b101, 7, 0x13), // Zbb: rori x7, x1, 5
        enc_r(0x14, 2, 1, 0b001, 8, 0x33),   // Zbs: bset x8, x1, x2
        enc_i(0x480 | 4, 1, 0b101, 9, 0x13), // Zbs: bexti x9, x1, 4
        enc_r(0x40, 28, 0, 0b100, 10, 0x73), // Zimop: mop.r.0 x10 (writes 0)
        enc_r(0x10, 2, 1, 0b010, 0, 0x33),   // Zba: sh1add x0, x1, x2 (x0 stays 0)
    ];

    let mut m_fast = build_owned(IsaProfile::Rva23Scalar, &prog_32, vec![]);
    let mut m_step = build_owned(IsaProfile::Rva23Scalar, &prog_32, vec![]);

    let mut fast_total = 0u64;
    while fast_total < prog_32.len() as u64 {
        let b = m_fast
            .run_fast_batch(prog_32.len() as u64 - fast_total, TOHOST)
            .unwrap();
        assert!(b.outcome.executed > 0);
        fast_total += b.outcome.executed;
    }
    for _ in 0..prog_32.len() {
        assert!(matches!(
            m_step.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    assert_eq!(m_fast.state().pc, m_step.state().pc);
    assert_eq!(m_fast.state().regs, m_step.state().regs);
    assert_eq!(m_fast.state().regs[0], 0);
    assert_eq!(m_fast.state().regs[10], 0);

    // Verify 16-bit Zcb ALU + Zcmop parity.
    let insns_16: [u16; 4] = [
        0x4411, // c.li x8, 4
        0x4495, // c.li x9, 5
        0x9C45, // Zcb: c.mul x8, x9 -> x8 = 20
        0x6081, // Zcmop: c.mop.1 -> NOP
    ];
    let mut bytes = vec![0u8; 0x10000];
    for (i, &h) in insns_16.iter().enumerate() {
        bytes[i * 2..i * 2 + 2].copy_from_slice(&h.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    let mut c_fast = OwnedMachine::new(cfg.clone(), image.clone()).unwrap();
    let mut c_step = OwnedMachine::new(cfg, image).unwrap();

    assert_eq!(
        c_fast
            .run_fast_batch(insns_16.len() as u64, TOHOST)
            .unwrap()
            .outcome
            .executed,
        insns_16.len() as u64
    );
    for _ in 0..insns_16.len() {
        assert!(matches!(
            c_step.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(c_fast.state().pc, c_step.state().pc);
    assert_eq!(c_fast.state().regs, c_step.state().regs);
    assert_eq!(c_fast.state().regs[8], 20);
}
