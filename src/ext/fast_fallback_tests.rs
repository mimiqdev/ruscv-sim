//! White-box native `run_fast_batch` fallback & coherence tests for ADR-0005 E4.

use super::*;
use crate::core::PrivilegeMode;
use crate::csr::{machine, mstatus, supervisor};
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
                context_status: ContextStatusClass::None,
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
                    ..Default::default()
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
                    ..Default::default()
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

fn jal(rd: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let b20 = (imm >> 20) & 1;
    let b10_1 = (imm >> 1) & 0x3FF;
    let b11 = (imm >> 11) & 1;
    let b19_12 = (imm >> 12) & 0xFF;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (rd << 7) | 0x6F
}

fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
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
fn e4_run_fast_batch_warms_block_cache_and_tlb_then_invalidates_across_smc_and_csr() {
    const BASE: u64 = 0x8000_0000;
    const TOHOST: u64 = 0x8000_8000;

    // Program layout:
    //  0x00: ADDI x1, x0, 5          (clears `edited` on first step)
    //  0x04: FADD.D f1, f2, f3       (sets fp_hint = true inside fast batch)
    //  0x08: ADDI x6, x0, 11         (WARMS FastBlockCache at 0x08 with `11`!)
    //  0x0C: CUSTOM0_ADD x2, x1      (extension op -> fast batch MUST stop at 0x0C)
    //  0x10: CUSTOM0_STORE [x4]=x5   (SMC: overwrites ALREADY-CACHED 0x08 with `ADDI x6, x0, 77`)
    //  0x14: JAL x0, -12 (to 0x08)   (re-enters 0x08 in fast batch -> MUST execute 77, not stale 11!)
    let code = [
        addi(1, 0, 5),
        fadd_d(1, 2, 3),
        addi(6, 0, 11),
        custom0(0, 2, 1, 0),
        custom0(1, 0, 4, 5),
        jal(0, -12),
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

    {
        let st = owned.state_mut();
        let cur = st.csr.read(machine::MSTATUS).unwrap();
        st.csr
            .write(machine::MSTATUS, cur | mstatus::FS_INITIAL)
            .unwrap();
        st.regs[4] = BASE + 0x08;
        st.regs[5] = u64::from(addi(6, 0, 77));
    }
    owned.step(false).unwrap();
    assert_eq!(owned.state().pc, BASE + 0x04);

    // 1. Fast batch retires standard prefix (FADD.D at 0x04 + ADDI x6=11 at 0x08),
    //    warming FastBlockCache for 0x08 AND setting fp_hint, and stops at 0x0C!
    let b1 = owned.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b1.outcome.executed, 2);
    drop(b1);
    assert_eq!(owned.state().regs[6], 11);
    assert_eq!(owned.state().pc, BASE + 0x0C);

    // 2. Fast batch AT extension PC with fp_hint set returns executed == 0 (clean bail-out).
    let b_ext = owned.run_fast_batch(10, TOHOST).unwrap();
    assert_eq!(b_ext.outcome.executed, 0);
    drop(b_ext);

    // 3. Single-step CUSTOM0_ADD (0x0C) and CUSTOM0_STORE (0x10, SMC overwriting cached 0x08).
    owned.step(false).unwrap();
    assert_eq!(owned.state().regs[2], 105);
    owned.step(false).unwrap();
    assert_eq!(owned.state().pc, BASE + 0x14);

    // 4. Fast batch resumes at 0x14 (JAL to 0x08), executes the REWRITTEN 0x08 (77, not stale 11!),
    //    and stops again at 0x0C!
    let b2 = owned.run_fast_batch(2, TOHOST).unwrap();
    assert_eq!(b2.outcome.executed, 2);
    drop(b2);
    assert_eq!(
        owned.state().regs[6],
        77,
        "previously warmed FastBlockCache entry at 0x08 must be invalidated after SMC store"
    );
    assert_eq!(owned.state().pc, BASE + 0x0C);
}

#[test]
fn e4_translation_changing_custom_csr_invalidates_warmed_software_tlb() {
    const BASE: u64 = 0x8000_0000;
    const TOHOST: u64 = 0x8000_F000;

    // Set up Sv39 4 KiB pages:
    //   Root L2 table at PA BASE+0x2000 (VPN2 = 2 for VA 0x8000_0000)
    //   L1 table at PA BASE+0x3000 (VPN1 = 0)
    //   L0 table at PA BASE+0x4000:
    //     VPN0 = 0 (VA BASE+0x0000): code page -> PA BASE+0x0000 (V|R|W|X|A|D = 0xCF)
    //     VPN0 = 1 (VA BASE+0x1000): data page -> PA BASE+0x1000 (V|R|W|A|D = 0xC7)
    // Program:
    //   0x00: LD x1, 0(x10)               (warms SoftwareTlb for data page VA BASE+0x1000!)
    //   0x04: CSRRWI x0, CSR_FAST_CTRL, 1 (signals translation_epoch_changed = true!)
    //   0x08: LD x2, 0(x10)               (must miss SoftwareTlb and re-walk!)
    let code = [
        ld(1, 10, 0),
        csrrwi(0, CSR_FAST_CTRL, 1),
        ld(2, 10, 0),
        addi(3, 0, 99),
    ];
    let mut bytes = vec![0u8; 0x10000];
    for (i, &w) in code.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    // Data value at PA BASE + 0x1000
    bytes[0x1000..0x1008].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    // L2[2] -> L1 at BASE+0x3000
    let l2_pte = (((BASE + 0x3000) >> 12) << 10) | 0x1;
    bytes[0x2000 + 2 * 8..0x2000 + 2 * 8 + 8].copy_from_slice(&l2_pte.to_le_bytes());
    // L1[0] -> L0 at BASE+0x4000
    let l1_pte = (((BASE + 0x4000) >> 12) << 10) | 0x1;
    bytes[0x3000..0x3008].copy_from_slice(&l1_pte.to_le_bytes());
    // L0[0] -> code PA BASE+0x0000 (S-mode execute, U=0)
    let l0_code = ((BASE >> 12) << 10) | 0xCF;
    bytes[0x4000..0x4008].copy_from_slice(&l0_code.to_le_bytes());
    // L0[1] -> data PA BASE+0x1000
    let l0_data = (((BASE + 0x1000) >> 12) << 10) | 0xC7;
    bytes[0x4008..0x4010].copy_from_slice(&l0_data.to_le_bytes());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![FastTestExt::new()];
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());
    let mut owned = OwnedMachine::new(cfg, image).unwrap();

    {
        let st = owned.state_mut();
        let satp = (8u64 << 60) | ((BASE + 0x2000) >> 12);
        st.csr.write(supervisor::SATP, satp).unwrap();
        st.privilege = PrivilegeMode::Supervisor;
        st.regs[10] = BASE + 0x1000;
    }

    // 1. Step 0x00 (LD x1, 0(x10)): warms SoftwareTlb for both code page and data page!
    owned.step(false).unwrap();
    assert_eq!(owned.state().regs[1], 0x1122_3344_5566_7788);
    let epoch_before = owned.state().csr.translation_epoch();

    // 2. Step 0x04 (CSRRWI CSR_FAST_CTRL): bumps translation_epoch -> invalidates SoftwareTlb!
    owned.step(false).unwrap();
    assert!(owned.state().csr.translation_epoch() > epoch_before);

    // 3. Fast batch at 0x08 bails on cold TLB miss (executed == 0), then single-step re-walks.
    let b_cold = owned.run_fast_batch(1, TOHOST).unwrap();
    assert_eq!(
        b_cold.outcome.executed, 0,
        "warmed SoftwareTlb must be invalidated by translation-changing custom CSR write"
    );
    drop(b_cold);

    owned.step(false).unwrap();
    assert_eq!(owned.state().regs[2], 0x1122_3344_5566_7788);

    // 4. After single-step re-warms SoftwareTlb, fast batch resumes on subsequent standard ops.
    let b_resumed = owned.run_fast_batch(1, TOHOST).unwrap();
    assert!(
        b_resumed.outcome.executed > 0,
        "fast path must resume after single-step re-warms SoftwareTlb"
    );
}

#[test]
fn e3_run_fast_batch_vs_single_step_ab_parity() {
    const BASE: u64 = 0x8000_0000;
    const TOHOST: u64 = 0x8000_8000;
    let program: [u32; 10] = [
        addi(1, 0, 20),
        addi(2, 0, 0),
        addi(3, 0, 7),
        (1u32 << 20) | (2u32 << 15) | (2u32 << 7) | 0x33, // add x2, x2, x1
        custom0(0, 5, 2, 0),                              // custom op (bails fast)
        csrrwi(0, CSR_FAST_CTRL, 5),                      // custom CSR write (bails fast)
        addi(1, 1, -1),
        0xFE00_98E3, // bne x1, x0, -16 -> add
        addi(4, 5, 1),
        addi(0, 0, 0),
    ];
    let mut bytes = vec![0u8; 0x1000];
    for (i, w) in program.iter().enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap());

    for profile in [IsaProfile::Rv64imafdc, IsaProfile::Rva23Scalar] {
        let mk = || {
            let mut cfg = MachineConfig::new(PlatformKind::Native);
            cfg.isa = profile;
            cfg.extensions = vec![FastTestExt::new()];
            OwnedMachine::new(cfg, image.clone()).unwrap()
        };
        let (mut fast, mut step) = (mk(), mk());
        let (total, mut done, mut fast_executed) = (105u64, 0u64, 0u64);
        while done < total {
            let n = fast
                .run_fast_batch(total - done, TOHOST)
                .unwrap()
                .outcome
                .executed;
            if n > 0 {
                fast_executed += n;
                done += n;
            } else {
                fast.step(false).unwrap();
                done += 1;
            }
        }
        assert!(fast_executed > 0, "{profile:?}: fast path must execute");
        for _ in 0..total {
            step.step(false).unwrap();
        }
        assert_eq!(fast.state().pc, step.state().pc);
        assert_eq!(fast.state().regs, step.state().regs);
        for csr in [
            crate::csr::machine::MINSTRET,
            crate::csr::machine::MCYCLE,
            CSR_FAST_CTRL,
        ] {
            assert_eq!(
                fast.state().csr.read_as_machine(csr).unwrap(),
                step.state().csr.read_as_machine(csr).unwrap()
            );
        }
    }
}
