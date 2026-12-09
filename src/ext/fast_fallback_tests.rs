//! White-box native `run_fast_batch` fallback & coherence tests for ADR-0005 E4.

use super::*;
use crate::csr::{machine, mstatus};
use crate::elf::LoadImage;
use crate::machine::{IsaProfile, MachineConfig, OwnedMachine, PlatformKind};
use crate::physical::PhysicalWidth;
use std::any::Any;
use std::sync::Arc;

const CSR_FAST_CTRL: u16 = 0x801;

#[derive(Debug, Clone, Default)]
struct FastTestState {
    acc: u64,
    ctrl: u64,
}

impl ExtensionState for FastTestState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Debug)]
struct FastTestExt {
    desc: ExtensionDescriptor,
}

impl FastTestExt {
    fn new() -> Arc<Self> {
        // custom-0:
        //   funct3=0: rd = rs1 + 100
        //   funct3=1: store u32(rs2) to [rs1] (for SMC cached-code rewrite test)
        Arc::new(Self {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("fast_fallback_test", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![
                    EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
                    EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
                ],
                csrs: vec![CsrRange::single(CSR_FAST_CTRL)],
                has_state: true,
                tracks_xs: false,
                program_buffer_eligible: true,
                budget: TransactionBudget {
                    max_data_translations: 1,
                    max_data_transactions: 1,
                },
            },
        })
    }
}

impl IsaExtension for FastTestExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }
    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(FastTestState::default())
    }
    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let rd = ((instr.raw >> 7) & 0x1f) as u8;
        let rs1 = ((instr.raw >> 15) & 0x1f) as u8;
        let rs2 = ((instr.raw >> 20) & 0x1f) as u8;
        match instr.claim_index {
            0 => {
                let v = host.read_gpr(rs1).wrapping_add(100);
                host.state_mut()
                    .as_any_mut()
                    .downcast_mut::<FastTestState>()
                    .unwrap()
                    .acc = v;
                host.write_gpr(rd, v);
                Ok(ExtensionExecOutcome::default())
            }
            1 => {
                let addr = host.read_gpr(rs1);
                let word = host.read_gpr(rs2) as u32;
                host.store(addr, PhysicalWidth::Word, &word.to_le_bytes())?;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        invalidate_fast_cache: true,
                        ..Default::default()
                    },
                })
            }
            _ => Err(ExtensionExecError::illegal_instruction()),
        }
    }
    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, crate::csr::CsrError> {
        if addr == CSR_FAST_CTRL {
            Ok(state.as_any().downcast_ref::<FastTestState>().unwrap().ctrl)
        } else {
            Err(crate::csr::CsrError::InvalidAddress(addr))
        }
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
        addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
        if addr == CSR_FAST_CTRL {
            state
                .as_any_mut()
                .downcast_mut::<FastTestState>()
                .unwrap()
                .ctrl = value;
            Ok(CsrWriteOutcome {
                new_value: value,
                side_effects: CsrSideEffects {
                    translation_epoch_changed: true,
                    invalidate_fast_cache: true,
                    xs_status_changed: false,
                },
            })
        } else {
            Err(crate::csr::CsrError::InvalidAddress(addr))
        }
    }
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn custom0(funct3: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x0B
}

fn csrrwi(rd: u32, csr: u16, uimm: u32) -> u32 {
    (u32::from(csr) << 20) | (uimm << 15) | (0b101 << 12) | (rd << 7) | 0x73
}

/// FADD.D f1, f2, f3 (sets `fp_hint = true` in `FastBlockCache`).
fn fadd_d(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0x01 << 25) | (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x53
}

#[test]
fn e4_run_fast_batch_retires_prefix_bails_for_extension_with_fp_hint_and_resumes_across_smc_and_csr(
) {
    const BASE: u64 = 0x8000_0000;
    const TOHOST: u64 = 0x8000_8000;

    // Program layout:
    //  0x00: ADDI x1, x0, 5        (standard prefix)
    //  0x04: FADD.D f1, f2, f3     (sets fp_hint = true!)
    //  0x08: CUSTOM0_ADD x2, x1    (extension op -> fast path MUST stop at 0x08!)
    //  0x0C: ADDI x3, x2, 1        (standard suffix -> fast path resumes!)
    //  0x10: CUSTOM0_STORE [x4]=x5 (SMC: overwrites instruction at 0x18 with ADDI x6, x0, 77!)
    //  0x14: CSRRWI x0, CSR_FAST_CTRL, 1 (translation-changing custom CSR write!)
    //  0x18: ADDI x6, x0, 11       (will be overwritten to ADDI x6, x0, 77 before execution!)
    //  0x1C: ADDI x7, x6, 3        (standard suffix after SMC + CSR invalidation)
    let code = [
        addi(1, 0, 5),
        fadd_d(1, 2, 3),
        custom0(0, 2, 1, 0),
        addi(3, 2, 1),
        custom0(1, 0, 4, 5),
        csrrwi(0, CSR_FAST_CTRL, 1),
        addi(6, 0, 11),
        addi(7, 6, 3),
    ];
    let mut bytes = vec![0u8; 0x10000];
    for (i, &w) in code.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![FastTestExt::new()];
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());
    let mut owned = OwnedMachine::new(cfg, image).unwrap();

    // Enable mstatus.FS = Initial so FADD.D executes cleanly inside fast batch and sets fp_hint.
    {
        let st = owned.state_mut();
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(machine::MSTATUS, cur | mstatus::FS_INITIAL)
            .unwrap();
        st.regs[4] = BASE + 0x18;
        st.regs[5] = u64::from(addi(6, 0, 77));
    }
    // Single-step one dummy? No, clear `edited` by stepping? Wait: `owned.state_mut()` sets
    // `owned.edited = true`, which causes `run_fast_batch` to return 0 until one `step` clears it!
    // Let's put FS setup and x4/x5 setup in guest code OR do one step first:
    // Actually, let's check: stepping once at 0x00 clears `edited` and executes ADDI x1, x0, 5;
    // then `run_fast_batch` starts at 0x04 (FADD.D) -> retires FADD.D (`executed == 1`, `fp_hint = true`)
    // and stops at 0x08 (CUSTOM0_ADD)!
    owned.step(false).unwrap();
    assert_eq!(owned.state().pc, BASE + 0x04);
    assert_eq!(owned.state().regs[1], 5);

    // 1. Fast batch retires standard FP prefix (FADD.D at 0x04 -> executed == 1) and stops at 0x08!
    let b1 = owned.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(
        b1.outcome.executed, 1,
        "standard FP prefix must retire in fast batch"
    );
    drop(b1);
    assert_eq!(
        owned.state().pc,
        BASE + 0x08,
        "fast batch must stop at extension PC"
    );

    // 2. Calling run_fast_batch AT extension PC with fp_hint set returns executed == 0 (clean bail-out).
    let b_ext = owned.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(
        b_ext.outcome.executed, 0,
        "extension PC must bail to single-step even with fp_hint"
    );
    drop(b_ext);

    // 3. Single-step executes CUSTOM0_ADD once.
    owned.step(false).unwrap();
    assert_eq!(owned.state().pc, BASE + 0x0C);
    assert_eq!(owned.state().regs[2], 105);

    // 4. Fast batch resumes at 0x0C (ADDI x3, x2, 1) and stops at 0x10 (CUSTOM0_STORE).
    let b2 = owned.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b2.outcome.executed, 1);
    drop(b2);
    assert_eq!(owned.state().regs[3], 106);
    assert_eq!(owned.state().pc, BASE + 0x10);

    // 5. Single-step executes CUSTOM0_STORE (rewrites 0x18 to ADDI x6, x0, 77) and CSRRWI (translation epoch bump).
    let epoch_before = owned.state().csr.translation_epoch();
    owned.step(false).unwrap(); // 0x10 CUSTOM0_STORE
    assert_eq!(owned.state().pc, BASE + 0x14);
    owned.step(false).unwrap(); // 0x14 CSRRWI CSR_FAST_CTRL
    assert_eq!(owned.state().pc, BASE + 0x18);
    assert!(
        owned.state().csr.translation_epoch() > epoch_before,
        "translation-changing custom CSR write must bump translation_epoch"
    );

    // 6. Fast batch resumes at 0x18 and executes the REWRITTEN instruction (77, not 11!) + 0x1C!
    let b3 = owned.run_fast_batch(2, TOHOST).unwrap();
    assert_eq!(b3.outcome.executed, 2);
    drop(b3);
    assert_eq!(
        owned.state().regs[6],
        77,
        "fast cache must observe rewritten code after extension store"
    );
    assert_eq!(owned.state().regs[7], 80);
}
