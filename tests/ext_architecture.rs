//! End-to-end integration tests for ADR-0005 (Pluggable ISA, Decode Overlay, CSR Routing,
//! Reset/Rollback, Fault/Unknown-Completion Fidelity, and Debug Mode Program Buffer).

#[allow(dead_code)]
mod common;

use ruscv_sim::blocking::{Transport, ZeroDelayRam};
use ruscv_sim::core::observation::{Observation, TrapRecord};
use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{DebugExecOutcome, PrivilegeMode, RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus, supervisor, CsrError};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::ext::{
    CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange, CsrSideEffects,
    CsrWriteOutcome, EncodingClaim, ExecutionAtomicity, ExtensionClass, ExtensionConfigError,
    ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
    ExtensionInstruction, ExtensionRegistry, ExtensionState, ExtensionStatus, ExtensionStoreChunk,
    InstructionKind, IsaExtension, TransactionBudget,
};
use ruscv_sim::machine::{IsaProfile, Machine, MachineConfig, MachineError, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{
    AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, PhysicalAccess,
    PhysicalAccessError, PhysicalRequest, PhysicalResponse, PhysicalTargetRejection,
    PhysicalTargetRejectionReason, PhysicalUnknownCompletion, PhysicalWidth,
};
use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// ============================================================================
// Reference test extension (custom-0..3 + custom CSRs + per-Hart state)
// ============================================================================

/// Custom CSRs in Privileged Spec §2.1 ranges:
/// - `0x800`: U-mode R/W accumulator (WARL masks to low 32 bits)
/// - `0x801`: U-mode R/W control (bit 0 = enable, bit 1 = clean XS, bit 2 = bump translation epoch, bit 3 = invalidate fast cache)
/// - `0xCC0`: U-mode RO constant (`0xCAFE_BABE`)
/// - `0x7C0`: M-mode R/W secret register
const CSR_ACC: u16 = 0x800;
const CSR_CTRL: u16 = 0x801;
const CSR_RO_ID: u16 = 0xCC0;
const CSR_M_SECRET: u16 = 0x7C0;

#[derive(Debug, Clone)]
struct RefExtState {
    acc: u64,
    ctrl: u64,
    m_secret: u64,
    xs: ExtensionStatus,
}

impl Default for RefExtState {
    fn default() -> Self {
        Self {
            acc: 0,
            ctrl: 1, // enabled by default
            m_secret: 0x1234,
            xs: ExtensionStatus::Initial,
        }
    }
}

impl ExtensionState for RefExtState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn xs_status(&self) -> ExtensionStatus {
        self.xs
    }
}

#[derive(Debug)]
struct RefExtension {
    desc: ExtensionDescriptor,
    csr_reads: Arc<AtomicUsize>,
    csr_writes: Arc<AtomicUsize>,
}

impl RefExtension {
    fn new(budget: TransactionBudget) -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let csr_reads = Arc::new(AtomicUsize::new(0));
        let csr_writes = Arc::new(AtomicUsize::new(0));
        // custom-0 (0x0B):
        //   claim 0: funct3=0 -> MAC_ACC: state.acc += rs1 + rs2; rd = state.acc (RegisterCsrData)
        //   claim 1: funct3=1 -> LOAD_ACC: load u64 from [rs1], add to acc, rd = acc (RegisterCsrData)
        //   claim 2: funct3=2 -> STORE_TWO: 2-chunk store to [rs1] and [rs1+8] (RegisterCsrData)
        //   claim 3: funct3=3 -> OVERSHOOT: attempts 2 loads (exceeds budget=1 load) (RegisterCsrData)
        //   claim 4: funct3=4 -> MUTATE_THEN_TRAP: mutates state.acc then traps IllegalInstruction (RegisterCsrData)
        //   claim 5: funct3=5 -> PC_DEP: rd = pc + 4 (PcDependent -> excluded from DM program buffer)
        //   claim 6: funct3=6 -> STORE_ONE: 1-chunk store of rs2 to [rs1] (RegisterCsrData)
        let desc = ExtensionDescriptor {
            id: ExtensionId::new("ref_custom", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![
                EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
                EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
                EncodingClaim::new_32(0x0000_707F, 0x0000_200B),
                EncodingClaim::new_32(0x0000_707F, 0x0000_300B),
                EncodingClaim::new_32(0x0000_707F, 0x0000_400B),
                EncodingClaim::new_32(0x0000_707F, 0x0000_500B)
                    .with_kind(InstructionKind::PcDependent),
                EncodingClaim::new_32(0x0000_707F, 0x0000_600B),
            ],
            csrs: vec![
                CsrRange::inclusive(CSR_ACC, CSR_CTRL),
                CsrRange::single(CSR_RO_ID),
                CsrRange::single(CSR_M_SECRET),
            ],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: true,
            budget,
        };
        (
            Arc::new(Self {
                desc,
                csr_reads: csr_reads.clone(),
                csr_writes: csr_writes.clone(),
            }),
            csr_reads,
            csr_writes,
        )
    }
}

impl IsaExtension for RefExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(RefExtState::default())
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let rd = ((instr.raw >> 7) & 0x1f) as u8;
        let rs1 = ((instr.raw >> 15) & 0x1f) as u8;
        let rs2 = ((instr.raw >> 20) & 0x1f) as u8;

        // Check enable bit in ctrl CSR.
        {
            let st = host.state().as_any().downcast_ref::<RefExtState>().unwrap();
            if (st.ctrl & 1) == 0 {
                return Err(ExtensionExecError::illegal_instruction());
            }
        }

        match instr.claim_index {
            // MAC_ACC
            0 => {
                let a = host.read_gpr(rs1);
                let b = host.read_gpr(rs2);
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<RefExtState>()
                    .unwrap();
                st.acc = st.acc.wrapping_add(a).wrapping_add(b);
                st.xs = ExtensionStatus::Dirty;
                let res = st.acc;
                host.write_gpr(rd, res);
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
            // LOAD_ACC
            1 => {
                let vaddr = host.read_gpr(rs1);
                let bytes = host.load(vaddr, PhysicalWidth::Doubleword)?;
                let val = u64::from_le_bytes(bytes);
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<RefExtState>()
                    .unwrap();
                st.acc = st.acc.wrapping_add(val);
                st.xs = ExtensionStatus::Dirty;
                let res = st.acc;
                host.write_gpr(rd, res);
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
            // STORE_TWO (2-chunk atomic-rollback store)
            2 => {
                let base = host.read_gpr(rs1);
                let val = host.read_gpr(rs2);
                let chunks = [
                    ExtensionStoreChunk {
                        vaddr: base,
                        width: PhysicalWidth::Doubleword,
                        bytes: val.to_le_bytes(),
                    },
                    ExtensionStoreChunk {
                        vaddr: base.wrapping_add(8),
                        width: PhysicalWidth::Doubleword,
                        bytes: val.wrapping_add(1).to_le_bytes(),
                    },
                ];
                // Mutate state before store to prove trap rollback restores extension state!
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<RefExtState>()
                    .unwrap();
                st.acc = st.acc.wrapping_add(0x99);
                st.xs = ExtensionStatus::Dirty;
                host.store_multi_chunk(&chunks)?;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
            // OVERSHOOT (attempts 2 loads)
            3 => {
                let base = host.read_gpr(rs1);
                let _ = host.load(base, PhysicalWidth::Doubleword)?;
                let _ = host.load(base.wrapping_add(8), PhysicalWidth::Doubleword)?;
                Ok(ExtensionExecOutcome::default())
            }
            // MUTATE_THEN_TRAP
            4 => {
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<RefExtState>()
                    .unwrap();
                st.acc = 0xDEAD_BEEF;
                st.xs = ExtensionStatus::Dirty;
                Err(ExtensionExecError::illegal_instruction())
            }
            // PC_DEP
            5 => {
                let v = host.pc().wrapping_add(4);
                host.write_gpr(rd, v);
                Ok(ExtensionExecOutcome::default())
            }
            // STORE_ONE
            6 => {
                let vaddr = host.read_gpr(rs1);
                let val = host.read_gpr(rs2);
                host.store(vaddr, PhysicalWidth::Doubleword, &val.to_le_bytes())?;
                Ok(ExtensionExecOutcome::default())
            }
            _ => Err(ExtensionExecError::illegal_instruction()),
        }
    }

    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        self.csr_reads.fetch_add(1, Ordering::SeqCst);
        self.inspect_csr(state, addr, ctx)
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        let st = state.as_any().downcast_ref::<RefExtState>().unwrap();
        match addr {
            CSR_ACC => Ok(st.acc),
            CSR_CTRL => Ok(st.ctrl),
            CSR_RO_ID => Ok(0xCAFE_BABE),
            CSR_M_SECRET => Ok(st.m_secret),
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }

    fn write_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, CsrError> {
        self.csr_writes.fetch_add(1, Ordering::SeqCst);
        let st = state.as_any_mut().downcast_mut::<RefExtState>().unwrap();
        match addr {
            CSR_ACC => {
                // WARL masks to low 32 bits.
                let legal = value & 0xFFFF_FFFF;
                st.acc = legal;
                st.xs = ExtensionStatus::Dirty;
                Ok(CsrWriteOutcome {
                    new_value: legal,
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                })
            }
            CSR_CTRL => {
                let legal = value & 0xF;
                st.ctrl = legal;
                if (legal & 0b10) != 0 {
                    st.xs = ExtensionStatus::Clean;
                }
                Ok(CsrWriteOutcome {
                    new_value: legal,
                    side_effects: CsrSideEffects {
                        translation_epoch_changed: (legal & 0b100) != 0,
                        invalidate_fast_cache: (legal & 0b1000) != 0,
                        xs_status_changed: true,
                        vs_status_changed: false,
                    },
                })
            }
            CSR_M_SECRET => {
                st.m_secret = value;
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: CsrSideEffects::default(),
                })
            }
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }
}

fn enc_custom0(funct3: u32, rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x0B
}

fn enc_csr(funct3: u32, rd: u32, csr: u16, rs1_or_uimm: u32) -> u32 {
    (u32::from(csr) << 20) | (rs1_or_uimm << 15) | (funct3 << 12) | (rd << 7) | 0x73
}

fn enc_add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn core_with_code(words: &[u32], isa: IsaProfile, exts: Vec<Arc<dyn IsaExtension>>) -> RiscvCore {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    {
        let mut mem = ram.lock().unwrap();
        for (i, &w) in words.iter().enumerate() {
            mem.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let mut core = RiscvCore::new(ram.clone(), ram);
    core.set_isa_profile(isa).unwrap();
    core.set_ram_window(0, 0x10000);
    core.set_extensions(exts, CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core
}

// ============================================================================
// E1: Shared-major-opcode dispatch & runtime budget overshoot
// ============================================================================

#[test]
fn e1_shared_major_opcode_routes_only_unclaimed_subencoding_to_overlay() {
    #[derive(Debug)]
    struct SharedOpDraft {
        desc: ExtensionDescriptor,
        hits: Arc<AtomicUsize>,
    }
    impl IsaExtension for SharedOpDraft {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            let rd = ((instr.raw >> 7) & 0x1f) as u8;
            let rs1 = ((instr.raw >> 15) & 0x1f) as u8;
            let rs2 = ((instr.raw >> 20) & 0x1f) as u8;
            let res = host
                .read_gpr(rs1)
                .wrapping_mul(3)
                .wrapping_add(host.read_gpr(rs2));
            host.write_gpr(rd, res);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let draft = Arc::new(SharedOpDraft {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("p_draft_shared", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "P-draft".into(),
                spec_version: "0.1".into(),
                ratified: false,
                misa_bit: None,
            },
            // Unclaimed OP sub-encoding: funct7 = 0x02, funct3 = 0, opcode = 0x33.
            encodings: vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: true,
            budget: TransactionBudget::ZERO,
        },
        hits: hits.clone(),
    });

    // Adjacent valid base encoding: ADD x3, x1, x2 (OP funct7=0x00, funct3=0)
    // Followed by overlay encoding: OP funct7=0x02, funct3=0 -> x4 = 3*x1 + x2
    let add_insn = enc_add(3, 1, 2);
    let draft_insn = (0x02 << 25) | (2 << 20) | (1 << 15) | (4 << 7) | 0x33;

    let mut core = core_with_code(&[add_insn, draft_insn], IsaProfile::Rv64imafdc, vec![draft]);
    core.state_mut().regs[1] = 10;
    core.state_mut().regs[2] = 7;

    // 1. Base ADD stays on primary decoder (0 overlay hits).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[3], 17);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Unclaimed sub-encoding reaches overlay (1 overlay hit).
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[4], 37);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn e1_runtime_transaction_budget_overshoot_returns_simulator_failure() {
    // Declare budget for 1 load (1 translation + 1 tx = 6 <= 18 - 12), but execute OVERSHOOT (2 loads).
    let (ext, _, _) = RefExtension::new(TransactionBudget {
        max_data_translations: 1,
        max_data_transactions: 1,
    });
    let overshoot = enc_custom0(3, 0, 1, 0);
    let mut core = core_with_code(&[overshoot], IsaProfile::Rv64imafdc, vec![ext]);
    core.state_mut().regs[1] = 0x1000;

    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::SimulatorFailure(_)),
        "expected SimulatorFailure on transaction budget overshoot, got {outcome:?}"
    );
    assert_eq!(core.state().pc, 0, "failed turn must not advance PC");
}

// ============================================================================
// E2: Table-driven CSR routing, Zicsr read/write counts, misa/XS/SD synthesis
// ============================================================================

#[test]
fn e2_zicsr_read_write_counts_and_old_value_with_observation_on_and_off() {
    for observe in [false, true] {
        let (ext, reads, writes) = RefExtension::new(TransactionBudget::ZERO);
        let program = [
            // 0: CSRRW x0, CSR_ACC, x1  -> (0 reads, 1 write), old_value = None, WARL masks to low 32 bits
            enc_csr(0b001, 0, CSR_ACC, 1),
            // 1: CSRRW x2, CSR_ACC, x3  -> (1 read, 1 write), old_value = Some(...)
            enc_csr(0b001, 2, CSR_ACC, 3),
            // 2: CSRRWI x0, CSR_ACC, 7  -> (0 reads, 1 write), old_value = None
            enc_csr(0b101, 0, CSR_ACC, 7),
            // 3: CSRRS x4, CSR_ACC, x0  -> (1 read, 0 writes)
            enc_csr(0b010, 4, CSR_ACC, 0),
            // 4: CSRRSI x5, CSR_ACC, 0  -> (1 read, 0 writes)
            enc_csr(0b110, 5, CSR_ACC, 0),
            // 5: CSRRS x6, CSR_ACC, x7 (with x7 == 0!) -> (1 read, 1 write)
            enc_csr(0b010, 6, CSR_ACC, 7),
            // 6: CSRRSI x8, CSR_ACC, 8 -> (1 read, 1 write)
            enc_csr(0b110, 8, CSR_ACC, 8),
            // 7: CSRRW x9, CSR_RO_ID, x1 -> RO rejection (0 reads, 0 writes)
            enc_csr(0b001, 9, CSR_RO_ID, 1),
            // 8: CSRRS x9, CSR_RO_ID, x7 (x7 == 0!) -> RO rejection (0 reads, 0 writes)
            enc_csr(0b010, 9, CSR_RO_ID, 7),
            // 9: CSRRSI x9, CSR_RO_ID, 1 -> RO rejection (0 reads, 0 writes)
            enc_csr(0b110, 9, CSR_RO_ID, 1),
            // 10: CSRRS x9, CSR_RO_ID, x0 -> RO read succeeds (1 read, 0 writes)
            enc_csr(0b010, 9, CSR_RO_ID, 0),
            // 11: CSRRC x10, CSR_ACC, x0 -> (1 read, 0 writes)
            enc_csr(0b011, 10, CSR_ACC, 0),
            // 12: CSRRCI x11, CSR_ACC, 0 -> (1 read, 0 writes)
            enc_csr(0b111, 11, CSR_ACC, 0),
            // 13: CSRRC x12, CSR_ACC, x7 (with x7 == 0!) -> (1 read, 1 write)
            enc_csr(0b011, 12, CSR_ACC, 7),
            // 14: CSRRCI x13, CSR_ACC, 1 -> (1 read, 1 write)
            enc_csr(0b111, 13, CSR_ACC, 1),
            // 15: CSRRC x14, CSR_RO_ID, x7 (with x7 == 0!) -> RO rejection (0 reads, 0 writes)
            enc_csr(0b011, 14, CSR_RO_ID, 7),
            // 16: CSRRCI x14, CSR_RO_ID, 1 -> RO rejection (0 reads, 0 writes)
            enc_csr(0b111, 14, CSR_RO_ID, 1),
            // 17: CSRRWI x15, CSR_ACC, 5 -> (1 read, 1 write), old_value = Some(14)
            enc_csr(0b101, 15, CSR_ACC, 5),
        ];

        let mut core = core_with_code(&program, IsaProfile::Rv64imafdc, vec![ext]);
        core.state_mut().regs[1] = 0xDEAD_0000_0000_1234;
        core.state_mut().regs[3] = 0xBEEF_0000_0000_5678;
        core.state_mut().regs[7] = 0;

        let check_counts = |exp_r: usize, exp_w: usize, label: &str| {
            assert_eq!(
                (reads.load(Ordering::SeqCst), writes.load(Ordering::SeqCst)),
                (exp_r, exp_w),
                "{label} (observe={observe})"
            );
            reads.store(0, Ordering::SeqCst);
            writes.store(0, Ordering::SeqCst);
        };

        // 0: CSRRW x0, CSR_ACC, x1
        let t0 = core.step_transition(observe);
        check_counts(0, 1, "CSRRW rd=x0");
        if observe {
            let Observation::Commit(rec) = t0.observation.unwrap() else {
                panic!("expected commit");
            };
            let acc = rec.effects.csr.iter().find(|c| c.addr == CSR_ACC).unwrap();
            assert_eq!(acc.old_value, None);
            assert_eq!(acc.new_value, 0x1234);
            assert!(acc.wrote);
        }

        // 1: CSRRW x2, CSR_ACC, x3
        let t1 = core.step_transition(observe);
        check_counts(1, 1, "CSRRW rd!=x0");
        assert_eq!(core.state().regs[2], 0x1234);
        if observe {
            let Observation::Commit(rec) = t1.observation.unwrap() else {
                panic!("expected commit");
            };
            let acc = rec.effects.csr.iter().find(|c| c.addr == CSR_ACC).unwrap();
            assert_eq!(acc.old_value, Some(0x1234));
            assert_eq!(acc.new_value, 0x5678);
        }

        // 2: CSRRWI x0, CSR_ACC, 7
        let t2 = core.step_transition(observe);
        check_counts(0, 1, "CSRRWI rd=x0");
        if observe {
            let Observation::Commit(rec) = t2.observation.unwrap() else {
                panic!("expected commit");
            };
            let acc = rec.effects.csr.iter().find(|c| c.addr == CSR_ACC).unwrap();
            assert_eq!(acc.old_value, None);
            assert_eq!(acc.new_value, 7);
        }

        // 3: CSRRS x4, CSR_ACC, x0
        core.step_transition(observe);
        check_counts(1, 0, "CSRRS rs1=x0");
        assert_eq!(core.state().regs[4], 7);

        // 4: CSRRSI x5, CSR_ACC, 0
        core.step_transition(observe);
        check_counts(1, 0, "CSRRSI uimm=0");
        assert_eq!(core.state().regs[5], 7);

        // 5: CSRRS x6, CSR_ACC, x7 (x7 == 0)
        core.step_transition(observe);
        check_counts(1, 1, "CSRRS rs1!=x0 value=0");
        assert_eq!(core.state().regs[6], 7);

        // 6: CSRRSI x8, CSR_ACC, 8
        core.step_transition(observe);
        check_counts(1, 1, "CSRRSI uimm!=0");
        assert_eq!(core.state().regs[8], 7);

        // 7..=9: RO rejections at PCs 28, 32, 36
        for (idx, pc) in [(7, 28u64), (8, 32u64), (9, 36u64)] {
            core.state_mut().pc = pc;
            let tr = core.step_transition(observe);
            assert!(
                matches!(
                    tr.outcome,
                    StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                ),
                "case {idx} must trap IllegalInstruction"
            );
            check_counts(0, 0, "RO CSR write rejection");
        }

        // 10: RO read succeeds
        core.state_mut().pc = 40;
        let tr = core.step_transition(observe);
        assert!(matches!(tr.outcome, StepOutcome::InstructionRetired(_)));
        check_counts(1, 0, "RO CSR read");
        assert_eq!(core.state().regs[9], 0xCAFE_BABE);

        // 11: CSRRC x10, CSR_ACC, x0 -> (1 read, 0 writes)
        core.step_transition(observe);
        check_counts(1, 0, "CSRRC rs1=x0");
        assert_eq!(core.state().regs[10], 15);

        // 12: CSRRCI x11, CSR_ACC, 0 -> (1 read, 0 writes)
        core.step_transition(observe);
        check_counts(1, 0, "CSRRCI uimm=0");
        assert_eq!(core.state().regs[11], 15);

        // 13: CSRRC x12, CSR_ACC, x7 (x7 == 0) -> (1 read, 1 write)
        core.step_transition(observe);
        check_counts(1, 1, "CSRRC rs1!=x0 value=0");
        assert_eq!(core.state().regs[12], 15);

        // 14: CSRRCI x13, CSR_ACC, 1 -> (1 read, 1 write), clears bit 0 (15 -> 14)
        core.step_transition(observe);
        check_counts(1, 1, "CSRRCI uimm!=0");
        assert_eq!(core.state().regs[13], 15);
        assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 14);

        // 15..=16: CSRRC / CSRRCI RO rejections at PCs 60, 64
        for (idx, pc) in [(15, 60u64), (16, 64u64)] {
            core.state_mut().pc = pc;
            let tr = core.step_transition(observe);
            assert!(
                matches!(
                    tr.outcome,
                    StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                ),
                "case {idx} must trap IllegalInstruction"
            );
            check_counts(0, 0, "RO CSRRC/CSRRCI rejection");
        }

        // 17: CSRRWI x15, CSR_ACC, 5 -> (1 read, 1 write), rd receives old value 14
        core.state_mut().pc = 68;
        let t17 = core.step_transition(observe);
        assert!(matches!(t17.outcome, StepOutcome::InstructionRetired(_)));
        check_counts(1, 1, "CSRRWI rd!=x0");
        assert_eq!(core.state().regs[15], 14);
        assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 5);
        if observe {
            let Observation::Commit(rec) = t17.observation.unwrap() else {
                panic!("expected commit");
            };
            let acc = rec.effects.csr.iter().find(|c| c.addr == CSR_ACC).unwrap();
            assert_eq!(acc.old_value, Some(14));
            assert_eq!(acc.new_value, 5);
            assert!(acc.wrote);
        }
    }
}

#[test]
fn e2_centralized_privilege_gate_rejects_before_bank_dispatch() {
    let (ext, reads, writes) = RefExtension::new(TransactionBudget::ZERO);
    let read_m_secret = enc_csr(0b010, 1, CSR_M_SECRET, 0);
    let mut core = core_with_code(&[read_m_secret], IsaProfile::Rv64imafdc, vec![ext]);
    core.state_mut().privilege = PrivilegeMode::User;

    let out = core.step_outcome();
    assert!(matches!(
        out,
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[test]
fn e2_two_stateful_banks_aggregate_xs_and_fs_dirty_preserves_sd_and_misa_warl() {
    #[derive(Debug, Clone)]
    struct SecondBankState {
        xs: ExtensionStatus,
    }
    impl ExtensionState for SecondBankState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
        fn xs_status(&self) -> ExtensionStatus {
            self.xs
        }
    }
    #[derive(Debug)]
    struct SecondBank {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for SecondBank {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(SecondBankState {
                xs: ExtensionStatus::Off,
            })
        }
        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            let st = state.as_any().downcast_ref::<SecondBankState>().unwrap();
            if addr == 0x810 {
                Ok(st.xs as u64)
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            self.inspect_csr(state, addr, ctx)
        }
        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, CsrError> {
            if addr == 0x810 {
                let st = state
                    .as_any_mut()
                    .downcast_mut::<SecondBankState>()
                    .unwrap();
                st.xs = ExtensionStatus::from_bits(value);
                Ok(CsrWriteOutcome {
                    new_value: st.xs as u64,
                    side_effects: CsrSideEffects {
                        xs_status_changed: true,
                        ..Default::default()
                    },
                })
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
    }

    let (ext1, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let ext2 = Arc::new(SecondBank {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("second_xs", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![CsrRange::single(0x810)],
            has_state: true,
            context_status: ContextStatusClass::UserCustomXs,
            program_buffer_eligible: true,
            budget: TransactionBudget::ZERO,
        },
    });

    let mut core = core_with_code(&[], IsaProfile::Rv64imafdc, vec![ext1, ext2]);

    // Initial state: ext1 = Initial, ext2 = Off -> aggregate XS = Initial, SD = 0.
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    let sstat = core.state().csr.read(supervisor::SSTATUS).unwrap();
    assert_eq!(mstat & mstatus::XS, mstatus::XS_INITIAL);
    assert_eq!(sstat & mstatus::XS, mstatus::XS_INITIAL);
    assert_eq!(mstat & mstatus::SD, 0);
    assert_eq!(sstat & mstatus::SD, 0);

    // Bank 2 becomes Dirty -> XS = Dirty, SD = 1 in both mstatus and sstatus.
    core.state_mut().csr.write(0x810, 3).unwrap();
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    let sstat = core.state().csr.read(supervisor::SSTATUS).unwrap();
    assert_eq!(mstat & mstatus::XS, mstatus::XS_DIRTY);
    assert_eq!(sstat & mstatus::XS, mstatus::XS_DIRTY);
    assert_ne!(mstat & mstatus::SD, 0);
    assert_ne!(sstat & mstatus::SD, 0);

    // Set FS = Dirty in mstatus, then transition Bank 2 to Clean -> XS = Clean, SD MUST remain 1!
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, cur | mstatus::FS_DIRTY)
        .unwrap();
    core.state_mut().csr.write(0x810, 2).unwrap();
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    let sstat = core.state().csr.read(supervisor::SSTATUS).unwrap();
    assert_eq!(mstat & mstatus::XS, mstatus::XS_CLEAN);
    assert_eq!(sstat & mstatus::XS, mstatus::XS_CLEAN);
    assert_ne!(
        mstat & mstatus::SD,
        0,
        "FS == Dirty must keep mstatus.SD == 1"
    );
    assert_ne!(
        sstat & mstatus::SD,
        0,
        "FS == Dirty must keep sstatus.SD == 1"
    );

    // Guest misa WARL write and RiscvCore::reset preserve composed misa.X == 1.
    let expected_misa = IsaProfile::Rv64imafdc.misa_value() | ruscv_sim::csr::MISA_X_BIT;
    assert_eq!(core.state().csr.read(machine::MISA).unwrap(), expected_misa);
    core.state_mut().csr.write(machine::MISA, 0).unwrap();
    assert_eq!(core.state().csr.read(machine::MISA).unwrap(), expected_misa);
    core.reset(0, 0);
    assert_eq!(core.state().csr.read(machine::MISA).unwrap(), expected_misa);
}

// ============================================================================
// E3: Reset/rollback, page-straddling fetch fault, Sv39 PTE A/D preservation,
//     multi-chunk rollback failure, first-write UnknownCompletion, Debug Mode
// ============================================================================

#[test]
fn e3_x0_immutability_atomic_rollback_on_trap_and_reset_across_core_machine_ndmreset() {
    let (ext, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let mac_rd0 = enc_custom0(0, 0, 1, 2); // MAC_ACC x0, x1, x2 (x0 stays 0, acc becomes 15)
    let mutate_trap = enc_custom0(4, 3, 0, 0); // mutates acc to 0xDEAD_BEEF then traps IllegalInstruction
    let mut core = core_with_code(
        &[mac_rd0, mutate_trap],
        IsaProfile::Rv64imafdc,
        vec![ext.clone()],
    );
    core.state_mut().regs[1] = 10;
    core.state_mut().regs[2] = 5;

    // 1. MAC_ACC with rd=x0: x0 remains 0, acc == 15.
    let t0 = core.step_transition(true);
    assert!(matches!(t0.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[0], 0);
    assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 15);
    let Observation::Commit(rec) = t0.observation.unwrap() else {
        panic!("expected commit");
    };
    assert!(
        rec.effects.gpr.is_empty(),
        "x0 write must not appear in CommitRecord"
    );

    // 2. MUTATE_THEN_TRAP: traps IllegalInstruction, acc MUST remain 15 (atomic rollback!).
    let t1 = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = t1.outcome else {
        panic!("expected trap");
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::IllegalInstruction)
    );
    assert_eq!(trap.mtval, u64::from(mutate_trap));
    assert_eq!(trap.instruction, Some(mutate_trap));
    assert_eq!(trap.instruction_length, Some(4));
    assert_eq!(
        core.state().csr.read(CSR_ACC).unwrap(),
        15,
        "staged trap rollback must leave zero partial extension state mutation"
    );

    // 3. RiscvCore::reset atomically resets extension state.
    core.reset(0, 0);
    assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 0);

    // 4. Machine::fresh_reset and ndmreset atomically reset extension state.
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![ext];
    let mut bytes = vec![0u8; 0x1000];
    let wr_acc = enc_csr(0b101, 0, CSR_ACC, 9); // CSRRWI x0, CSR_ACC, 9
    bytes[0..4].copy_from_slice(&wr_acc.to_le_bytes());
    let image = Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &bytes).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let _ = machine.step(false).unwrap();
    assert_eq!(
        machine.inspect().unwrap().hart.csr.read(CSR_ACC).unwrap(),
        9
    );

    // Machine::fresh_reset resets CSR_ACC to 0.
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.fresh_reset().unwrap();
    assert_eq!(
        machine.inspect().unwrap().hart.csr.read(CSR_ACC).unwrap(),
        0
    );

    // 5. DM ndmreset rising edge atomically resets extension state via RiscVSimulator.
    let (ext_dm, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let mut sim = ruscv_sim::RiscVSimulator::new_with_extensions(
        0x4000,
        IsaProfile::Rv64imafdc,
        vec![ext_dm],
    )
    .unwrap();
    let elf_bytes = common::public_elf::elf_with_code(
        &[wr_acc, enc_addi(0, 0, 0)],
        0,
        false,
        false,
        0x8000_0000,
    );
    sim.load_elf(&elf_bytes).unwrap();
    sim.step().unwrap();
    assert_eq!(sim.state().csr.read(CSR_ACC).unwrap(), 9);
    // dmactive=1 | ndmreset=1 (bit 1) -> triggers fresh_reset on rising edge
    sim.dmi_write(0x10, 0x3).unwrap();
    // release ndmreset (dmactive=1)
    sim.dmi_write(0x10, 0x1).unwrap();
    assert_eq!(
        sim.state().csr.read(CSR_ACC).unwrap(),
        0,
        "ndmreset must atomically reset per-Hart extension state"
    );
}

#[test]
fn e3_page_straddling_32bit_custom_second_parcel_fetch_fault() {
    let (ext, _, _) = RefExtension::new(TransactionBudget::ZERO);
    // RAM size = 0x1000 (1 page). Place low 16 bits of a 32-bit custom-0 instruction at 0x0FFE;
    // second parcel at 0x1000 is out of bounds -> InstructionAccessFault with xepc=0x0FFE, xtval=0x1000,
    // instruction=None, instruction_length=None.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let custom_word = enc_custom0(0, 1, 2, 3);
    ram.lock()
        .unwrap()
        .write_half(0x0FFE, (custom_word & 0xFFFF) as u16)
        .unwrap();
    let mut core = RiscvCore::new(ram.clone(), ram);
    core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0x0FFE, 0);

    let tr = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = tr.outcome else {
        panic!("expected second-parcel fetch fault, got {:?}", tr.outcome);
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::InstructionAccessFault)
    );
    assert_eq!(trap.faulting_pc, 0x0FFE);
    assert_eq!(trap.mtval, 0x1000);
    assert_eq!(trap.instruction, None);
    assert_eq!(trap.instruction_length, None);
    let Observation::Trap(TrapRecord {
        saved_pc,
        instruction_length,
        ..
    }) = tr.observation.unwrap()
    else {
        panic!("expected TrapRecord");
    };
    assert_eq!(saved_pc, 0x0FFE);
    assert_eq!(instruction_length, None);
}

#[test]
fn e3_debug_mode_program_buffer_completion_and_rejection() {
    let (ext, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let mac = enc_custom0(0, 3, 1, 2); // RegisterCsrData -> eligible
    let pc_dep = enc_custom0(5, 4, 0, 0); // PcDependent -> excluded!
    let wr_mcycle = enc_csr(0b101, 0, machine::MCYCLE, 11);

    let mut core = core_with_code(&[enc_addi(0, 0, 0)], IsaProfile::Rv64imafdc, vec![ext]);
    core.state_mut().regs[1] = 20;
    core.state_mut().regs[2] = 22;
    core.state_mut().csr.write(machine::MCAUSE, 0x77).unwrap();
    core.state_mut().csr.write(machine::MEPC, 0x88).unwrap();
    core.state_mut().csr.write(machine::MTVAL, 0x99).unwrap();

    // Halt in Debug Mode.
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));

    let mcycle_before = core.state().csr.read(machine::MCYCLE).unwrap();
    let minstret_before = core.state().csr.read(machine::MINSTRET).unwrap();

    // 1. Eligible custom instruction completes in program buffer without auto-incrementing counters.
    assert_eq!(core.debug_execute(mac), DebugExecOutcome::Completed);
    assert_eq!(core.state().regs[3], 42);
    assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 42);
    assert_eq!(
        core.state().csr.read(machine::MCYCLE).unwrap(),
        mcycle_before
    );
    assert_eq!(
        core.state().csr.read(machine::MINSTRET).unwrap(),
        minstret_before
    );

    // 2. Explicit counter write in program buffer is preserved.
    assert_eq!(core.debug_execute(wr_mcycle), DebugExecOutcome::Completed);
    assert_eq!(core.state().csr.read(machine::MCYCLE).unwrap(), 11);

    // 3. PcDependent custom instruction is rejected (Exception -> cmderr=3) and preserves guest trap CSRs & earlier effects.
    assert_eq!(core.debug_execute(pc_dep), DebugExecOutcome::Exception);
    assert_eq!(core.state().regs[3], 42);
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x77);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x88);
    assert_eq!(core.state().csr.read(machine::MTVAL).unwrap(), 0x99);
}

#[test]
fn e3_multi_chunk_rollback_failure_and_first_write_unknown_completion() {
    /// Scripted physical port that can reject a specific write index or return UnknownCompletion.
    struct ScriptedPort {
        ram: SimpleMemory,
        write_count: usize,
        fail_on_writes: Vec<(usize, &'static str)>,
    }
    impl PhysicalAccess for ScriptedPort {
        fn access(
            &mut self,
            request: PhysicalRequest<'_>,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            let desc = request.descriptor();
            if let Some(bytes) = request.write_payload() {
                self.write_count += 1;
                let idx = self.write_count;
                if let Some(&(_, mode)) = self.fail_on_writes.iter().find(|&&(w, _)| w == idx) {
                    return match mode {
                        "reject" => Err(PhysicalAccessError::TargetRejected(
                            PhysicalTargetRejection::new(
                                desc,
                                PhysicalTargetRejectionReason::Unmapped,
                                "scripted write rejection",
                            ),
                        )),
                        "unknown" => Err(PhysicalAccessError::UnknownCompletion(
                            PhysicalUnknownCompletion {
                                request: desc,
                                context: "scripted unknown write completion".into(),
                            },
                        )),
                        _ => unreachable!(),
                    };
                }
                for (i, &b) in bytes.iter().enumerate() {
                    self.ram.write_byte(desc.paddr + i as u64, b).unwrap();
                }
                Ok(PhysicalResponse::write_ack_for(&request))
            } else {
                let mut buf = [0u8; 8];
                let n = desc.width.bytes();
                for (i, b) in buf[..n].iter_mut().enumerate() {
                    *b = self.ram.read_byte(desc.paddr + i as u64).map_err(|_| {
                        PhysicalAccessError::TargetRejected(PhysicalTargetRejection::new(
                            desc,
                            PhysicalTargetRejectionReason::Unmapped,
                            "unmapped read",
                        ))
                    })?;
                }
                Ok(PhysicalResponse::read_for(&request, &buf[..n]))
            }
        }
    }
    impl AtomicAccess for ScriptedPort {
        fn access_atomic(
            &mut self,
            _req: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            unreachable!()
        }
    }

    let (ext, _, _) = RefExtension::new(TransactionBudget {
        max_data_translations: 2,
        max_data_transactions: 6,
    });

    // Case A: Multi-chunk store succeeds rollback when 2nd write is rejected -> StoreAccessFault,
    // original bytes restored, extension state untouched, zero explicit write observations.
    let store_two = enc_custom0(2, 0, 1, 2);
    let mut mem = SimpleMemory::new(0x4000);
    mem.write_word(0, store_two).unwrap();
    mem.write_dword(0x1000, 0xAAAA_AAAA_AAAA_AAAA).unwrap();
    mem.write_dword(0x1008, 0xBBBB_BBBB_BBBB_BBBB).unwrap();
    let port = Arc::new(Mutex::new(ScriptedPort {
        ram: mem,
        write_count: 0,
        fail_on_writes: vec![(2, "reject")],
    }));
    let dummy = Arc::new(Mutex::new(SimpleMemory::new(0x10)));
    let mut core = RiscvCore::new_with_physical_ports(
        dummy.clone(),
        dummy.clone(),
        port.clone(),
        port.clone(),
    );
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_extensions(vec![ext.clone()], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;
    core.state_mut().regs[2] = 0x1111_2222_3333_4444;
    let tr = core.step_transition(true);
    assert!(matches!(
        tr.outcome,
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::StoreAccessFault)
    ));
    assert_eq!(
        port.lock().unwrap().ram.read_dword(0x1000).unwrap(),
        0xAAAA_AAAA_AAAA_AAAA
    );
    assert_eq!(core.state().csr.read(CSR_ACC).unwrap(), 0);
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec.effects.memory.iter().all(|m| m.write.is_none()),
        "rolled-back multi-chunk store must emit zero explicit write observations"
    );

    // Case B: Failed rollback (2nd write rejected AND 3rd write [rollback] rejected) -> SimulatorFailure!
    let mut mem_b = SimpleMemory::new(0x4000);
    mem_b.write_word(0, store_two).unwrap();
    let port_b = Arc::new(Mutex::new(ScriptedPort {
        ram: mem_b,
        write_count: 0,
        fail_on_writes: vec![(2, "reject"), (3, "reject")],
    }));
    let mut core_b =
        RiscvCore::new_with_physical_ports(dummy.clone(), dummy.clone(), port_b.clone(), port_b);
    core_b.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core_b.set_ram_window(0, 0x4000);
    core_b
        .set_extensions(vec![ext.clone()], CompositionRoute::Bounded)
        .unwrap();
    core_b.reset(0, 0);
    core_b.state_mut().regs[1] = 0x1000;
    core_b.state_mut().regs[2] = 0x5555;
    let tr_b = core_b.step_transition(true);
    assert!(
        matches!(tr_b.outcome, StepOutcome::SimulatorFailure(_)),
        "failed multi-chunk rollback must return SimulatorFailure before guest trap"
    );
    assert!(tr_b.observation.is_none());

    // Case C: First-write UnknownCompletion -> SimulatorFailure, zero guest trap/retirement,
    // and blocks the next deterministic turn while unresolved!
    let store_one = enc_custom0(6, 0, 1, 2);
    let mut mem_c = SimpleMemory::new(0x4000);
    mem_c.write_word(0, store_one).unwrap();
    let port_c = Arc::new(Mutex::new(ScriptedPort {
        ram: mem_c,
        write_count: 0,
        fail_on_writes: vec![(1, "unknown")],
    }));
    let mut core_c =
        RiscvCore::new_with_physical_ports(dummy.clone(), dummy, port_c.clone(), port_c);
    core_c.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core_c.set_ram_window(0, 0x4000);
    core_c
        .set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core_c.reset(0, 0);
    core_c.state_mut().regs[1] = 0x1000;
    core_c.state_mut().regs[2] = 0x9999;
    let tr_c1 = core_c.step_transition(true);
    assert!(matches!(tr_c1.outcome, StepOutcome::SimulatorFailure(_)));
    assert!(tr_c1.observation.is_none());
    assert!(core_c.unresolved_physical_access().is_some());
    // Next turn is blocked while unresolved.
    let tr_c2 = core_c.step_transition(true);
    assert!(matches!(tr_c2.outcome, StepOutcome::SimulatorFailure(_)));
    assert!(!tr_c2.control.instruction_attempted);
}

#[test]
fn e3_tlm_composition_rejects_over_budget_extension_even_with_native_opt_in() {
    let (over_budget, _, _) = RefExtension::new(TransactionBudget {
        max_data_translations: 3,
        max_data_transactions: 3,
    });
    let target = Arc::new(ZeroDelayRam::new());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64ima; // limit = 18, fetch = 6, data = 18 -> total 24 > 18
    cfg.transport = Transport::Tlm(target);
    cfg.extensions = vec![over_budget];
    cfg.allow_unbounded_native_extensions = true; // MUST be ignored on TLM!

    let image =
        Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &vec![0u8; 0x1000]).unwrap());
    let machine = Machine::new(cfg);
    assert!(matches!(
        machine.install(image),
        Err(MachineError::Extension(
            ruscv_sim::ext::ExtensionConfigError::TransactionBudgetExceeded { .. }
        ))
    ));
}

#[test]
fn e3_sv39_late_data_fault_preserves_pte_ad_update_while_rolling_back_ext_state() {
    use ruscv_sim::physical::{NativeRamBackend, ValidatedPhysicalAccess};

    // Set up Sv39 1 GiB leaf PTEs in root page table at PA 0x2000:
    // - VPN2 = 0 (VA 0x0000_0000..0x3FFF_FFFF): code+data page, V|R|W|X|U (A=1, D=1) -> PA 0x0
    // - VPN2 = 1 (VA 0x4000_0000): valid leaf with A=0, D=0 (V|R|W|U = 0x17) -> PA 0x0
    // - VPN2 = 2 (VA 0x8000_0000): invalid (0) -> StorePageFault!
    // Execute STORE_TWO at VA 0x7FFF_FFF8? Even simpler: 2-level or 4 KiB pages at VA 0x10000 (page 0, A=0,D=0)
    // and VA 0x11000 (page 1, invalid), with STORE_TWO targeting base = 0x10FF8 (chunk 0 at 0x10FF8 -> page 0,
    // chunk 1 at 0x11000 -> page 1)!
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x20000)));
    let store_two = enc_custom0(2, 0, 1, 2);
    {
        let mut m = ram.lock().unwrap();
        // Code at PA 0x0000
        m.write_word(0x0000, store_two).unwrap();
        // Root L2 table at PA 0x2000: entry 0 -> L1 table at PA 0x3000 (V=1)
        let l2_pte = ((0x3000u64 >> 12) << 10) | 0x1;
        m.write_dword(0x2000, l2_pte).unwrap();
        // L1 table at PA 0x3000: entry 0 -> L0 table at PA 0x4000 (V=1)
        let l1_pte = ((0x4000u64 >> 12) << 10) | 0x1;
        m.write_dword(0x3000, l1_pte).unwrap();
        // L0 table at PA 0x4000:
        //   VPN0 = 0 (VA 0x0000): V|R|W|X|A|D (0xCF, U=0 for S-mode execute) -> PA 0x0000 (code page)
        m.write_dword(0x4000, 0xCF).unwrap();
        //   VPN0 = 0x10 (VA 0x10000): V|R|W|U (0x17, A=0, D=0!) -> PA 0x10000
        let data_pte = ((0x10000u64 >> 12) << 10) | 0x17;
        m.write_dword(0x4000 + 0x10 * 8, data_pte).unwrap();
        //   VPN0 = 0x11 (VA 0x11000): 0 (unmapped -> StorePageFault!)
        m.write_dword(0x4000 + 0x11 * 8, 0).unwrap();
    }

    let backend_i = ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x20000));
    let backend_d = ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x20000));
    let port_i = Arc::new(Mutex::new(backend_i));
    let port_d = Arc::new(Mutex::new(backend_d));

    let (ext, _, _) = RefExtension::new(TransactionBudget {
        max_data_translations: 2,
        max_data_transactions: 6,
    });

    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x20000);
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    // Enable Sv39 pointing to root L2 table at PA 0x2000 (PPN = 2), run in S-mode with SUM=1.
    let satp = (8u64 << 60) | (0x2000u64 >> 12);
    core.state_mut().csr.write(supervisor::SATP, satp).unwrap();
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstat | mstatus::SUM)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().regs[1] = 0x10FF8; // chunk 0 on VA 0x10000 (A=0,D=0), chunk 1 on VA 0x11000 (unmapped)
    core.state_mut().regs[2] = 0x1234_5678;

    let tr = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = tr.outcome else {
        panic!("expected StorePageFault on chunk 1, got {:?}", tr.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::StorePageFault));
    assert_eq!(trap.mtval, 0x11000);

    // 1. Explicit extension state MUST be rolled back (CSR_ACC still 0).
    assert_eq!(
        core.state().csr.read_as_machine(CSR_ACC).unwrap(),
        0,
        "explicit extension state must be untouched on late data fault"
    );

    // 2. Implicit Sv39 PTE A/D update for page 0 MUST persist in physical memory!
    let updated_pte = ram.lock().unwrap().read_dword(0x4000 + 0x10 * 8).unwrap();
    assert_ne!(updated_pte & (1 << 6), 0, "PTE A bit must be committed");
    assert_ne!(updated_pte & (1 << 7), 0, "PTE D bit must be committed");

    // 3. Observation TrapRecord MUST include the implicit PTE A/D write!
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec.effects.memory.iter().any(|m| m.implicit),
        "TrapRecord must record the committed implicit Sv39 PTE A/D update"
    );
}

#[test]
fn e3_store_followed_by_trap_leaves_backing_bytes_and_observation_unchanged() {
    #[derive(Debug)]
    struct StoreThenTrapExt(ExtensionDescriptor);
    impl IsaExtension for StoreThenTrapExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let addr = host.read_gpr(1);
            // Issue a valid store first, then trap IllegalInstruction.
            host.store(
                addr,
                PhysicalWidth::Doubleword,
                &0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes(),
            )?;
            Err(ExtensionExecError::illegal_instruction())
        }
    }

    let ext = Arc::new(StoreThenTrapExt(ExtensionDescriptor {
        id: ExtensionId::new("store_then_trap", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 1,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, enc_custom0(0, 0, 1, 0)).unwrap();
        m.write_dword(0x1000, 0x1111_2222_3333_4444).unwrap();
    }
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;

    let tr = core.step_transition(true);
    assert!(matches!(
        tr.outcome,
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        0x1111_2222_3333_4444,
        "backing bytes must remain unchanged when a store is followed by a trap"
    );
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec.effects.memory.iter().all(|m| m.write.is_none()),
        "trap observation must contain zero explicit write effects"
    );
}

#[test]
fn e3_swallowed_budget_or_unknown_completion_still_fails_and_blocks_machine_grant() {
    #[derive(Debug)]
    struct SwallowingExt(ExtensionDescriptor);
    impl IsaExtension for SwallowingExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let base = host.read_gpr(1);
            match instr.claim_index {
                // Attempts 3 loads (exceeding budget of 1), SWALLOWS the error, and returns Ok!
                0 => {
                    let _ = host.load(base, PhysicalWidth::Doubleword);
                    let _ = host.load(base.wrapping_add(8), PhysicalWidth::Doubleword);
                    let _ = host.load(base.wrapping_add(16), PhysicalWidth::Doubleword);
                    Ok(ExtensionExecOutcome::default())
                }
                // Issues a 1-chunk store via store_multi_chunk (which hits UnknownCompletion),
                // SWALLOWS the error, and returns Ok!
                1 => {
                    let _ = host.store_multi_chunk(&[ExtensionStoreChunk {
                        vaddr: base,
                        width: PhysicalWidth::Doubleword,
                        bytes: 0x1234u64.to_le_bytes(),
                    }]);
                    Ok(ExtensionExecOutcome::default())
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(SwallowingExt(ExtensionDescriptor {
        id: ExtensionId::new("swallowing", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 2,
        },
    }));

    // 1. Swallowed budget overshoot MUST still return SimulatorFailure and issue zero
    //    backend data requests after the budget latch trips!
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };
    struct CountingDataPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        data_requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingDataPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.data_requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingDataPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.data_requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    ram.lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 1, 0))
        .unwrap();
    let data_requests = Arc::new(AtomicUsize::new(0));
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let port_d = Arc::new(Mutex::new(CountingDataPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        data_requests: data_requests.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram, port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_extensions(vec![ext.clone()], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;
    assert!(
        matches!(core.step_outcome(), StepOutcome::SimulatorFailure(_)),
        "Hart-latched budget overshoot must override handler Ok return"
    );
    assert_eq!(
        data_requests.load(Ordering::SeqCst),
        1,
        "only the first in-budget load may reach the backend; swallowed budget overshoot must block subsequent requests"
    );

    // 2. Swallowed UnknownCompletion at the deterministic Machine/TLM grant boundary:
    //    returns SimulatorFailure, emits zero guest trap/retirement, and blocks the next grant!
    use ruscv_sim::blocking::{
        BlockingCommand, BlockingDebug, BlockingTarget, BlockingTransaction, Femtoseconds,
    };
    #[derive(Debug)]
    struct UnknownOnWriteTarget(ZeroDelayRam);
    impl BlockingTarget for UnknownOnWriteTarget {
        fn b_transport(&self, tx: &mut BlockingTransaction<'_>) {
            if tx.command() == BlockingCommand::Write {
                tx.extension_mut().mark_outcome_unknown();
                return;
            }
            self.0.b_transport(tx);
        }
        fn declared_max_delay(&self) -> Femtoseconds {
            Femtoseconds::ZERO
        }
        fn transport_dbg(&self, dbg: &mut BlockingDebug<'_>) -> usize {
            self.0.transport_dbg(dbg)
        }
        fn transport_reset(&self) -> bool {
            self.0.transport_reset()
        }
    }

    let mut bytes = vec![0u8; 0x2000];
    // 0x00: ADDI x1, x0, 0 (actually load 0x8000_1000 via AUIPC + ADDI!)
    let auipc_x1 = (1u32 << 12) | (1 << 7) | 0x17; // x1 = PC + 0x1000 = 0x8000_1000
    let sw_ext = enc_custom0(1, 0, 1, 0);
    bytes[0..4].copy_from_slice(&auipc_x1.to_le_bytes());
    bytes[4..8].copy_from_slice(&sw_ext.to_le_bytes());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.transport = Transport::Tlm(Arc::new(UnknownOnWriteTarget(ZeroDelayRam::new())));
    cfg.extensions = vec![ext];
    let image = Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &bytes).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Step 1: AUIPC x1, 1 -> retires cleanly.
    let t0 = machine.step(true).unwrap();
    assert!(matches!(
        t0.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t0);

    // Step 2: sw_ext hits UnknownCompletion, swallows it, yet Machine MUST fail with SimulatorFailure
    //         and zero guest observation, and block the next grant!
    let t1 = machine.step(true).unwrap();
    assert!(
        matches!(t1.hart().outcome, StepOutcome::SimulatorFailure(_)),
        "swallowed UnknownCompletion must still surface SimulatorFailure at Machine boundary"
    );
    assert!(t1.hart().observation.is_none());
    assert!(t1.boundary().uncertain);
    drop(t1);

    // Step 3: Next deterministic grant MUST be blocked while unresolved!
    assert!(
        matches!(machine.step(true), Err(MachineError::UnknownCompletion)),
        "unresolved UnknownCompletion must block the next deterministic Machine grant"
    );
}

#[test]
fn e1_e3_set_isa_profile_and_state_mut_replacement_keep_registry_and_state_synced() {
    let (ext, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let mac = enc_custom0(0, 3, 1, 2);
    let mut core = core_with_code(&[mac], IsaProfile::Rv64imafdc, vec![ext]);

    // 1. Changing ISA profile after set_extensions re-validates and updates misa coherently.
    core.set_isa_profile(IsaProfile::Rv64ima).unwrap();
    let expected_misa = IsaProfile::Rv64ima.misa_value() | ruscv_sim::csr::MISA_X_BIT;
    assert_eq!(core.state().csr.read(machine::MISA).unwrap(), expected_misa);

    // 2. Replacing CoreState via state_mut() with CoreState::default() must NOT panic on next step!
    *core.state_mut() = ruscv_sim::CoreState::default();
    core.state_mut().regs[1] = 10;
    core.state_mut().regs[2] = 20;
    let out = core.step_outcome();
    assert!(
        matches!(out, StepOutcome::InstructionRetired(_)),
        "state_mut replacement must re-sync extension state without panicking, got {out:?}"
    );
    assert_eq!(core.state().regs[3], 30);
}

#[test]
fn e3_dm_dmi_program_buffer_cmderr_3_for_pc_dep_and_guest_only_csr() {
    // Guest-only extension with CSR 0x820 (`program_buffer_eligible: false`).
    #[derive(Debug)]
    struct GuestOnlyCsrExt(ExtensionDescriptor);
    impl IsaExtension for GuestOnlyCsrExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn inspect_csr(
            &self,
            _state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            if addr == 0x820 {
                Ok(0x42)
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            self.inspect_csr(state, addr, ctx)
        }
    }

    let (ref_ext, _, _) = RefExtension::new(TransactionBudget::ZERO);
    let guest_only_ext = Arc::new(GuestOnlyCsrExt(ExtensionDescriptor {
        id: ExtensionId::new("guest_only_csr", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![],
        csrs: vec![CsrRange::single(0x820)],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));

    const DMCONTROL: u8 = 0x10;
    const ABSTRACTCS: u8 = 0x16;
    const COMMAND: u8 = 0x17;
    const PROGBUF0: u8 = 0x20;
    const PROGBUF1: u8 = 0x21;
    const EBREAK: u32 = 0x0010_0073;
    // Abstract command: cmdtype=0, aarsize=3, postexec=1 (bit 18), transfer=0
    const POSTEXEC_CMD: u32 = (3 << 20) | (1 << 18);

    let mut core = core_with_code(
        &[enc_addi(1, 0, 10), enc_addi(2, 0, 20), enc_addi(0, 0, 0)],
        IsaProfile::Rv64imafdc,
        vec![ref_ext, guest_only_ext],
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    core.state_mut().csr.write(machine::MCAUSE, 0x55).unwrap();
    core.state_mut().csr.write(machine::MEPC, 0x66).unwrap();

    let mut dm = ruscv_sim::DebugModule::new();
    // Halt via DMCONTROL (dmactive=1 | haltreq=1<<31)
    dm.dmi_write(&mut core, DMCONTROL, 1 | (1 << 31));
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    let mcycle_before = core.state().csr.read(machine::MCYCLE).unwrap();
    let minstret_before = core.state().csr.read(machine::MINSTRET).unwrap();

    let run_progbuf =
        |dm: &mut ruscv_sim::DebugModule, core: &mut RiscvCore, w0: u32, w1: u32| -> u32 {
            dm.dmi_write(core, PROGBUF0, w0);
            dm.dmi_write(core, PROGBUF1, w1);
            dm.dmi_write(core, COMMAND, POSTEXEC_CMD);
            while dm.busy() {
                let _ = dm.advance(core);
            }
            (dm.dmi_read(core, ABSTRACTCS) >> 8) & 0b111
        };

    // 1. Eligible custom instruction in PROGBUF0 completes with cmderr == 0 and counters unchanged.
    let cmderr = run_progbuf(&mut dm, &mut core, enc_custom0(0, 3, 1, 2), EBREAK);
    assert_eq!(cmderr, 0, "eligible custom op must complete with cmderr=0");
    assert_eq!(core.state().regs[3], 30);
    assert_eq!(
        core.state().csr.read(machine::MCYCLE).unwrap(),
        mcycle_before
    );
    assert_eq!(
        core.state().csr.read(machine::MINSTRET).unwrap(),
        minstret_before
    );

    // 2. PcDependent custom instruction in PROGBUF0 fails with cmderr == 3 and preserves guest trap CSRs.
    let cmderr = run_progbuf(&mut dm, &mut core, enc_custom0(5, 4, 0, 0), EBREAK);
    assert_eq!(
        cmderr, 3,
        "PcDependent custom op in program buffer must set cmderr=3"
    );
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x55);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x66);

    // Clear cmderr (W1C bits 10:8).
    dm.dmi_write(&mut core, ABSTRACTCS, 0b111 << 8);

    // 3. Guest-only extension CSR (0x820) read via Zicsr in PROGBUF0 MUST also set cmderr == 3!
    let cmderr = run_progbuf(&mut dm, &mut core, enc_csr(0b010, 5, 0x820, 0), EBREAK);
    assert_eq!(
        cmderr, 3,
        "guest-only extension CSR in program buffer must set cmderr=3"
    );
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x55);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x66);
}

#[test]
fn e3_late_snapshot_fault_rolls_back_earlier_store_and_reports_store_access_fault() {
    #[derive(Debug)]
    struct MixStoreExt(ExtensionDescriptor);
    impl IsaExtension for MixStoreExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let a = host.read_gpr(1);
            let b = host.read_gpr(2);
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: a,
                width: PhysicalWidth::Doubleword,
                bytes: 0xDEAD_BEEFu64.to_le_bytes(),
            }])?;
            // B is unmapped -> snapshot read at commit must roll back A and report StoreAccessFault(B)!
            host.store(b, PhysicalWidth::Doubleword, &0xCAFEu64.to_le_bytes())?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(MixStoreExt(ExtensionDescriptor {
        id: ExtensionId::new("mix_snapshot_fault", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 6,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, enc_custom0(0, 0, 1, 2)).unwrap();
        m.write_dword(0x1000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    }
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x10000);
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;
    core.state_mut().regs[2] = 0x9000; // out of bounds (RAM is 0x4000)

    let tr = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = tr.outcome else {
        panic!("expected StoreAccessFault, got {:?}", tr.outcome);
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(trap.mtval, 0x9000);
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "earlier committed store A must be rolled back when snapshot for B faults"
    );
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(trap_rec.effects.memory.iter().all(|m| m.write.is_none()));
}

#[test]
fn e3_unknown_completion_blocks_further_same_turn_backend_requests() {
    struct CountingUnknownPort {
        ram: SimpleMemory,
        saw_unknown: bool,
        requests_after_unknown: usize,
    }
    impl PhysicalAccess for CountingUnknownPort {
        fn access(
            &mut self,
            request: PhysicalRequest<'_>,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            if self.saw_unknown {
                self.requests_after_unknown += 1;
            }
            let desc = request.descriptor();
            if request.write_payload().is_some() {
                self.saw_unknown = true;
                return Err(PhysicalAccessError::UnknownCompletion(
                    PhysicalUnknownCompletion {
                        request: desc,
                        context: "unknown write".into(),
                    },
                ));
            }
            let mut buf = [0u8; 8];
            let n = desc.width.bytes();
            for (i, b) in buf[..n].iter_mut().enumerate() {
                *b = self.ram.read_byte(desc.paddr + i as u64).unwrap();
            }
            Ok(PhysicalResponse::read_for(&request, &buf[..n]))
        }
    }
    impl AtomicAccess for CountingUnknownPort {
        fn access_atomic(
            &mut self,
            _req: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            unreachable!()
        }
    }

    #[derive(Debug)]
    struct KeepGoingAfterUnknownExt(ExtensionDescriptor);
    impl IsaExtension for KeepGoingAfterUnknownExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let a = host.read_gpr(1);
            let _ = host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: a,
                width: PhysicalWidth::Doubleword,
                bytes: 1u64.to_le_bytes(),
            }]);
            // Handler catches UnknownCompletion and tries another load in the SAME turn!
            let _ = host.load(a, PhysicalWidth::Doubleword);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(KeepGoingAfterUnknownExt(ExtensionDescriptor {
        id: ExtensionId::new("keep_going_unknown", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 4,
        },
    }));

    let mut mem = SimpleMemory::new(0x4000);
    mem.write_word(0, enc_custom0(0, 0, 1, 0)).unwrap();
    let port = Arc::new(Mutex::new(CountingUnknownPort {
        ram: mem,
        saw_unknown: false,
        requests_after_unknown: 0,
    }));
    let dummy = Arc::new(Mutex::new(SimpleMemory::new(0x10)));
    let mut core =
        RiscvCore::new_with_physical_ports(dummy.clone(), dummy, port.clone(), port.clone());
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x4000);
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;

    assert!(matches!(
        core.step_outcome(),
        StepOutcome::SimulatorFailure(_)
    ));
    assert_eq!(
        port.lock().unwrap().requests_after_unknown,
        0,
        "backend must receive ZERO requests in the same turn after UnknownCompletion"
    );
}

#[test]
fn e3_store_ordering_and_multiple_gpr_writes_in_commit_record() {
    #[derive(Debug)]
    struct OrderAndMultiGprExt(ExtensionDescriptor);
    impl IsaExtension for OrderAndMultiGprExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let a = host.read_gpr(10);
            // 1. store(A, 1), then load(A) -> must see 1!
            host.store(a, PhysicalWidth::Doubleword, &1u64.to_le_bytes())?;
            let seen = u64::from_le_bytes(host.load(a, PhysicalWidth::Doubleword)?);
            // 2. store(A, 10) then store_multi_chunk([(A, 2)]) -> final memory value must be 2!
            host.store(a, PhysicalWidth::Doubleword, &10u64.to_le_bytes())?;
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: a,
                width: PhysicalWidth::Doubleword,
                bytes: 2u64.to_le_bytes(),
            }])?;
            // 3. Write two distinct GPRs (x1 and x2) -> CommitRecord must capture BOTH!
            host.write_gpr(1, seen);
            host.write_gpr(2, 0x22);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(OrderAndMultiGprExt(ExtensionDescriptor {
        id: ExtensionId::new("order_and_multi_gpr", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 4,
            max_data_transactions: 8,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    ram.lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 0, 0))
        .unwrap();
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x4000);
    core.set_extensions(vec![ext], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[10] = 0x1000;

    let tr = core.step_transition(true);
    assert!(matches!(tr.outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(
        core.state().regs[1],
        1,
        "load after deferred store must observe stored value"
    );
    assert_eq!(core.state().regs[2], 0x22);
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        2,
        "store(A, 10) followed by store_multi_chunk([(A, 2)]) must retire with 2 at A"
    );
    let Observation::Commit(rec) = tr.observation.unwrap() else {
        panic!("expected CommitRecord");
    };
    assert_eq!(
        rec.effects.gpr.len(),
        2,
        "CommitRecord must record both x1 and x2 writes"
    );
    assert!(rec.effects.gpr.iter().any(|w| w.index == 1 && w.after == 1));
    assert!(rec
        .effects
        .gpr
        .iter()
        .any(|w| w.index == 2 && w.after == 0x22));
}

#[test]
fn e2_non_fp_profile_standard_extension_reaches_fflags_and_read_side_effect_updates_xs_sd() {
    #[derive(Debug, Clone)]
    struct ReadDirtyState {
        val: u64,
        xs: ExtensionStatus,
    }
    impl ExtensionState for ReadDirtyState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
        fn xs_status(&self) -> ExtensionStatus {
            self.xs
        }
    }

    #[derive(Debug)]
    struct StdFflagsAndReadDirtyExt(ExtensionDescriptor);
    impl IsaExtension for StdFflagsAndReadDirtyExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(ReadDirtyState {
                val: 0x19,
                xs: ExtensionStatus::Clean,
            })
        }
        fn inspect_csr(
            &self,
            state: &dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            if addr == 0x001 {
                Ok(state.as_any().downcast_ref::<ReadDirtyState>().unwrap().val)
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            if addr == 0x001 {
                let st = state.as_any_mut().downcast_mut::<ReadDirtyState>().unwrap();
                // Read-side-effect transitions XS from Clean to Dirty!
                st.xs = ExtensionStatus::Dirty;
                Ok(st.val)
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, CsrError> {
            if addr == 0x001 {
                let st = state.as_any_mut().downcast_mut::<ReadDirtyState>().unwrap();
                st.val = value & 0x1F;
                Ok(CsrWriteOutcome {
                    new_value: st.val,
                    side_effects: CsrSideEffects::default(),
                })
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
    }

    let ext = Arc::new(StdFflagsAndReadDirtyExt(ExtensionDescriptor {
        id: ExtensionId::new("zfinx_like", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "Zfinx-test".into(),
            spec_version: "1.0".into(),
            ratified: false,
            misa_bit: None,
        },
        encodings: vec![],
        csrs: vec![CsrRange::single(0x001)],
        has_state: true,
        context_status: ContextStatusClass::UserCustomXs,
        program_buffer_eligible: true,
        budget: TransactionBudget::ZERO,
    }));

    // Read-only CSRRS x1, 0x001, x0 on rv64ima (no base FP!) -> reaches bank AND marks XS=Dirty!
    let mut core = core_with_code(
        &[enc_csr(0b010, 1, 0x001, 0)],
        IsaProfile::Rv64ima,
        vec![ext],
    );
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::XS,
        mstatus::XS_CLEAN
    );
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::SD,
        0
    );

    // Abstract debug read/write also reaches the registered 0x001 bank on rv64ima.
    assert_eq!(core.debug_read_csr(0x001).unwrap(), 0x19);
    core.debug_write_csr(0x001, 0x15).unwrap();
    assert_eq!(core.debug_read_csr(0x001).unwrap(), 0x15);

    // Guest read-only CSRRS reaches bank and updates BOTH mstatus and sstatus XS/SD!
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[1], 0x15);
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    let sstat = core.state().csr.read(supervisor::SSTATUS).unwrap();
    assert_eq!(mstat & mstatus::XS, mstatus::XS_DIRTY);
    assert_eq!(sstat & mstatus::XS, mstatus::XS_DIRTY);
    assert_ne!(mstat & mstatus::SD, 0);
    assert_ne!(sstat & mstatus::SD, 0);
}

#[test]
fn e2_public_elf_counting_bank_matrix_with_observation_on_and_off() {
    for observe in [false, true] {
        let (ext, reads, writes) = RefExtension::new(TransactionBudget::ZERO);
        let program = [
            enc_addi(1, 0, 0x123),
            enc_addi(3, 0, 0x456),
            // CSRRW x0, CSR_ACC, x1 -> (0, 1)
            enc_csr(0b001, 0, CSR_ACC, 1),
            // CSRRW x2, CSR_ACC, x3 -> (1, 1)
            enc_csr(0b001, 2, CSR_ACC, 3),
            // CSRRWI x0, CSR_ACC, 7 -> (0, 1)
            enc_csr(0b101, 0, CSR_ACC, 7),
            // CSRRWI x14, CSR_ACC, 5 -> (1, 1), delivers old value 7 to x14
            enc_csr(0b101, 14, CSR_ACC, 5),
            // auipc x15, 0 (PC = ram_base + 0x18) + sd x14, 0x1E8(x15) -> RAM offset 0x200
            (15u32 << 7) | 0x17,
            ((0x1E8u32 >> 5) << 25)
                | (14u32 << 20)
                | (15u32 << 15)
                | (0b011u32 << 12)
                | ((0x1E8u32 & 0x1F) << 7)
                | 0x23,
            // CSRRS x4, CSR_ACC, x0 -> (1, 0)
            enc_csr(0b010, 4, CSR_ACC, 0),
            // CSRRC x5, CSR_ACC, x0 -> (1, 0)
            enc_csr(0b011, 5, CSR_ACC, 0),
            // CSRRSI x6, CSR_ACC, 0 -> (1, 0)
            enc_csr(0b110, 6, CSR_ACC, 0),
            // CSRRCI x7, CSR_ACC, 0 -> (1, 0)
            enc_csr(0b111, 7, CSR_ACC, 0),
            // CSRRS x8, CSR_ACC, x9 (x9 == 0) -> (1, 1)
            enc_csr(0b010, 8, CSR_ACC, 9),
            // CSRRC x10, CSR_ACC, x9 (x9 == 0) -> (1, 1)
            enc_csr(0b011, 10, CSR_ACC, 9),
            // CSRRSI x11, CSR_ACC, 8 -> (1, 1)
            enc_csr(0b110, 11, CSR_ACC, 8),
            // CSRRCI x12, CSR_ACC, 1 -> (1, 1)
            enc_csr(0b111, 12, CSR_ACC, 1),
            // RO rejection: CSRRS x13, CSR_RO_ID, x9 (x9 == 0) -> (0, 0) + IllegalInstruction
            enc_csr(0b010, 13, CSR_RO_ID, 9),
        ];
        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.extensions = vec![ext];
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();

        let expected: &[(usize, usize, bool)] = &[
            (0, 0, true),  // addi x1
            (0, 0, true),  // addi x3
            (0, 1, true),  // CSRRW rd=x0
            (1, 1, true),  // CSRRW rd!=x0
            (0, 1, true),  // CSRRWI rd=x0
            (1, 1, true),  // CSRRWI rd!=x0
            (0, 0, true),  // auipc x15, 0
            (0, 0, true),  // sd x14, 0x1E8(x15)
            (1, 0, true),  // CSRRS rs1=x0
            (1, 0, true),  // CSRRC rs1=x0
            (1, 0, true),  // CSRRSI uimm=0
            (1, 0, true),  // CSRRCI uimm=0
            (1, 1, true),  // CSRRS rs1!=x0 (val=0)
            (1, 1, true),  // CSRRC rs1!=x0 (val=0)
            (1, 1, true),  // CSRRSI uimm!=0
            (1, 1, true),  // CSRRCI uimm!=0
            (0, 0, false), // RO CSR write rejection
        ];

        for (i, &(exp_r, exp_w, expect_retire)) in expected.iter().enumerate() {
            let turn = machine.step(observe).unwrap();
            if expect_retire {
                assert!(
                    matches!(turn.hart().outcome, StepOutcome::InstructionRetired(_)),
                    "ELF step {i} (observe={observe}) must retire"
                );
            } else {
                assert!(
                    matches!(
                        turn.hart().outcome,
                        StepOutcome::TrapEntered(t)
                            if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
                    ),
                    "ELF step {i} (observe={observe}) must trap IllegalInstruction"
                );
            }
            assert_eq!(
                (reads.load(Ordering::SeqCst), writes.load(Ordering::SeqCst)),
                (exp_r, exp_w),
                "ELF step {i} (observe={observe}) read/write count mismatch"
            );
            if i == 5 && observe {
                let Observation::Commit(ref rec) = turn.hart().observation.as_ref().unwrap() else {
                    panic!("expected CommitRecord for CSRRWI rd!=x0");
                };
                let acc = rec.effects.csr.iter().find(|c| c.addr == CSR_ACC).unwrap();
                assert_eq!(acc.old_value, Some(7));
                assert_eq!(acc.new_value, 5);
                assert!(acc.wrote);
            }
            reads.store(0, Ordering::SeqCst);
            writes.store(0, Ordering::SeqCst);
        }
        let observed_x14 =
            u64::from_le_bytes(machine.read_mem(0x200, 8).unwrap().try_into().unwrap());
        assert_eq!(
            observed_x14, 7,
            "CSRRWI rd!=x0 must deliver old CSR value to rd (observe={observe})"
        );
    }
}

#[test]
fn e3_swallowed_translation_trap_rolls_back_earlier_store_and_preserves_trap_observation() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct WindowCountingPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        counting: Arc<std::sync::atomic::AtomicBool>,
        counted: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for WindowCountingPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            if self.counting.load(Ordering::SeqCst) {
                self.counted.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.access(request)
        }
    }
    impl AtomicAccess for WindowCountingPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            if self.counting.load(Ordering::SeqCst) {
                self.counted.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct StoreThenSwallowedLoadFaultExt {
        desc: ExtensionDescriptor,
        counting: Arc<std::sync::atomic::AtomicBool>,
    }
    impl IsaExtension for StoreThenSwallowedLoadFaultExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let mapped = host.read_gpr(1);
            let unmapped = host.read_gpr(2);
            // Queue a valid store, then trigger a load on an unmapped Sv39 page (which flushes
            // the earlier store before translating `unmapped`), SWALLOW the trap, attempt another
            // store and load while counting backend requests, and return Ok.
            host.store(
                mapped,
                PhysicalWidth::Doubleword,
                &0x1111_2222_3333_4444u64.to_le_bytes(),
            )?;
            let _ = host.load(unmapped, PhysicalWidth::Doubleword);
            self.counting.store(true, Ordering::SeqCst);
            let _ = host.store(
                mapped.wrapping_add(8),
                PhysicalWidth::Doubleword,
                &0x9999_8888_7777_6666u64.to_le_bytes(),
            );
            let _ = host.load(mapped.wrapping_add(8), PhysicalWidth::Doubleword);
            self.counting.store(false, Ordering::SeqCst);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let counting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let post_trap_requests = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(StoreThenSwallowedLoadFaultExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("swallowed-tr-trap", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 4,
                max_data_transactions: 8,
            },
        },
        counting: counting.clone(),
    });

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x20000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0x0000, enc_custom0(0, 0, 1, 2)).unwrap();
        // L2 at PA 0x2000 -> L1 at PA 0x3000 -> L0 at PA 0x4000
        m.write_dword(0x2000, ((0x3000u64 >> 12) << 10) | 0x1)
            .unwrap();
        m.write_dword(0x3000, ((0x4000u64 >> 12) << 10) | 0x1)
            .unwrap();
        // VPN0 = 0 (code): V|R|W|X|A|D
        m.write_dword(0x4000, 0xCF).unwrap();
        // VPN0 = 0x10 (VA 0x10000 -> PA 0x10000): V|R|W|U|A|D
        m.write_dword(0x4000 + 0x10 * 8, ((0x10000u64 >> 12) << 10) | 0xD7)
            .unwrap();
        // VPN0 = 0x11 (VA 0x11000): unmapped -> LoadPageFault
        m.write_dword(0x4000 + 0x11 * 8, 0).unwrap();
        // Seed backing bytes at PA 0x10000
        m.write_dword(0x10000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
        m.write_dword(0x10008, 0).unwrap();
    }

    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x20000),
    )));
    let port_d = Arc::new(Mutex::new(WindowCountingPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x20000)),
        counting,
        counted: post_trap_requests.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x20000);
    core.set_extensions(vec![ext], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);
    let satp = (8u64 << 60) | (0x2000u64 >> 12);
    core.state_mut().csr.write(supervisor::SATP, satp).unwrap();
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstat | mstatus::SUM)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().regs[1] = 0x10000;
    core.state_mut().regs[2] = 0x11000;

    let tr = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = tr.outcome else {
        panic!("expected LoadPageFault trap, got {:?}", tr.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
    assert_eq!(trap.mtval, 0x11000);
    assert_eq!(
        ram.lock().unwrap().read_dword(0x10000).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "flushed store before swallowed translation trap must be rolled back"
    );
    assert_eq!(
        post_trap_requests.load(Ordering::SeqCst),
        0,
        "latched translation trap must block subsequent host accesses before reaching the backend"
    );
    assert_eq!(
        ram.lock().unwrap().read_dword(0x10008).unwrap(),
        0,
        "post-trap store attempt must not commit"
    );
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec
            .effects
            .memory
            .iter()
            .all(|m| m.implicit || m.write.is_none()),
        "TrapRecord must not contain any explicit write effects: {:?}",
        trap_rec.effects.memory
    );
}

#[test]
fn e3_extension_access_enforces_physical_storage_alignment_like_standard_hart() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct CountingDataPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingDataPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingDataPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct WordAccessExt(ExtensionDescriptor);
    impl IsaExtension for WordAccessExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let addr = host.read_gpr(1);
            match instr.claim_index {
                0 => {
                    let bytes = host.load(addr, PhysicalWidth::Word)?;
                    host.write_gpr(2, u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64);
                    Ok(ExtensionExecOutcome::default())
                }
                1 => {
                    host.store(addr, PhysicalWidth::Word, &0xDEAD_BEEFu32.to_le_bytes())?;
                    Ok(ExtensionExecOutcome::default())
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(WordAccessExt(ExtensionDescriptor {
        id: ExtensionId::new("word-align-ext", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 2,
        },
    }));

    // Standard lw x2, 0(x1) | sw x2, 0(x1) vs Extension word load | store at guest 0x1004
    // with native RAM storage alignment starting at 0x1001 (storage offset = 3, misaligned for Word).
    let lw_x2_0_x1 = (1u32 << 15) | (0b010u32 << 12) | (2u32 << 7) | 0x03;
    let sw_x2_0_x1 = (2u32 << 20) | (1u32 << 15) | (0b010u32 << 12) | 0x23;
    let ext_lw = enc_custom0(0, 0, 1, 0);
    let ext_sw = enc_custom0(1, 0, 1, 0);

    for (label, instr, expected_cause) in [
        ("standard lw", lw_x2_0_x1, ExceptionCause::LoadAccessFault),
        ("extension load", ext_lw, ExceptionCause::LoadAccessFault),
        ("standard sw", sw_x2_0_x1, ExceptionCause::StoreAccessFault),
        ("extension store", ext_sw, ExceptionCause::StoreAccessFault),
    ] {
        let code_ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        code_ram.lock().unwrap().write_word(0, instr).unwrap();
        let data_ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let data_requests = Arc::new(AtomicUsize::new(0));
        let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(code_ram.clone(), 0, 0x1000),
        )));
        let port_d = Arc::new(Mutex::new(CountingDataPort {
            inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(
                data_ram.clone(),
                0x1001,
                0x1000,
            )),
            requests: data_requests.clone(),
        }));
        let mut core = RiscvCore::new_with_physical_ports(code_ram, data_ram, port_i, port_d);
        core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
        core.set_physical_storage_alignment(0x1001, 0x1000);
        core.set_extensions(vec![ext.clone()], CompositionRoute::Bounded)
            .unwrap();
        core.reset(0, 0);
        core.state_mut().regs[1] = 0x1004;

        let out = core.step_outcome();
        let StepOutcome::TrapEntered(trap) = out else {
            panic!("{label}: expected {expected_cause:?}, got {out:?}");
        };
        assert_eq!(trap.cause, Trap::Exception(expected_cause), "{label}");
        assert_eq!(trap.mtval, 0x1004, "{label}");
        assert_eq!(
            data_requests.load(Ordering::SeqCst),
            0,
            "{label}: storage-misaligned access must be rejected before reaching the backend"
        );
    }
}

#[test]
fn e3_failed_rollback_after_translation_trap_preserves_original_hart_state_on_simulator_failure() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        PhysicalTargetRejection, PhysicalTargetRejectionReason, ValidatedPhysicalAccess,
    };

    struct RejectSecondWritePort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        write_count: usize,
    }
    impl PhysicalAccess for RejectSecondWritePort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            let desc = request.descriptor();
            if request.write_payload().is_some() {
                self.write_count += 1;
                if self.write_count == 2 {
                    return Err(PhysicalAccessError::TargetRejected(
                        PhysicalTargetRejection::new(
                            desc,
                            PhysicalTargetRejectionReason::Unmapped,
                            "injected restoration write rejection",
                        ),
                    ));
                }
            }
            self.inner.access(request)
        }
    }
    impl AtomicAccess for RejectSecondWritePort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct FlushStoreThenUnmappedLoadExt(ExtensionDescriptor);
    impl IsaExtension for FlushStoreThenUnmappedLoadExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let mapped = host.read_gpr(1);
            let unmapped = host.read_gpr(2);
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: mapped,
                width: PhysicalWidth::Doubleword,
                bytes: 0x1111_2222_3333_4444u64.to_le_bytes(),
            }])?;
            let _ = host.load(unmapped, PhysicalWidth::Doubleword)?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(FlushStoreThenUnmappedLoadExt(ExtensionDescriptor {
        id: ExtensionId::new("failed-rb-tr-trap", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 3,
            max_data_transactions: 6,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x20000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0x0000, enc_custom0(0, 0, 1, 2)).unwrap();
        m.write_dword(0x2000, ((0x3000u64 >> 12) << 10) | 0x1)
            .unwrap();
        m.write_dword(0x3000, ((0x4000u64 >> 12) << 10) | 0x1)
            .unwrap();
        m.write_dword(0x4000, 0xCF).unwrap();
        m.write_dword(0x4000 + 0x10 * 8, ((0x10000u64 >> 12) << 10) | 0xD7)
            .unwrap();
        m.write_dword(0x4000 + 0x11 * 8, 0).unwrap();
        m.write_dword(0x10000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    }

    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x20000),
    )));
    let port_d = Arc::new(Mutex::new(RejectSecondWritePort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x20000)),
        write_count: 0,
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram, port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x20000);
    core.set_extensions(vec![ext], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);
    let satp = (8u64 << 60) | (0x2000u64 >> 12);
    core.state_mut().csr.write(supervisor::SATP, satp).unwrap();
    core.state_mut().csr.write(machine::MTVEC, 0x8000).unwrap();
    core.state_mut()
        .csr
        .write(supervisor::STVEC, 0x9000)
        .unwrap();
    let mstat = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstat | mstatus::SUM)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().regs[1] = 0x10000;
    core.state_mut().regs[2] = 0x11000;

    let pc_before = core.state().pc;
    let priv_before = core.state().privilege;
    let mcycle_before = core.state().csr.read_as_machine(machine::MCYCLE).unwrap();
    let mcause_before = core.state().csr.read_as_machine(machine::MCAUSE).unwrap();
    let mepc_before = core.state().csr.read_as_machine(machine::MEPC).unwrap();
    let mtval_before = core.state().csr.read_as_machine(machine::MTVAL).unwrap();
    let scause_before = core
        .state()
        .csr
        .read_as_machine(supervisor::SCAUSE)
        .unwrap();
    let sepc_before = core.state().csr.read_as_machine(supervisor::SEPC).unwrap();
    let stval_before = core.state().csr.read_as_machine(supervisor::STVAL).unwrap();

    let out = core.step_outcome();
    assert!(
        matches!(out, StepOutcome::SimulatorFailure(_)),
        "rejected restoration write must return SimulatorFailure, got {out:?}"
    );
    assert_eq!(core.state().pc, pc_before, "PC must not enter trap handler");
    assert_eq!(
        core.state().privilege,
        priv_before,
        "privilege must remain unchanged on SimulatorFailure"
    );
    assert_eq!(
        core.state().csr.read_as_machine(machine::MCYCLE).unwrap(),
        mcycle_before,
        "mcycle must not advance on SimulatorFailure"
    );
    assert_eq!(
        core.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
        mcause_before
    );
    assert_eq!(
        core.state().csr.read_as_machine(machine::MEPC).unwrap(),
        mepc_before
    );
    assert_eq!(
        core.state().csr.read_as_machine(machine::MTVAL).unwrap(),
        mtval_before
    );
    assert_eq!(
        core.state()
            .csr
            .read_as_machine(supervisor::SCAUSE)
            .unwrap(),
        scause_before
    );
    assert_eq!(
        core.state().csr.read_as_machine(supervisor::SEPC).unwrap(),
        sepc_before
    );
    assert_eq!(
        core.state().csr.read_as_machine(supervisor::STVAL).unwrap(),
        stval_before
    );
}

#[test]
fn e3_swallowed_target_rejected_load_rolls_back_earlier_store_and_traps() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        PhysicalTargetRejection, PhysicalTargetRejectionReason, ValidatedPhysicalAccess,
    };

    struct RejectAddrPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        reject_addr: u64,
        counting: Arc<std::sync::atomic::AtomicBool>,
        counted: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for RejectAddrPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            if self.counting.load(Ordering::SeqCst) {
                self.counted.fetch_add(1, Ordering::SeqCst);
            }
            let desc = request.descriptor();
            if desc.paddr == self.reject_addr {
                return Err(PhysicalAccessError::TargetRejected(
                    PhysicalTargetRejection::new(
                        desc,
                        PhysicalTargetRejectionReason::Unmapped,
                        "injected target rejection",
                    ),
                ));
            }
            self.inner.access(request)
        }
    }
    impl AtomicAccess for RejectAddrPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct SwallowTargetRejectedExt {
        desc: ExtensionDescriptor,
        counting: Arc<std::sync::atomic::AtomicBool>,
    }
    impl IsaExtension for SwallowTargetRejectedExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let store_addr = host.read_gpr(1);
            let bad_load_addr = host.read_gpr(2);
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: store_addr,
                width: PhysicalWidth::Doubleword,
                bytes: 0x1111_2222_3333_4444u64.to_le_bytes(),
            }])?;
            let _ = host.load(bad_load_addr, PhysicalWidth::Doubleword);
            self.counting.store(true, Ordering::SeqCst);
            let _ = host.load(store_addr.wrapping_add(8), PhysicalWidth::Doubleword);
            self.counting.store(false, Ordering::SeqCst);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let counting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let post_reject_requests = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(SwallowTargetRejectedExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("swallow-target-rej", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 4,
                max_data_transactions: 8,
            },
        },
        counting: counting.clone(),
    });

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, enc_custom0(0, 0, 1, 2)).unwrap();
        m.write_dword(0x1000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    }
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let port_d = Arc::new(Mutex::new(RejectAddrPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        reject_addr: 0x2000,
        counting,
        counted: post_reject_requests.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x4000);
    core.set_extensions(vec![ext], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;
    core.state_mut().regs[2] = 0x2000;

    let tr = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = tr.outcome else {
        panic!("expected LoadAccessFault trap, got {:?}", tr.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
    assert_eq!(trap.mtval, 0x2000);
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "flushed store before swallowed TargetRejected load must be rolled back"
    );
    assert_eq!(
        post_reject_requests.load(Ordering::SeqCst),
        0,
        "latched TargetRejected fault must block subsequent host accesses"
    );
    let Observation::Trap(trap_rec) = tr.observation.unwrap() else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec
            .effects
            .memory
            .iter()
            .all(|m| m.implicit || m.write.is_none()),
        "TrapRecord must not contain any explicit write effects: {:?}",
        trap_rec.effects.memory
    );
}

#[test]
fn e3_swallowed_set_next_pc_faults_block_subsequent_accesses_and_do_not_retire() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct CountingDataPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingDataPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingDataPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct SwallowedSetNextPcExt(ExtensionDescriptor);
    impl IsaExtension for SwallowedSetNextPcExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let addr = host.read_gpr(1);
            host.store(
                addr,
                PhysicalWidth::Doubleword,
                &0x1111_2222_3333_4444u64.to_le_bytes(),
            )?;
            let target = if instr.claim_index == 0 { 2 } else { 4 };
            let _ = host.set_next_pc(target);
            let _ = host.load(addr.wrapping_add(8), PhysicalWidth::Doubleword);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(SwallowedSetNextPcExt(ExtensionDescriptor {
        id: ExtensionId::new("swallowed-set-next-pc", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget {
            max_data_translations: 3,
            max_data_transactions: 4,
        },
    }));

    // 1. Misaligned target (2) on IALIGN=4 (Rv64ima): swallowed error must still trap,
    //    leave RAM untouched, and block the subsequent load from reaching the backend.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, enc_custom0(0, 0, 1, 0)).unwrap();
        m.write_dword(0x1000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    }
    let data_requests = Arc::new(AtomicUsize::new(0));
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let port_d = Arc::new(Mutex::new(CountingDataPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        requests: data_requests.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rv64ima).unwrap();
    core.set_extensions(vec![ext.clone()], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;

    let out = core.step_outcome();
    let StepOutcome::TrapEntered(trap) = out else {
        panic!("expected InstructionAddressMisaligned trap, got {out:?}");
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::InstructionAddressMisaligned)
    );
    assert_eq!(trap.mtval, 2);
    assert_eq!(
        data_requests.load(Ordering::SeqCst),
        0,
        "latched set_next_pc misalignment must block subsequent backend requests"
    );
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "deferred store before misaligned set_next_pc must not commit"
    );

    // 2. Debug Mode program buffer: swallowed set_next_pc rejection must still return
    //    DebugExecOutcome::Exception (cmderr=3), preserve guest trap CSRs, and issue zero backend requests.
    let progbuf_instr = enc_custom0(1, 0, 1, 0);
    core.reset(0, 0);
    core.state_mut().regs[1] = 0x1000;
    core.state_mut().csr.write(machine::MCAUSE, 0x77).unwrap();
    core.state_mut().csr.write(machine::MEPC, 0x88).unwrap();
    core.state_mut().csr.write(machine::MTVAL, 0x99).unwrap();
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    assert_eq!(
        core.debug_execute(progbuf_instr),
        DebugExecOutcome::Exception
    );
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x77);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x88);
    assert_eq!(core.state().csr.read(machine::MTVAL).unwrap(), 0x99);
    assert_eq!(
        data_requests.load(Ordering::SeqCst),
        0,
        "latched Debug Mode set_next_pc rejection must block subsequent backend requests"
    );
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1000).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "deferred store before Debug Mode set_next_pc rejection must not commit"
    );
}

#[test]
fn e3_short_store_payload_latches_simulator_failure_with_zero_backend_requests() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct CountingDataPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingDataPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingDataPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct ShortStorePayloadExt(ExtensionDescriptor);
    impl IsaExtension for ShortStorePayloadExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let addr = host.read_gpr(1);
            // 4 bytes for a Doubleword store: must latch SimulatorFailure without panicking,
            // and ignoring the error must still block subsequent loads and prevent retirement.
            let _ = host.store(addr, PhysicalWidth::Doubleword, &[1, 2, 3, 4]);
            let _ = host.load(addr, PhysicalWidth::Doubleword);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(ShortStorePayloadExt(ExtensionDescriptor {
        id: ExtensionId::new("short-store-payload", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 2,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, enc_custom0(0, 0, 1, 0)).unwrap();
        m.write_dword(0x1000, 0xAAAA_BBBB_CCCC_DDDD).unwrap();
    }
    let data_requests = Arc::new(AtomicUsize::new(0));
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let port_d = Arc::new(Mutex::new(CountingDataPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        requests: data_requests.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(0, 0x20000);
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    for (label, test_addr) in [("aligned", 0x1000u64), ("misaligned", 0x1001u64)] {
        core.reset(0, 0);
        core.state_mut().regs[1] = test_addr;
        data_requests.store(0, Ordering::SeqCst);

        let out = core.step_outcome();
        assert!(
            matches!(out, StepOutcome::SimulatorFailure(_)),
            "{label}: short store payload must latch SimulatorFailure even when handler returns Ok, got {out:?}"
        );
        assert_eq!(
            data_requests.load(Ordering::SeqCst),
            0,
            "{label}: malformed short store payload must fail before issuing any backend request"
        );
        assert_eq!(
            ram.lock().unwrap().read_dword(0x1000).unwrap(),
            0xAAAA_BBBB_CCCC_DDDD,
            "{label}: backing RAM must remain untouched"
        );
    }
}

#[test]
fn e3_trapping_extension_store_to_uart_transmits_zero_bytes() {
    const UART_THR: u64 = 0x1000_0000;

    #[derive(Debug)]
    struct UartStoreExt(ExtensionDescriptor);
    impl IsaExtension for UartStoreExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            match instr.claim_index {
                // 0: store to UART THR, then misaligned load (must trap LoadAddressMisaligned with 0 UART bytes)
                0 => {
                    host.store(UART_THR, PhysicalWidth::Byte, b"A")?;
                    let _ = host.load(1, PhysicalWidth::Word)?;
                    Ok(ExtensionExecOutcome::default())
                }
                // 1: store to UART THR, then valid RAM load, then handler trap (must trap IllegalInstruction with 0 UART bytes)
                1 => {
                    host.store(UART_THR, PhysicalWidth::Byte, b"B")?;
                    let _ = host.load(host.pc(), PhysicalWidth::Word)?;
                    Err(ExtensionExecError::illegal_instruction())
                }
                // 2: store_multi_chunk targeting non-reversible UART THR (must trap StoreAccessFault with 0 UART bytes)
                2 => {
                    let mut bytes = [0u8; 8];
                    bytes[0] = b'C';
                    host.store_multi_chunk(&[ExtensionStoreChunk {
                        vaddr: UART_THR,
                        width: PhysicalWidth::Byte,
                        bytes,
                    }])?;
                    Ok(ExtensionExecOutcome::default())
                }
                // 3: single retiring store to UART THR (positive control: transmits exactly b'Z')
                3 => {
                    host.store(UART_THR, PhysicalWidth::Byte, b"Z")?;
                    Ok(ExtensionExecOutcome::default())
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(UartStoreExt(ExtensionDescriptor {
        id: ExtensionId::new("uart-store-ext", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_200B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_300B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 4,
        },
    }));

    for (label, funct3, expected_cause) in [
        (
            "store UART then misaligned load",
            0u32,
            Some(ExceptionCause::LoadAddressMisaligned),
        ),
        (
            "store UART then valid load then handler trap",
            1u32,
            Some(ExceptionCause::IllegalInstruction),
        ),
        (
            "store_multi_chunk to UART",
            2u32,
            Some(ExceptionCause::StoreAccessFault),
        ),
        ("single retiring store to UART", 3u32, None),
    ] {
        let program = [enc_custom0(funct3, 0, 0, 0)];
        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let uart_bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = uart_bytes.clone();
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.extensions = vec![ext.clone()];
        cfg.allow_unbounded_native_extensions = true;
        cfg.uart_output = Some(Arc::new(move |byte| sink.lock().unwrap().push(byte)));
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();

        let turn = machine.step(true).unwrap();
        match expected_cause {
            Some(cause) => {
                assert!(
                    matches!(
                        turn.hart().outcome,
                        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(cause)
                    ),
                    "{label}: expected trap {cause:?}, got {:?}",
                    turn.hart().outcome
                );
                assert!(
                    uart_bytes.lock().unwrap().is_empty(),
                    "{label}: trapping extension must transmit zero UART bytes, got {:?}",
                    *uart_bytes.lock().unwrap()
                );
            }
            None => {
                assert!(
                    matches!(turn.hart().outcome, StepOutcome::InstructionRetired(_)),
                    "{label}: expected retirement, got {:?}",
                    turn.hart().outcome
                );
                assert_eq!(
                    *uart_bytes.lock().unwrap(),
                    vec![b'Z'],
                    "{label}: retiring single UART store must transmit exactly one byte"
                );
            }
        }
    }
}

#[test]
fn e3_ram_multi_chunk_then_uart_store_rolls_back_ram_on_trap() {
    const UART_THR: u64 = 0x1000_0000;

    #[derive(Debug)]
    struct RamChunkThenUartStoreExt(ExtensionDescriptor);
    impl IsaExtension for RamChunkThenUartStoreExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let ram_addr = host.read_gpr(1).wrapping_add(0x200);
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: ram_addr,
                width: PhysicalWidth::Doubleword,
                bytes: 0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes(),
            }])?;
            host.store(UART_THR, PhysicalWidth::Byte, b"X")?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(RamChunkThenUartStoreExt(ExtensionDescriptor {
        id: ExtensionId::new("ram-chunk-then-uart", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 6,
        },
    }));

    // Seed RAM offset 0x200 via a standard store first, then run the extension instruction.
    let program = [
        // auipc x1, 0 (PC = ram_base)
        (1u32 << 7) | 0x17,
        // addi x2, x0, 0x55
        enc_addi(2, 0, 0x55),
        // sd x2, 0x200(x1)
        ((0x200u32 >> 5) << 25) | (2u32 << 20) | (1u32 << 15) | (0b011u32 << 12) | 0x23,
        // custom0 at PC = ram_base + 0x0C -> targets ram_base + 0x20C? Use ram_base + 0x200 by
        // reading x1 in the extension! Actually let's just read offset 0x20C before & after!
        enc_custom0(0, 0, 0, 0),
    ];
    let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let uart_bytes = Arc::new(Mutex::new(Vec::new()));
    let sink = uart_bytes.clone();
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![ext];
    cfg.allow_unbounded_native_extensions = true;
    cfg.uart_output = Some(Arc::new(move |byte| sink.lock().unwrap().push(byte)));
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Advance past auipc, addi, sd
    for _ in 0..3 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    let before = u64::from_le_bytes(machine.read_mem(0x200, 8).unwrap().try_into().unwrap());
    assert_eq!(before, 0x55);

    // Step extension: RAM chunk writes 0x200, then queued UART store fails reversibility at
    // retirement -> MUST trap StoreAccessFault, restore RAM 0x200 to 0x55, and transmit 0 UART bytes!
    let turn = machine.step(true).unwrap();
    assert!(
        matches!(
            turn.hart().outcome,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::StoreAccessFault)
        ),
        "expected StoreAccessFault, got {:?}",
        turn.hart().outcome
    );
    let after = u64::from_le_bytes(machine.read_mem(0x200, 8).unwrap().try_into().unwrap());
    assert_eq!(
        after, before,
        "RAM write from store_multi_chunk must be rolled back when queued UART store traps at retirement"
    );
    assert!(
        uart_bytes.lock().unwrap().is_empty(),
        "zero UART bytes may be transmitted when retirement rejects non-reversible store"
    );
}

#[test]
fn e3_public_hart_without_ram_window_rejects_mmio_multi_chunk_with_zero_requests() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct CountingPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct MultiChunkExt(ExtensionDescriptor);
    impl IsaExtension for MultiChunkExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let mut bytes = [0u8; 8];
            bytes[0] = b'U';
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: 0x1000,
                width: PhysicalWidth::Byte,
                bytes,
            }])?;
            Err(ExtensionExecError::illegal_instruction())
        }
    }

    let ext = Arc::new(MultiChunkExt(ExtensionDescriptor {
        id: ExtensionId::new("no-ram-window-multi", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 4,
        },
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    ram.lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 0, 0))
        .unwrap();
    let data_requests = Arc::new(AtomicUsize::new(0));
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let port_d = Arc::new(Mutex::new(CountingPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        requests: data_requests.clone(),
    }));
    // Public Hart with physical access and NO configured ram_window: must NOT assume reversibility.
    let mut core = RiscvCore::new_with_physical_access(ram.clone(), ram, port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);

    let out = core.step_outcome();
    assert!(
        matches!(
            out,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::StoreAccessFault)
        ),
        "expected StoreAccessFault when ram_window is unset, got {out:?}"
    );
    assert_eq!(
        data_requests.load(Ordering::SeqCst),
        0,
        "non-reversible target must be rejected before issuing any snapshot read or write"
    );
}

#[test]
fn e3_store_then_load_at_uart_traps_without_consuming_rbr_or_transmitting() {
    const UART_BASE: u64 = 0x1000_0000;

    #[derive(Debug)]
    struct UartStoreThenLoadExt(ExtensionDescriptor);
    impl IsaExtension for UartStoreThenLoadExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            match instr.claim_index {
                0 => {
                    // Store 'T' to UART THR then load UART RBR at the same address:
                    // must trap LoadAccessFault BEFORE popping 'R' from RBR!
                    host.store(UART_BASE, PhysicalWidth::Byte, b"T")?;
                    let bytes = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    host.write_gpr(10, u64::from(bytes[0]));
                    Ok(ExtensionExecOutcome::default())
                }
                1 => {
                    // Plain load from UART RBR: must still observe the queued 'R'!
                    let bytes = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    host.write_gpr(10, u64::from(bytes[0]));
                    Ok(ExtensionExecOutcome::default())
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(UartStoreThenLoadExt(ExtensionDescriptor {
        id: ExtensionId::new("uart-store-load", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 2,
        },
    }));

    // Program:
    //   0x00: auipc x1, 0
    //   0x04: addi x1, x1, 16 (points to 0x10 = custom0(1))
    //   0x08: csrrw x0, mtvec, x1
    //   0x0C: custom0(0) -> store THR + load RBR -> traps LoadAccessFault to mtvec (0x10)
    //   0x10: custom0(1) -> plain load RBR -> x10 = 'R'
    //   0x14: auipc x11, 0; sb x10, 0x1EC(x11) -> RAM offset 0x200
    let program = [
        (1u32 << 7) | 0x17,
        enc_addi(1, 1, 16),
        enc_csr(0b001, 0, machine::MTVEC, 1),
        enc_custom0(0, 0, 0, 0),
        enc_custom0(1, 0, 0, 0),
        (11u32 << 7) | 0x17,
        ((0x1ECu32 >> 5) << 25) | (10u32 << 20) | (11u32 << 15) | ((0x1ECu32 & 0x1F) << 7) | 0x23,
    ];
    let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let uart_tx = Arc::new(Mutex::new(Vec::new()));
    let sink = uart_tx.clone();
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![ext];
    cfg.allow_unbounded_native_extensions = true;
    cfg.uart_output = Some(Arc::new(move |byte| sink.lock().unwrap().push(byte)));
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    machine.receive_uart(b'R').unwrap();

    // Advance past auipc, addi, csrw mtvec
    for _ in 0..3 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    let t0 = machine.step(true).unwrap();
    assert!(
        matches!(
            t0.hart().outcome,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::LoadAccessFault)
        ),
        "store-then-load on non-reversible UART must trap LoadAccessFault, got {:?}",
        t0.hart().outcome
    );
    assert!(
        uart_tx.lock().unwrap().is_empty(),
        "trapping UART store-then-load must transmit zero bytes"
    );
    drop(t0);

    // Next instruction reads UART RBR and stores it to RAM offset 0x200: 'R' must still be intact!
    for _ in 0..3 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(
        machine.read_mem(0x200, 1).unwrap()[0],
        b'R',
        "UART RX byte must not have been destructively consumed by the trapping store-then-load"
    );
}

#[test]
fn e3_store_forwarding_handles_u64_max_single_byte_boundary() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        PhysicalTargetRejection, PhysicalTargetRejectionReason, ValidatedPhysicalAccess,
    };

    struct MaxAddrBytePort {
        byte: u8,
    }
    impl PhysicalAccess for MaxAddrBytePort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            let desc = request.descriptor();
            if desc.paddr != u64::MAX || desc.width != PhysicalWidth::Byte {
                return Err(PhysicalAccessError::TargetRejected(
                    PhysicalTargetRejection::new(
                        desc,
                        PhysicalTargetRejectionReason::Unmapped,
                        "only u64::MAX byte is mapped",
                    ),
                ));
            }
            if let Some(payload) = request.write_payload() {
                self.byte = payload[0];
                Ok(PhysicalResponse::write_ack_for(&request))
            } else {
                Ok(PhysicalResponse::read_for(&request, &[self.byte]))
            }
        }
    }
    impl AtomicAccess for MaxAddrBytePort {
        fn access_atomic(
            &mut self,
            _request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            unreachable!("no atomic requests expected in u64::MAX byte test")
        }
    }

    #[derive(Debug)]
    struct MaxAddrForwardExt(ExtensionDescriptor);
    impl IsaExtension for MaxAddrForwardExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.store(u64::MAX, PhysicalWidth::Byte, &[0x5A])?;
            let read = host.load(u64::MAX, PhysicalWidth::Byte)?;
            host.write_gpr(10, u64::from(read[0]));
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(MaxAddrForwardExt(ExtensionDescriptor {
        id: ExtensionId::new("u64-max-fwd", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 2,
        },
    }));

    let code_ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    code_ram
        .lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 0, 0))
        .unwrap();
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(code_ram.clone(), 0, 0x1000),
    )));
    let port_d = Arc::new(Mutex::new(MaxAddrBytePort { byte: 0x11 }));
    let mut core =
        RiscvCore::new_with_physical_access(code_ram.clone(), code_ram, port_i, port_d.clone());
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(u64::MAX, 1);
    core.set_extensions(vec![ext], CompositionRoute::UnboundedNative)
        .unwrap();
    core.reset(0, 0);

    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.state().regs[10],
        0x5A,
        "load at u64::MAX must observe forwarded byte from earlier deferred store"
    );
    assert_eq!(
        port_d.lock().unwrap().byte,
        0x5A,
        "deferred store at u64::MAX must commit on retirement"
    );
}

#[test]
fn e3_public_elf_fast_vs_single_step_ab_parity_with_reference_extension() {
    use ruscv_sim::executor::load_and_run_image_with_config_and_rx;

    const UART_THR: u64 = 0x1000_0000;

    for profile in [IsaProfile::Rv64imafdc, IsaProfile::Rva23Scalar] {
        // Loop 40 times mixing standard ALU, custom MAC, RAM store/load, and custom CSR write,
        // emit the low byte of the final accumulated checksum (`x4 ^ x6 ^ x8`) to UART THR,
        // and terminate cleanly via tohost = 1.
        let mut program = vec![
            // x1 = 40 (loop counter)
            enc_addi(1, 0, 40),
            // x2 = 3, x3 = 5
            enc_addi(2, 0, 3),
            enc_addi(3, 0, 5),
            // x4 = 0 (running sum)
            enc_addi(4, 0, 0),
            // x5 = pc + 0x300 (RAM scratch target)
            (5u32 << 7) | 0x17, // auipc x5, 0 (PC = base + 0x10)
            enc_addi(5, 5, 0x300),
            // loop (index 6, offset +0x18):
            //   x4 = x4 + x1
            (1u32 << 20) | (4u32 << 15) | (4u32 << 7) | 0x33, // add x4, x4, x1
            //   custom MAC: CSR_ACC += x2 * x3, x6 = CSR_ACC
            enc_custom0(0, 6, 2, 3),
            //   sd x6, 8(x5)
            (6u32 << 20) | (5u32 << 15) | (0b011u32 << 12) | (8u32 << 7) | 0x23,
            //   ld x7, 8(x5)
            (8u32 << 20) | (5u32 << 15) | (0b011u32 << 12) | (7u32 << 7) | 0x03,
            //   add x4, x4, x7
            (7u32 << 20) | (4u32 << 15) | (4u32 << 7) | 0x33,
            //   CSRRWI x8, CSR_ACC, 9
            enc_csr(0b101, 8, CSR_ACC, 9),
            //   addi x1, x1, -1
            enc_addi(1, 1, -1),
            //   bne x1, x0, -28 (back to index 6: 7 instructions * 4 = 28 bytes)
            {
                let imm = (-28i32) as u32;
                (((imm >> 12) & 1) << 31)
                    | (((imm >> 5) & 0x3F) << 25)
                    | (1u32 << 15)
                    | (0b001u32 << 12)
                    | (((imm >> 1) & 0xF) << 8)
                    | (((imm >> 11) & 1) << 7)
                    | 0x63
            },
        ];
        // Compute checksum x11 = (x4 ^ x6) ^ x8 and transmit its low byte to UART THR (0x1000_0000).
        program.push((6u32 << 20) | (4u32 << 15) | (0b100u32 << 12) | (11u32 << 7) | 0x33); // xor x11, x4, x6
        program.push((8u32 << 20) | (11u32 << 15) | (0b100u32 << 12) | (11u32 << 7) | 0x33); // xor x11, x11, x8
        program.push((UART_THR as u32 & 0xFFFF_F000) | (12u32 << 7) | 0x37); // lui x12, 0x10000
        program.push((11u32 << 20) | (12u32 << 15) | 0x23); // sb x11, 0(x12)
                                                            // Write 1 to tohost (at RAM offset 0x400) to terminate cleanly with exit_code == 0.
        let auipc_pc_off = (program.len() as u32 + 1) * 4;
        program.push(enc_addi(9, 0, 1));
        program.push((10u32 << 7) | 0x17); // auipc x10, 0
        program.push(enc_addi(10, 10, (0x400 - auipc_pc_off) as i32));
        program.push((9u32 << 20) | (10u32 << 15) | (0b011u32 << 12) | 0x23); // sd x9, 0(x10)
        program.push(enc_addi(0, 0, 0));

        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let tohost_addr = image.base_addr() + 0x400;
        let budget = TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 1,
        };

        // Run A: native public ELF path with fast batching (`log_commits = None` -> `run_fast_batch`).
        let (ext_a, _, _) = RefExtension::new(budget);
        let uart_a = Arc::new(Mutex::new(Vec::new()));
        let sink_a = uart_a.clone();
        let mut cfg_a = MachineConfig::new(PlatformKind::Native);
        cfg_a.isa = profile;
        cfg_a.extensions = vec![ext_a];
        cfg_a.uart_output = Some(Arc::new(move |b| sink_a.lock().unwrap().push(b)));
        let res_a = load_and_run_image_with_config_and_rx(
            image.clone(),
            cfg_a,
            Some(2000),
            Some(tohost_addr),
            None,
            false,
            None,
            None,
        )
        .unwrap();

        // Run B: native public ELF path forced to pure single-step (`log_commits = Some(...)`).
        let (ext_b, _, _) = RefExtension::new(budget);
        let uart_b = Arc::new(Mutex::new(Vec::new()));
        let sink_b = uart_b.clone();
        let mut cfg_b = MachineConfig::new(PlatformKind::Native);
        cfg_b.isa = profile;
        cfg_b.extensions = vec![ext_b];
        cfg_b.uart_output = Some(Arc::new(move |b| sink_b.lock().unwrap().push(b)));
        let log_file = tempfile::NamedTempFile::new().unwrap();
        let res_b = load_and_run_image_with_config_and_rx(
            image,
            cfg_b,
            Some(2000),
            Some(tohost_addr),
            Some(log_file.path().to_path_buf()),
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            !res_a.timed_out && res_a.error.is_none(),
            "{profile:?}: fast run must finish cleanly: {res_a:?}"
        );
        assert!(
            !res_b.timed_out && res_b.error.is_none(),
            "{profile:?}: single-step run must finish cleanly: {res_b:?}"
        );
        assert_eq!(res_a.exit_code, 0, "{profile:?}: fast run exit_code");
        assert_eq!(
            res_a.exit_code, res_b.exit_code,
            "{profile:?}: exit_code must match between native fast path and single-step"
        );
        assert_eq!(
            res_a.cycles, res_b.cycles,
            "{profile:?}: cycle count must match between native fast path and single-step"
        );
        assert_eq!(
            res_a.final_pc, res_b.final_pc,
            "{profile:?}: final PC must match between native fast path and single-step"
        );
        assert_eq!(
            *uart_a.lock().unwrap(),
            *uart_b.lock().unwrap(),
            "{profile:?}: checksum byte emitted over UART must match"
        );
        assert_eq!(
            uart_a.lock().unwrap().len(),
            1,
            "{profile:?}: expected exactly one checksum byte"
        );
    }
}

#[test]
fn e3_uart_lcr_store_then_rbr_load_traps_without_consuming_rbr() {
    const UART_BASE: u64 = 0x1000_0000;
    const UART_LCR: u64 = UART_BASE + 3;

    #[derive(Debug)]
    struct UartLcrThenRbrExt(ExtensionDescriptor);
    impl IsaExtension for UartLcrThenRbrExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            match instr.claim_index {
                // Store 0x80 (DLAB=1) to UART LCR (offset +3), then load UART RBR (offset +0):
                // non-reversible store followed by non-reversible load at a different register
                // must trap LoadAccessFault BEFORE consuming the queued RX byte!
                0 => {
                    host.store(UART_LCR, PhysicalWidth::Byte, &[0x80])?;
                    let bytes = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    host.write_gpr(10, u64::from(bytes[0]));
                    Ok(ExtensionExecOutcome::default())
                }
                // Plain load of UART RBR (with DLAB still 0): must read intact 'R'.
                1 => {
                    let bytes = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    host.write_gpr(10, u64::from(bytes[0]));
                    Ok(ExtensionExecOutcome::default())
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(UartLcrThenRbrExt(ExtensionDescriptor {
        id: ExtensionId::new("uart-lcr-rbr", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 2,
        },
    }));

    let program = [
        (1u32 << 7) | 0x17,
        enc_addi(1, 1, 16),
        enc_csr(0b001, 0, machine::MTVEC, 1),
        enc_custom0(0, 0, 0, 0),
        enc_custom0(1, 0, 0, 0),
        (11u32 << 7) | 0x17,
        ((0x1ECu32 >> 5) << 25) | (10u32 << 20) | (11u32 << 15) | ((0x1ECu32 & 0x1F) << 7) | 0x23,
    ];
    let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.extensions = vec![ext];
    cfg.allow_unbounded_native_extensions = true;
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    machine.receive_uart(b'R').unwrap();

    for _ in 0..3 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    let t0 = machine.step(true).unwrap();
    assert!(
        matches!(
            t0.hart().outcome,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::LoadAccessFault)
        ),
        "LCR store followed by RBR load must trap LoadAccessFault, got {:?}",
        t0.hart().outcome
    );
    drop(t0);

    for _ in 0..3 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    assert_eq!(
        machine.read_mem(0x200, 1).unwrap()[0],
        b'R',
        "UART RX byte must remain intact and DLAB must remain clear after trapped LCR->RBR sequence"
    );
}

#[test]
fn e3_legacy_core_without_ram_window_rejects_multi_chunk_with_zero_requests() {
    struct CountingMem {
        inner: SimpleMemory,
        reads: Arc<AtomicUsize>,
        writes: Arc<AtomicUsize>,
    }
    impl MemoryInterface for CountingMem {
        fn read_byte(&self, addr: u64) -> Result<u8, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_byte(addr)
        }
        fn read_half(&self, addr: u64) -> Result<u16, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_half(addr)
        }
        fn read_word(&self, addr: u64) -> Result<u32, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_word(addr)
        }
        fn read_dword(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_dword(addr)
        }
        fn read_word_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_word_zext(addr)
        }
        fn read_half_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_half_zext(addr)
        }
        fn read_byte_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_byte_zext(addr)
        }
        fn read_word_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_word_sext(addr)
        }
        fn read_half_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_half_sext(addr)
        }
        fn read_byte_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_byte_sext(addr)
        }
        fn write_byte(
            &mut self,
            addr: u64,
            value: u8,
        ) -> Result<(), ruscv_sim::memory::MemoryError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_byte(addr, value)
        }
        fn write_half(
            &mut self,
            addr: u64,
            value: u16,
        ) -> Result<(), ruscv_sim::memory::MemoryError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_half(addr, value)
        }
        fn write_word(
            &mut self,
            addr: u64,
            value: u32,
        ) -> Result<(), ruscv_sim::memory::MemoryError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_word(addr, value)
        }
        fn write_dword(
            &mut self,
            addr: u64,
            value: u64,
        ) -> Result<(), ruscv_sim::memory::MemoryError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_dword(addr, value)
        }
        fn size(&self) -> usize {
            self.inner.size()
        }
    }

    #[derive(Debug)]
    struct MultiChunkExt(ExtensionDescriptor);
    impl IsaExtension for MultiChunkExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let mut bytes = [0u8; 8];
            bytes[0] = b'X';
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: 0x1000,
                width: PhysicalWidth::Byte,
                bytes,
            }])?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(MultiChunkExt(ExtensionDescriptor {
        id: ExtensionId::new("legacy-no-ram-win", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 4,
        },
    }));

    let code_mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    code_mem
        .lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 0, 0))
        .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let data_mem = Arc::new(Mutex::new(CountingMem {
        inner: SimpleMemory::new(0x4000),
        reads: reads.clone(),
        writes: writes.clone(),
    }));
    // Legacy `RiscvCore::new` with NO `set_ram_window`: must NOT treat arbitrary backend as RAM.
    let mut core = RiscvCore::new(code_mem, data_mem);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.reset(0, 0);

    let out = core.step_outcome();
    assert!(
        matches!(
            out,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::StoreAccessFault)
        ),
        "legacy core without ram_window must reject store_multi_chunk with StoreAccessFault, got {out:?}"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[test]
fn e3_storage_alignment_fallback_uses_issued_address_with_nonzero_base() {
    use ruscv_sim::physical::{
        AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
        PhysicalAccess, PhysicalAccessError, PhysicalRequest, PhysicalResponse,
        ValidatedPhysicalAccess,
    };

    struct CountingDataPort {
        inner: ValidatedPhysicalAccess<NativeRamBackend>,
        requests: Arc<AtomicUsize>,
    }
    impl PhysicalAccess for CountingDataPort {
        fn access(
            &mut self,
            request: PhysicalRequest,
        ) -> Result<PhysicalResponse, PhysicalAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access(request)
        }
    }
    impl AtomicAccess for CountingDataPort {
        fn access_atomic(
            &mut self,
            request: AtomicRequest<'_>,
        ) -> Result<AtomicResponse, AtomicAccessError> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.inner.access_atomic(request)
        }
    }

    #[derive(Debug)]
    struct ChunkAtGpr1Ext(ExtensionDescriptor);
    impl IsaExtension for ChunkAtGpr1Ext {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let addr = host.read_gpr(1);
            host.store_multi_chunk(&[ExtensionStoreChunk {
                vaddr: addr,
                width: PhysicalWidth::Doubleword,
                bytes: 0xCAFE_BABE_1234_5678u64.to_le_bytes(),
            }])?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext = Arc::new(ChunkAtGpr1Ext(ExtensionDescriptor {
        id: ExtensionId::new("nonzero-base-storage", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 4,
        },
    }));

    // Code RAM at issued [0, 0x1000), Data storage RAM at issued [0x1000, 0x2000),
    // with base_addr = 0x1000 and ram_window unset:
    //   - Guest 0x1000 -> issued 0x0000 (OUTSIDE storage [0x1000, 0x2000)) -> MUST trap with 0 requests!
    //   - Guest 0x2000 -> issued 0x1000 (INSIDE  storage [0x1000, 0x2000)) -> MUST retire and write RAM!
    let code_ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    code_ram
        .lock()
        .unwrap()
        .write_word(0, enc_custom0(0, 0, 1, 0))
        .unwrap();
    let data_ram = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let data_requests = Arc::new(AtomicUsize::new(0));
    let port_i = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(code_ram.clone(), 0, 0x1000),
    )));
    let port_d = Arc::new(Mutex::new(CountingDataPort {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(
            data_ram.clone(),
            0x1000,
            0x1000,
        )),
        requests: data_requests.clone(),
    }));

    let mut core = RiscvCore::new_with_physical_access(code_ram, data_ram.clone(), port_i, port_d);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_physical_storage_alignment(0x1000, 0x1000);
    core.set_extensions(vec![ext], CompositionRoute::Bounded)
        .unwrap();

    // 1. Guest 0x1000 maps to issued 0 (outside storage [0x1000, 0x2000)): rejected with 0 requests.
    core.reset(0x1000, 0x1000);
    core.state_mut().regs[1] = 0x1000;
    let out1 = core.step_outcome();
    assert!(
        matches!(
            out1,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::StoreAccessFault)
        ),
        "guest 0x1000 (issued 0) outside storage [0x1000, 0x2000) must trap StoreAccessFault, got {out1:?}"
    );
    assert_eq!(data_requests.load(Ordering::SeqCst), 0);

    // 2. Guest 0x2000 maps to issued 0x1000 (inside storage [0x1000, 0x2000)): succeeds!
    core.reset(0x1000, 0x1000);
    core.state_mut().regs[1] = 0x2000;
    let out2 = core.step_outcome();
    assert!(
        matches!(out2, StepOutcome::InstructionRetired(_)),
        "guest 0x2000 (issued 0x1000) inside storage [0x1000, 0x2000) must retire, got {out2:?}"
    );
    assert_eq!(
        data_ram.lock().unwrap().read_dword(0).unwrap(),
        0xCAFE_BABE_1234_5678
    );
}

#[test]
fn e1_authoritative_misa_ownership_and_phase1_resumable_atomicity_rejection() {
    #[derive(Debug)]
    struct DummyExt(ExtensionDescriptor);
    impl IsaExtension for DummyExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            Ok(ExtensionExecOutcome::default())
        }
    }

    // 1. Inactive nucleus letter `F` on `rv64ima` is rejected even with `ratified: true`.
    let claim_f = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("fake-f", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "F".into(),
            spec_version: "2.2".into(),
            ratified: true,
            misa_bit: Some(b'F' - b'A'),
        },
        encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_0057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64ima,
            CompositionRoute::Bounded,
            vec![claim_f]
        ),
        Err(ExtensionConfigError::UnauthorizedMisaBit { .. })
    ));

    // 2. `misa.V` without `ContextStatusClass::VectorVs` is rejected.
    let v_without_vs = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("v-no-vs", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "RVV".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: Some(b'V' - b'A'),
        },
        encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_0057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![v_without_vs]
        ),
        Err(ExtensionConfigError::UnauthorizedMisaBit { .. })
    ));

    // 3. `ContextStatusClass::VectorVs` on a draft (`ratified: false`) is rejected.
    let draft_vs = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("draft-vs", "0.9"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "RVV".into(),
            spec_version: "0.9".into(),
            ratified: false,
            misa_bit: None,
        },
        encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_0057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::VectorVs,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![draft_vs]
        ),
        Err(ExtensionConfigError::VectorVsRequiresRatifiedStandard { .. })
    ));

    // 3b. Unrelated ratified module attempting to self-authorize `misa.V` + `VectorVs` is rejected.
    let fake_rvv = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("fake-rvv", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "CustomVec".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: Some(b'V' - b'A'),
        },
        encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_0057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::VectorVs,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![fake_rvv]
        ),
        Err(ExtensionConfigError::VectorVsRequiresRatifiedStandard { .. })
    ));

    // 4. Duplicate `VectorVs` extensions are rejected.
    let vs1 = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("vs-a", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "RVV".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: Some(b'V' - b'A'),
        },
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_0057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::VectorVs,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    let vs2 = Arc::new(DummyExt(ExtensionDescriptor {
        id: ExtensionId::new("vs-b", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "RVV".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: None,
        },
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_1057)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::VectorVs,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![vs1, vs2]
        ),
        Err(ExtensionConfigError::DuplicateVectorVsExtension { .. })
    ));

    // 5. Phase 3 admits `ElementResumable` and `FaultOnlyFirst` on both `UnboundedNative`
    //    and `Bounded` when per-element `worst_case_fetch + data_side <= 54`, and rejects
    //    over-budget `> 54` on `Bounded` with `TransactionBudgetExceeded`.
    for atomicity in [
        ExecutionAtomicity::ElementResumable,
        ExecutionAtomicity::FaultOnlyFirst,
    ] {
        // Within 54-transaction bounded budget (fetch 12 + data 42 = 54 <= 54).
        let fit_ext = Arc::new(DummyExt(ExtensionDescriptor {
            id: ExtensionId::new("resumable-fit", "1.0"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "RVV".into(),
                spec_version: "1.0".into(),
                ratified: true,
                misa_bit: Some(b'V' - b'A'),
            },
            encodings: vec![
                EncodingClaim::new_32(0x0000_707F, 0x0000_0057).with_atomicity(atomicity)
            ],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::VectorVs,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 2,
                max_data_transactions: 32,
            },
        }));
        for route in [CompositionRoute::Bounded, CompositionRoute::UnboundedNative] {
            assert!(
                ExtensionRegistry::build(IsaProfile::Rv64imafdc, route, vec![fit_ext.clone()])
                    .is_ok(),
                "54-tx resumable extension should be admitted on {route:?}"
            );
        }

        // Over 54-transaction bounded budget (fetch 12 + data 43 = 55 > 54).
        let over_ext = Arc::new(DummyExt(ExtensionDescriptor {
            id: ExtensionId::new("resumable-over", "1.0"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "RVV".into(),
                spec_version: "1.0".into(),
                ratified: true,
                misa_bit: Some(b'V' - b'A'),
            },
            encodings: vec![
                EncodingClaim::new_32(0x0000_707F, 0x0000_0057).with_atomicity(atomicity)
            ],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::VectorVs,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 2,
                max_data_transactions: 33,
            },
        }));
        assert!(matches!(
            ExtensionRegistry::build(
                IsaProfile::Rv64imafdc,
                CompositionRoute::Bounded,
                vec![over_ext.clone()],
            ),
            Err(ExtensionConfigError::TransactionBudgetExceeded {
                total: Some(55),
                limit: 54,
                ..
            })
        ));
        assert!(ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::UnboundedNative,
            vec![over_ext],
        )
        .is_ok());
    }
}

#[test]
fn e1_transactional_composition_preserves_prior_state_on_failure_and_empty_caller_list() {
    #[derive(Debug)]
    struct Compressed16Ext(ExtensionDescriptor);
    impl IsaExtension for Compressed16Ext {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            Ok(ExtensionExecOutcome::default())
        }
    }

    // Valid 16-bit standard/draft claim in reserved compressed slot (0x0000? use 0x0001? no,
    // use quadrant 00 with funct3=0b100 which is reserved on RV64C: bits[15:13]=100, bits[1:0]=00 -> 0x8000).
    let ext16 = Arc::new(Compressed16Ext(ExtensionDescriptor {
        id: ExtensionId::new("c16-draft", "0.1"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "ZcDraft".into(),
            spec_version: "0.1".into(),
            ratified: false,
            misa_bit: None,
        },
        encodings: vec![EncodingClaim::new_16(0xE003, 0x8000)],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget::ZERO,
    }));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core = RiscvCore::new(ram.clone(), ram);
    core.compose_isa(
        IsaProfile::Rv64imac,
        vec![ext16.clone()],
        CompositionRoute::Bounded,
    )
    .unwrap();
    let misa_before = core.state().csr.read_as_machine(machine::MISA).unwrap();
    assert_eq!(core.isa_profile(), IsaProfile::Rv64imac);

    // Switching to IALIGN=32 (`Rv64ima`) via `set_isa_profile` returns Err and leaves
    // the previous profile (`Rv64imac`), registry, and `misa` completely intact!
    assert!(matches!(
        core.set_isa_profile(IsaProfile::Rv64ima),
        Err(ExtensionConfigError::CompressedOnIalign32 { .. })
    ));
    assert_eq!(core.isa_profile(), IsaProfile::Rv64imac);
    assert_eq!(
        core.state().csr.read_as_machine(machine::MISA).unwrap(),
        misa_before
    );
    assert!(core.extensions().is_some());

    // Passing an empty caller list composes cleanly against the profile recipe.
    core.compose_isa(IsaProfile::Rv64imafdc, vec![], CompositionRoute::Bounded)
        .unwrap();
    assert_eq!(core.isa_profile(), IsaProfile::Rv64imafdc);
}

#[test]
fn e2_hart_owned_writable_mstatus_vs_sstatus_vs_and_centralized_off_gate() {
    const VCSR_TEST: u16 = 0x008; // U-mode R/W standard vector CSR slot (vstart)
    const OP_V_TEST: u32 = 0x0000_0057; // OP-V major opcode

    #[derive(Debug, Default, Clone)]
    struct VecTestState {
        vreg: u64,
    }
    impl ExtensionState for VecTestState {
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
    struct VectorVsTestExt {
        desc: ExtensionDescriptor,
        exec_calls: Arc<AtomicUsize>,
        csr_calls: Arc<AtomicUsize>,
    }
    impl IsaExtension for VectorVsTestExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(VecTestState::default())
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.exec_calls.fetch_add(1, Ordering::SeqCst);
            let v = {
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<VecTestState>()
                    .unwrap();
                st.vreg = st.vreg.wrapping_add(1);
                st.vreg
            };
            host.write_gpr(10, v);
            Ok(ExtensionExecOutcome {
                side_effects: CsrSideEffects {
                    vs_status_changed: true,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
        fn read_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            if addr != VCSR_TEST {
                return Err(CsrError::InvalidAddress(addr));
            }
            self.csr_calls.fetch_add(1, Ordering::SeqCst);
            Ok(state.as_any().downcast_ref::<VecTestState>().unwrap().vreg)
        }
        fn write_csr(
            &self,
            state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, CsrError> {
            if addr != VCSR_TEST {
                return Err(CsrError::InvalidAddress(addr));
            }
            self.csr_calls.fetch_add(1, Ordering::SeqCst);
            let st = state.as_any_mut().downcast_mut::<VecTestState>().unwrap();
            st.vreg = value & 0xFFFF;
            Ok(CsrWriteOutcome {
                new_value: st.vreg,
                side_effects: CsrSideEffects::default(),
            })
        }
    }

    // 1. Without a VectorVs module, mstatus.VS / sstatus.VS are read-zero and ignore writes.
    {
        let mut core = core_with_code(&[enc_addi(0, 0, 0)], IsaProfile::Rv64imafdc, vec![]);
        core.state_mut()
            .csr
            .write(machine::MSTATUS, mstatus::VS_INITIAL)
            .unwrap();
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            0
        );
        assert_eq!(
            core.state().csr.read(supervisor::SSTATUS).unwrap() & mstatus::VS,
            0
        );
    }

    // 2. With an authorized ratified VectorVs module:
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let csr_calls = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(VectorVsTestExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("rvv-test", "1.0"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "RVV".into(),
                spec_version: "1.0".into(),
                ratified: true,
                misa_bit: Some(b'V' - b'A'),
            },
            encodings: vec![EncodingClaim::new_32(0x0000_707F, OP_V_TEST)],
            csrs: vec![CsrRange::single(VCSR_TEST)],
            has_state: true,
            context_status: ContextStatusClass::VectorVs,
            program_buffer_eligible: true,
            budget: TransactionBudget::ZERO,
        },
        exec_calls: exec_calls.clone(),
        csr_calls: csr_calls.clone(),
    });

    // Companion unrelated custom extension that attempts to return `vs_status_changed: true`
    // from both an instruction and a routed CSR write while `VS == Off`: Hart MUST ignore
    // foreign `vs_status_changed` and keep `VS == Off`!
    const SPOOF_CSR: u16 = 0x825;
    #[derive(Debug)]
    struct SpoofVsDirtyExt(ExtensionDescriptor);
    impl IsaExtension for SpoofVsDirtyExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            Ok(ExtensionExecOutcome {
                side_effects: CsrSideEffects {
                    vs_status_changed: true,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
        fn read_csr(
            &self,
            _state: &mut dyn ExtensionState,
            addr: u16,
            _ctx: CsrAccessContext,
        ) -> Result<u64, CsrError> {
            if addr == SPOOF_CSR {
                Ok(0)
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
        fn write_csr(
            &self,
            _state: &mut dyn ExtensionState,
            addr: u16,
            value: u64,
            _ctx: CsrAccessContext,
        ) -> Result<CsrWriteOutcome, CsrError> {
            if addr == SPOOF_CSR {
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                })
            } else {
                Err(CsrError::InvalidAddress(addr))
            }
        }
    }
    let spoof_ext = Arc::new(SpoofVsDirtyExt(ExtensionDescriptor {
        id: ExtensionId::new("spoof-vs", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        csrs: vec![CsrRange::single(SPOOF_CSR)],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget::ZERO,
    }));

    let program = [
        OP_V_TEST,                        // 0x00: vector op
        enc_csr(0b010, 11, VCSR_TEST, 0), // 0x04: CSRRS x11, vstart, x0
        enc_csr(0b101, 0, VCSR_TEST, 7),  // 0x08: CSRRWI x0, vstart, 7
        enc_custom0(0, 0, 0, 0),          // 0x0C: unrelated custom op returning vs_status_changed
        enc_csr(0b101, 0, SPOOF_CSR, 1),  // 0x10: CSRRWI x0, SPOOF_CSR, 1 (write_inner path)
        enc_csr(0b001, 11, SPOOF_CSR, 0), // 0x14: CSRRW x11, SPOOF_CSR, x0 (write_after_read path)
    ];
    let mut core = core_with_code(&program, IsaProfile::Rv64imafdc, vec![ext, spoof_ext]);

    // misa.V == 1 (and misa.X == 1 because companion custom spoof_ext is also registered)
    let misa = core.state().csr.read(machine::MISA).unwrap();
    assert_ne!(misa & (1u64 << (b'V' - b'A')), 0);
    assert_ne!(misa & ruscv_sim::csr::MISA_X_BIT, 0);

    // Unrelated custom op AND routed CSR writes returning `vs_status_changed: true` while
    // `VS == Off` MUST keep `mstatus.VS == VS_OFF`!
    for pc in [0x0Cu64, 0x10, 0x14] {
        core.state_mut().pc = pc;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_OFF,
            "unrelated module at pc={pc:#x} must never flip mstatus.VS from Off to Dirty"
        );
    }
    core.state_mut().pc = 0x00;

    // On reset, VS == Off -> both vector op and vector CSR trap IllegalInstruction with 0 callbacks!
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_OFF
    );
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    core.state_mut().pc = 0x04;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);
    assert_eq!(csr_calls.load(Ordering::SeqCst), 0);

    // OS enables VS via sstatus.VS = Initial -> both mstatus.VS & sstatus.VS read Initial, SD == 0.
    core.state_mut()
        .csr
        .write(supervisor::SSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_INITIAL
    );
    assert_eq!(
        core.state().csr.read(supervisor::SSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_INITIAL
    );
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::SD,
        0
    );

    // Execute vector op -> succeeds and marks VS = Dirty & SD = 1 in both mstatus and sstatus!
    core.state_mut().pc = 0x00;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[10], 1);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
    assert_eq!(
        core.state().csr.read(supervisor::SSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
    assert_ne!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::SD,
        0
    );
    assert_ne!(
        core.state().csr.read(supervisor::SSTATUS).unwrap() & mstatus::SD,
        0
    );

    // OS marks VS = Clean while FS = Dirty -> VS is Clean, SD stays 1!
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_CLEAN | mstatus::FS_DIRTY)
        .unwrap();
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_CLEAN
    );
    assert_ne!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::SD,
        0
    );

    // While VS == Clean (vector_state_enabled() == true), unrelated custom op AND routed CSR
    // writes returning `vs_status_changed: true` MUST leave VS == Clean! This independently
    // exercises `owner_tracks_vs` when `vector_state_enabled()` is true.
    for pc in [0x0Cu64, 0x10, 0x14] {
        core.state_mut().pc = pc;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_CLEAN,
            "unrelated module at pc={pc:#x} must never flip mstatus.VS from Clean to Dirty"
        );
    }

    // Writing vector CSR at 0x08 transitions VS back to Dirty!
    core.state_mut().pc = 0x08;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );

    // OS disables VS via sstatus.VS = Off -> vector op traps again with zero new callbacks.
    let calls_before = exec_calls.load(Ordering::SeqCst);
    let csr_calls_before = csr_calls.load(Ordering::SeqCst);
    core.state_mut()
        .csr
        .write(supervisor::SSTATUS, mstatus::VS_OFF)
        .unwrap();
    core.state_mut().pc = 0x00;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::IllegalInstruction)
    ));
    assert_eq!(exec_calls.load(Ordering::SeqCst), calls_before);

    // Debug Mode program-buffer execution MUST also enforce VS == Off (cmderr == 3,
    // zero new extension callbacks, guest trap CSRs preserved)!
    const DMCONTROL: u8 = 0x10;
    const ABSTRACTCS: u8 = 0x16;
    const COMMAND: u8 = 0x17;
    const PROGBUF0: u8 = 0x20;
    const PROGBUF1: u8 = 0x21;
    const EBREAK: u32 = 0x0010_0073;
    const POSTEXEC_CMD: u32 = (3 << 20) | (1 << 18);

    core.state_mut().csr.write(machine::MCAUSE, 0x55).unwrap();
    core.state_mut().csr.write(machine::MEPC, 0x66).unwrap();
    core.state_mut().csr.write(machine::MTVAL, 0x77).unwrap();
    let mut dm = ruscv_sim::DebugModule::new();
    dm.dmi_write(&mut core, DMCONTROL, 1 | (1 << 31));
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    dm.dmi_write(&mut core, PROGBUF0, OP_V_TEST);
    dm.dmi_write(&mut core, PROGBUF1, EBREAK);
    dm.dmi_write(&mut core, COMMAND, POSTEXEC_CMD);
    while dm.busy() {
        let _ = dm.advance(&mut core);
    }
    let cmderr = (dm.dmi_read(&mut core, ABSTRACTCS) >> 8) & 0b111;
    assert_eq!(
        cmderr, 3,
        "program-buffer VectorVs op with VS == Off must set cmderr=3"
    );
    assert_eq!(exec_calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x55);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x66);
    assert_eq!(core.state().csr.read(machine::MTVAL).unwrap(), 0x77);
    // Clear cmderr and also verify program-buffer vector CSR access sets cmderr == 3 with 0 callbacks.
    dm.dmi_write(&mut core, ABSTRACTCS, 0b111 << 8);
    dm.dmi_write(&mut core, PROGBUF0, enc_csr(0b010, 11, VCSR_TEST, 0));
    dm.dmi_write(&mut core, PROGBUF1, EBREAK);
    dm.dmi_write(&mut core, COMMAND, POSTEXEC_CMD);
    while dm.busy() {
        let _ = dm.advance(&mut core);
    }
    let cmderr_csr = (dm.dmi_read(&mut core, ABSTRACTCS) >> 8) & 0b111;
    assert_eq!(
        cmderr_csr, 3,
        "program-buffer VectorVs CSR with VS == Off must set cmderr=3"
    );
    assert_eq!(csr_calls.load(Ordering::SeqCst), csr_calls_before);
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0x55);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0x66);
    assert_eq!(core.state().csr.read(machine::MTVAL).unwrap(), 0x77);
}

#[test]
fn e3_queued_ram_store_then_uart_rbr_load_and_post_rbr_trap_guard() {
    const UART_BASE: u64 = 0x1000_0000;

    #[derive(Debug)]
    struct DestructiveReadGuardExt(ExtensionDescriptor);
    impl IsaExtension for DestructiveReadGuardExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            match instr.claim_index {
                // 0: queue a reversible RAM store, then try to load UART RBR -> must trap
                //    LoadAccessFault BEFORE reading RBR so 'R' remains available!
                0 => {
                    let ram_addr = host.pc().wrapping_add(0x200) & !7;
                    host.store(
                        ram_addr,
                        PhysicalWidth::Doubleword,
                        &0x1234u64.to_le_bytes(),
                    )?;
                    let _ = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    Ok(ExtensionExecOutcome::default())
                }
                // 1: plain load UART RBR -> x10
                1 => {
                    let bytes = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    host.write_gpr(10, u64::from(bytes[0]));
                    Ok(ExtensionExecOutcome::default())
                }
                // 2: load UART RBR (consumes byte), then handler raises IllegalInstruction ->
                //    must latch SimulatorFailure (cannot undo consumed device byte)!
                2 => {
                    let _ = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    Err(ExtensionExecError::illegal_instruction())
                }
                // 3: load UART RBR, then handler returns explicit UnknownCompletion ->
                //    must preserve sticky UnknownCompletion quarantine (not downgrade to Invariant)!
                3 => {
                    let _ = host.load(UART_BASE, PhysicalWidth::Byte)?;
                    Err(ExtensionExecError::UnknownCompletion(
                        "post-rbr unknown completion".into(),
                    ))
                }
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = Arc::new(DestructiveReadGuardExt(ExtensionDescriptor {
        id: ExtensionId::new("rbr-guard-ext", "1.0"),
        class: ExtensionClass::Custom,
        encodings: vec![
            EncodingClaim::new_32(0x0000_707F, 0x0000_000B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_100B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_200B),
            EncodingClaim::new_32(0x0000_707F, 0x0000_300B),
        ],
        csrs: vec![],
        has_state: false,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: false,
        budget: TransactionBudget {
            max_data_translations: 2,
            max_data_transactions: 2,
        },
    }));

    // Case A: queued RAM store followed by UART RBR load -> LoadAccessFault, RBR 'R' intact!
    {
        let program = [
            (1u32 << 7) | 0x17,
            enc_addi(1, 1, 16),
            enc_csr(0b001, 0, machine::MTVEC, 1),
            enc_custom0(0, 0, 0, 0),
            enc_custom0(1, 0, 0, 0),
            (11u32 << 7) | 0x17,
            ((0x1ECu32 >> 5) << 25)
                | (10u32 << 20)
                | (11u32 << 15)
                | ((0x1ECu32 & 0x1F) << 7)
                | 0x23,
        ];
        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.extensions = vec![ext.clone()];
        cfg.allow_unbounded_native_extensions = true;
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();
        machine.receive_uart(b'R').unwrap();

        for _ in 0..3 {
            assert!(matches!(
                machine.step(false).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        let t0 = machine.step(true).unwrap();
        assert!(matches!(
            t0.hart().outcome,
            StepOutcome::TrapEntered(t) if t.cause == Trap::Exception(ExceptionCause::LoadAccessFault)
        ));
        drop(t0);
        for _ in 0..3 {
            assert!(matches!(
                machine.step(false).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        assert_eq!(
            machine.read_mem(0x200, 1).unwrap()[0],
            b'R',
            "UART RBR byte must remain intact when a deferred RAM store blocks the destructive read"
        );
    }

    // Case B: UART RBR load followed by handler IllegalInstruction -> SimulatorFailure!
    {
        let program = [enc_custom0(2, 0, 0, 0)];
        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.extensions = vec![ext.clone()];
        cfg.allow_unbounded_native_extensions = true;
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();
        machine.receive_uart(b'Q').unwrap();

        let turn = machine.step(true).unwrap();
        assert!(
            matches!(turn.hart().outcome, StepOutcome::SimulatorFailure(_)),
            "trapping after issuing a non-reversible UART RBR read must latch SimulatorFailure, got {:?}",
            turn.hart().outcome
        );
    }

    // Case C: UART RBR load followed by handler UnknownCompletion -> preserves sticky quarantine!
    {
        let program = [enc_custom0(3, 0, 0, 0), enc_addi(0, 0, 0)];
        let elf_bytes = common::public_elf::elf_with_code(&program, 0, false, false, 0x4000);
        let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.extensions = vec![ext];
        cfg.allow_unbounded_native_extensions = true;
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();
        machine.receive_uart(b'K').unwrap();

        let turn1 = machine.step(true).unwrap();
        assert!(matches!(
            turn1.hart().outcome,
            StepOutcome::SimulatorFailure(ref f)
                if f.kind == ruscv_sim::core::SimulatorFailureKind::HostBackend
        ));
        drop(turn1);
        // Sticky quarantine MUST reject the next grant specifically with
        // MachineError::UnknownCompletion (not ordinary NeedsFreshReset)!
        let next = machine.step(true);
        assert!(
            matches!(next, Err(ruscv_sim::machine::MachineError::UnknownCompletion)),
            "post-RBR UnknownCompletion must preserve sticky quarantine (MachineError::UnknownCompletion), got {:?}",
            next.err()
        );
    }
}

#[test]
fn e1_oracle_agrees_with_primary_decoder_across_all_profiles() {
    use ruscv_sim::ext::oracle::find_base_encoding_collision;

    #[derive(Debug)]
    struct ProbeExt {
        desc: ExtensionDescriptor,
        hits: Arc<AtomicUsize>,
    }
    impl IsaExtension for ProbeExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            self.hits.fetch_add(1, Ordering::SeqCst);
            Ok(ExtensionExecOutcome::default())
        }
    }

    // Independently known (word, expected_occupied_fn) pairs covering always-occupied
    // (`ADDI x0, x0, 0`), always-free, and FP-profile-dependent (`FADD.D`) encodings
    // across all five profiles. (All RVA23 scalar encodings are owned by built-in plugins.)
    type OracleCase = (u32, fn(IsaProfile) -> bool, &'static str);
    let cases: &[OracleCase] = &[
        (
            0x0000_0013,
            |_| true,
            "ADDI x0, x0, 0 (always occupied on all profiles)",
        ),
        (
            0x0000_0057,
            |_| false,
            "OP-V (always free on scalar profiles)",
        ),
        (0x0400_0033, |_| false, "OP funct7=0x02 (always free)"),
        (0x0200_2053, IsaProfile::has_fp, "FADD.D (occupied iff FP)"),
    ];

    for profile in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
    ] {
        for &(word, expected_occupied_fn, label) in cases {
            let expected_occupied = expected_occupied_fn(profile);
            let claim = EncodingClaim::new_32(0xFFFF_FFFF, word);
            let oracle_occupied = find_base_encoding_collision(profile, claim).is_some();
            assert_eq!(
                oracle_occupied, expected_occupied,
                "profile {profile:?} ({label}): oracle occupancy mismatch for {word:#010x}"
            );

            let hits = Arc::new(AtomicUsize::new(0));
            let ext = Arc::new(ProbeExt {
                desc: ExtensionDescriptor {
                    id: ExtensionId::new("oracle-probe", "1.0"),
                    class: ExtensionClass::StandardOrDraft {
                        spec_name: "Probe".into(),
                        spec_version: "1.0".into(),
                        ratified: false,
                        misa_bit: None,
                    },
                    encodings: vec![claim],
                    csrs: vec![],
                    has_state: false,
                    context_status: ContextStatusClass::None,
                    program_buffer_eligible: false,
                    budget: TransactionBudget::ZERO,
                },
                hits: hits.clone(),
            });

            if expected_occupied {
                // Occupied by base profile: composition MUST reject with BaseEncodingCollision,
                // AND primary decoder (without overlay) MUST retire the instruction!
                assert!(
                    matches!(
                        ExtensionRegistry::build(profile, CompositionRoute::Bounded, vec![ext]),
                        Err(ExtensionConfigError::BaseEncodingCollision { .. })
                    ),
                    "profile {profile:?} ({label}): occupied word must be rejected by composition"
                );
                let mut core = core_with_code(&[word], profile, vec![]);
                if profile.has_fp() {
                    core.state_mut()
                        .csr
                        .write(machine::MSTATUS, mstatus::FS_DIRTY)
                        .unwrap();
                }
                assert!(
                    matches!(core.step_outcome(), StepOutcome::InstructionRetired(_)),
                    "profile {profile:?} ({label}): primary decoder must retire occupied word"
                );
            } else {
                // Free in base profile: overlay MUST compose and retire the word exactly once!
                let mut core = core_with_code(&[word], profile, vec![ext]);
                if profile.has_fp() {
                    core.state_mut()
                        .csr
                        .write(machine::MSTATUS, mstatus::FS_DIRTY)
                        .unwrap();
                }
                assert!(
                    matches!(core.step_outcome(), StepOutcome::InstructionRetired(_)),
                    "profile {profile:?} ({label}): overlay must retire free word"
                );
                assert_eq!(
                    hits.load(Ordering::SeqCst),
                    1,
                    "profile {profile:?} ({label}): free word must reach overlay exactly once"
                );
            }
        }
    }
}

#[test]
fn extension_parity_helper_works_from_integration_tests() {
    use ruscv_sim::ext::testing::{
        assert_extension_fast_vs_single_step_parity, ExtensionParityCase, DEFAULT_PARITY_RAM_BASE,
    };

    #[derive(Debug, Clone, Default)]
    struct CounterState {
        acc: u64,
    }

    impl ExtensionState for CounterState {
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
    struct RatifiedAccExt(ExtensionDescriptor);

    impl IsaExtension for RatifiedAccExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.0
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CounterState::default())
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            let rd = ((instr.raw >> 7) & 0x1F) as u8;
            let rs1 = ((instr.raw >> 15) & 0x1F) as u8;
            let val = host.read_gpr(rs1);
            let st = host
                .state_mut()
                .as_any_mut()
                .downcast_mut::<CounterState>()
                .unwrap();
            st.acc = st.acc.wrapping_add(val);
            let out = st.acc;
            host.write_gpr(rd, out);
            Ok(ExtensionExecOutcome::default())
        }
    }

    // Use an unclaimed OP-V encoding on Rv64imafdc as a ratified non-memory register op
    // (automatically admitted via FastOpKind::ExtCall without touching fast.rs).
    let ext = Arc::new(RatifiedAccExt(ExtensionDescriptor {
        id: ExtensionId::new("test_ratified_acc", "1.0"),
        class: ExtensionClass::StandardOrDraft {
            spec_name: "TestRatifiedAcc".into(),
            spec_version: "1.0".into(),
            ratified: true,
            misa_bit: None,
        },
        encodings: vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_0057)],
        csrs: vec![],
        has_state: true,
        context_status: ContextStatusClass::None,
        program_buffer_eligible: true,
        budget: TransactionBudget::ZERO,
    }));

    let mut initial_regs = [0u64; 32];
    initial_regs[1] = 17;
    initial_regs[2] = 25;
    let nop = 0x0000_0013u32;
    let acc_x1 = (1u32 << 15) | (3 << 7) | 0x57; // rd=x3, rs1=x1
    let acc_x2 = (2u32 << 15) | (4 << 7) | 0x57; // rd=x4, rs1=x2

    assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
        isa: IsaProfile::Rv64imafdc,
        extensions: vec![ext],
        ram_base: DEFAULT_PARITY_RAM_BASE,
        initial_regs,
        program_bytes: ExtensionParityCase::encode_words(&[nop, acc_x1, acc_x2]),
        expect_fast_batch_exec: true,
        test_sv39: true,
        custom_state_check: Some(Box::new(|fast_exts, step_exts| {
            let fast_acc = fast_exts
                .iter()
                .find_map(|s| s.as_any().downcast_ref::<CounterState>())
                .expect("fast CounterState")
                .acc;
            let step_acc = step_exts
                .iter()
                .find_map(|s| s.as_any().downcast_ref::<CounterState>())
                .expect("step CounterState")
                .acc;
            assert_eq!(fast_acc, 42);
            assert_eq!(fast_acc, step_acc);
        })),
        ..Default::default()
    });
}
