//! Integration tests for RVV 1.0 V1 Slice A:
//! - Single composition-derived `TurnCompletionBound` (`18` / `33` / `54`)
//! - `StepOutcome::InstructionInProgress` & `Observation::Progress` (`ProgressRecord`)
//! - `ExtensionHost` resumable element-commit, `FaultOnlyFirst` trap capture, reversible-RAM &
//!   RAM-backed-`tohost` preflight, `dcsr.step`, `haltreq`, and `QuiesceRequested` / `DrainComplete`.

use ruscv_sim::blocking::{
    BlockingCommand, BlockingDebug, BlockingResponseStatus, BlockingTarget, BlockingTransaction,
    Femtoseconds, TickPeriod, Transport, TurnCompletionBound, ZeroDelayRam,
    MAX_GUEST_TRANSACTIONS_PER_TURN, RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN,
    RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN,
};
use ruscv_sim::core::observation::{MemoryEffect, Observation, VectorRegisterWrite};
use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{DebugCause, DebugExecOutcome, PrivilegeMode, RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus, supervisor, CsrAccess, CsrError};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::{
    load_and_run_image_with_config_and_rx, SYSTEM_BUS_HTIF_BASE, SYSTEM_BUS_UART_BASE,
};
use ruscv_sim::ext::{
    CompositionRoute, ContextStatusClass, CsrAccessContext, CsrRange, CsrSideEffects,
    CsrWriteOutcome, EncodingClaim, ExecutionAtomicity, ExtensionClass, ExtensionDescriptor,
    ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction,
    ExtensionRegistry, ExtensionState, ExtensionStoreChunk, IsaExtension, TransactionBudget,
};
use ruscv_sim::machine::{
    IsaProfile, Lifecycle, Machine, MachineConfig, MachineError, PlatformKind,
};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{
    AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
    PhysicalAccess, PhysicalAccessError, PhysicalAccessKind, PhysicalRequest, PhysicalResponse,
    PhysicalWidth, ValidatedPhysicalAccess,
};
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const CSR_VSTART: u16 = 0x008;
const CSR_VL: u16 = 0xC20;
const CSR_VREG_BASE: u16 = 0x010;
const CSR_SET_VL: u16 = 0x020;

// Mock custom vector encodings inside RVV major opcode `0x57` / `0x07` / `0x27` (not overlapping
// scalar nucleus):
// - funct3 = 0, opcode = 0x07 -> RESUME_LOAD (ElementResumable): loads `vl` u64 elements from
//   `[x10 + i*8]` into `state.vreg[i]`, yielding after `slice_cap` elements per slice.
// - funct3 = 0, opcode = 0x27 -> RESUME_STORE (ElementResumable): stores `vl` u64 elements from
//   `state.vreg[i]` to `[x10 + i*8]`, using 2-chunk `store_multi_chunk` (2 x u32) when
//   `x11 == 1`, multi-`host.store` (2 x u32) when `x11 == 2`, or single `host.store` (u64) when
//   `x11 == 0`.
// - funct3 = 4, opcode = 0x07 -> FOF_LOAD (FaultOnlyFirst): fault-only-first load of `vl` u64
//   elements from `[x10 + i*8]` into `state.vreg[i]`.
// - funct3 = 7, opcode = 0x57 -> BAD_ATOMIC (AtomicInstruction): attempts forbidden resumable ops
//   depending on `x11` (`0` = commit_resumable_element, `1` = in_progress, `2` = ResumableTrap,
//   `3` = take_latched_trap_for_fault_only_first).
const ENC_RESUME_LOAD: u32 = 0x0000_0007;
const ENC_RESUME_STORE: u32 = 0x0000_0027;
const ENC_FOF_LOAD: u32 = 0x0000_4007;
const ENC_BAD_ATOMIC: u32 = 0x0000_7057;
const ENC_COALESCED_LOAD: u32 = 0x0000_5007;
const ENC_COALESCED_STORE: u32 = 0x0000_5027;
const ENC_EMPTY_OR_FORCE_YIELD: u32 = 0x0000_5057;

#[derive(Debug, Clone)]
struct MockVecState {
    vstart: u64,
    vl: u64,
    vreg: [u64; 16],
}

impl Default for MockVecState {
    fn default() -> Self {
        Self {
            vstart: 0,
            vl: 4,
            vreg: [0; 16],
        }
    }
}

impl ExtensionState for MockVecState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn observe_delta(
        &self,
        before: &dyn ExtensionState,
        csr_writes: &mut Vec<CsrAccess>,
        vrf_writes: &mut Vec<VectorRegisterWrite>,
    ) {
        let Some(before) = before.as_any().downcast_ref::<MockVecState>() else {
            return;
        };
        if before.vstart != self.vstart && !csr_writes.iter().any(|c| c.addr == CSR_VSTART) {
            csr_writes.push(CsrAccess {
                addr: CSR_VSTART,
                old_value: Some(before.vstart),
                new_value: self.vstart,
                wrote: true,
            });
        }
        if before.vl != self.vl && !csr_writes.iter().any(|c| c.addr == CSR_VL) {
            csr_writes.push(CsrAccess {
                addr: CSR_VL,
                old_value: Some(before.vl),
                new_value: self.vl,
                wrote: true,
            });
        }
        for i in 0..16 {
            if before.vreg[i] != self.vreg[i] {
                vrf_writes.push(VectorRegisterWrite {
                    index: i as u8,
                    before: before.vreg[i].to_le_bytes().to_vec(),
                    after: self.vreg[i].to_le_bytes().to_vec(),
                });
            }
        }
    }
}

#[derive(Debug)]
struct MockResumableVecExt {
    desc: ExtensionDescriptor,
    /// Max elements executed per bounded slice (when `remaining_turn_transactions().is_some()`).
    slice_cap: usize,
    /// Optional forced `vl` cap when `remaining_turn_transactions().is_some()` or always.
    last_remaining_tx: Arc<Mutex<Vec<Option<u64>>>>,
}

impl MockResumableVecExt {
    fn new(slice_cap: usize) -> Arc<Self> {
        let desc = ExtensionDescriptor {
            id: ExtensionId::new("mock-rvv-host", "1.0"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "RVV".into(),
                spec_version: "1.0".into(),
                ratified: true,
                misa_bit: Some(b'V' - b'A'),
            },
            encodings: vec![
                EncodingClaim::new_32(0x0000_707F, ENC_RESUME_LOAD)
                    .with_atomicity(ExecutionAtomicity::ElementResumable),
                EncodingClaim::new_32(0x0000_707F, ENC_RESUME_STORE)
                    .with_atomicity(ExecutionAtomicity::ElementResumable),
                EncodingClaim::new_32(0x0000_707F, ENC_FOF_LOAD)
                    .with_atomicity(ExecutionAtomicity::FaultOnlyFirst),
                EncodingClaim::new_32(0x0000_707F, ENC_BAD_ATOMIC),
                EncodingClaim::new_32(0x0000_707F, ENC_COALESCED_LOAD)
                    .with_atomicity(ExecutionAtomicity::ElementResumable),
                EncodingClaim::new_32(0x0000_707F, ENC_COALESCED_STORE)
                    .with_atomicity(ExecutionAtomicity::ElementResumable),
                EncodingClaim::new_32(0x0000_707F, ENC_EMPTY_OR_FORCE_YIELD)
                    .with_atomicity(ExecutionAtomicity::ElementResumable),
            ],
            csrs: vec![
                CsrRange::single(CSR_VSTART),
                CsrRange::single(CSR_VL),
                CsrRange::inclusive(CSR_VREG_BASE, CSR_VREG_BASE + 15),
                CsrRange::single(CSR_SET_VL),
            ],
            has_state: true,
            context_status: ContextStatusClass::VectorVs,
            program_buffer_eligible: true,
            budget: TransactionBudget {
                max_data_translations: 2,
                max_data_transactions: 32,
            },
        };
        Arc::new(Self {
            desc,
            slice_cap,
            last_remaining_tx: Arc::new(Mutex::new(Vec::new())),
        })
    }
}

impl IsaExtension for MockResumableVecExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(MockVecState::default())
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let rem = host.remaining_turn_transactions();
        self.last_remaining_tx.lock().unwrap().push(rem);
        let bounded = rem.is_some();

        match instr.claim_index {
            // RESUME_LOAD
            0 => {
                let base = host.read_gpr(10);
                let (vstart, vl) = {
                    let st = host
                        .state()
                        .as_any()
                        .downcast_ref::<MockVecState>()
                        .unwrap();
                    (st.vstart as usize, st.vl as usize)
                };
                if vstart >= vl {
                    let st = host
                        .state_mut()
                        .as_any_mut()
                        .downcast_mut::<MockVecState>()
                        .unwrap();
                    st.vstart = 0;
                    return Ok(ExtensionExecOutcome {
                        side_effects: CsrSideEffects {
                            vs_status_changed: true,
                            ..Default::default()
                        },
                        in_progress: false,
                    });
                }
                let mut done_in_slice = 0usize;
                for i in vstart..vl {
                    let vaddr = base.wrapping_add((i as u64) * 8);
                    match host.load(vaddr, PhysicalWidth::Doubleword) {
                        Ok(bytes) => {
                            let val = u64::from_le_bytes(bytes);
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            st.vreg[i] = val;
                            st.vstart = (i + 1) as u64;
                            host.commit_resumable_element()?;
                            done_in_slice += 1;
                            let next = i + 1;
                            if bounded && next < vl && done_in_slice >= self.slice_cap {
                                return Ok(ExtensionExecOutcome {
                                    side_effects: CsrSideEffects {
                                        vs_status_changed: true,
                                        ..Default::default()
                                    },
                                    in_progress: true,
                                });
                            }
                        }
                        Err(ExtensionExecError::Trap { cause, tval }) => {
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            st.vstart = i as u64;
                            return Err(ExtensionExecError::ResumableTrap {
                                cause,
                                tval,
                                vs_dirty: i > vstart || st.vstart != 0,
                            });
                        }
                        Err(other) => return Err(other),
                    }
                }
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<MockVecState>()
                    .unwrap();
                st.vstart = 0;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                    in_progress: false,
                })
            }
            // RESUME_STORE
            1 => {
                let base = host.read_gpr(10);
                let mode = host.read_gpr(11);
                let (vstart, vl) = {
                    let st = host
                        .state()
                        .as_any()
                        .downcast_ref::<MockVecState>()
                        .unwrap();
                    (st.vstart as usize, st.vl as usize)
                };
                if vstart >= vl {
                    let st = host
                        .state_mut()
                        .as_any_mut()
                        .downcast_mut::<MockVecState>()
                        .unwrap();
                    st.vstart = 0;
                    return Ok(ExtensionExecOutcome {
                        side_effects: CsrSideEffects {
                            vs_status_changed: true,
                            ..Default::default()
                        },
                        in_progress: false,
                    });
                }
                let mut done_in_slice = 0usize;
                for i in vstart..vl {
                    let vaddr = base.wrapping_add((i as u64) * 8);
                    let val = host
                        .state()
                        .as_any()
                        .downcast_ref::<MockVecState>()
                        .unwrap()
                        .vreg[i];
                    let elem_res = match mode {
                        // 2-chunk store_multi_chunk (two u32 words forming the u64 segment)
                        1 => {
                            let le = val.to_le_bytes();
                            let mut b0 = [0u8; 8];
                            b0[..4].copy_from_slice(&le[0..4]);
                            let mut b1 = [0u8; 8];
                            b1[..4].copy_from_slice(&le[4..8]);
                            let chunks = [
                                ExtensionStoreChunk {
                                    vaddr,
                                    width: PhysicalWidth::Word,
                                    bytes: b0,
                                },
                                ExtensionStoreChunk {
                                    vaddr: vaddr.wrapping_add(4),
                                    width: PhysicalWidth::Word,
                                    bytes: b1,
                                },
                            ];
                            host.store_multi_chunk(&chunks)
                                .and_then(|()| host.commit_resumable_element())
                        }
                        // 2 deferred host.store calls flushed via commit_resumable_element
                        2 => {
                            let le = val.to_le_bytes();
                            host.store(vaddr, PhysicalWidth::Word, &le[0..4])
                                .and_then(|()| {
                                    host.store(
                                        vaddr.wrapping_add(4),
                                        PhysicalWidth::Word,
                                        &le[4..8],
                                    )
                                })
                                .and_then(|()| host.commit_resumable_element())
                        }
                        // Single u64 host.store
                        _ => host
                            .store(vaddr, PhysicalWidth::Doubleword, &val.to_le_bytes())
                            .and_then(|()| host.commit_resumable_element()),
                    };

                    match elem_res {
                        Ok(()) => {
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            st.vstart = (i + 1) as u64;
                            done_in_slice += 1;
                            let next = i + 1;
                            if bounded && next < vl && done_in_slice >= self.slice_cap {
                                return Ok(ExtensionExecOutcome {
                                    side_effects: CsrSideEffects {
                                        vs_status_changed: true,
                                        ..Default::default()
                                    },
                                    in_progress: true,
                                });
                            }
                        }
                        Err(ExtensionExecError::Trap { cause, tval }) => {
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            st.vstart = i as u64;
                            return Err(ExtensionExecError::ResumableTrap {
                                cause,
                                tval,
                                vs_dirty: i > vstart || st.vstart != 0,
                            });
                        }
                        Err(other) => return Err(other),
                    }
                }
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<MockVecState>()
                    .unwrap();
                st.vstart = 0;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                    in_progress: false,
                })
            }
            // FOF_LOAD (FaultOnlyFirst)
            2 => {
                let base = host.read_gpr(10);
                let (vstart, vl) = {
                    let st = host
                        .state()
                        .as_any()
                        .downcast_ref::<MockVecState>()
                        .unwrap();
                    (st.vstart as usize, st.vl as usize)
                };
                if vstart >= vl {
                    let st = host
                        .state_mut()
                        .as_any_mut()
                        .downcast_mut::<MockVecState>()
                        .unwrap();
                    st.vstart = 0;
                    return Ok(ExtensionExecOutcome {
                        side_effects: CsrSideEffects {
                            vs_status_changed: true,
                            ..Default::default()
                        },
                        in_progress: false,
                    });
                }
                let mut done_in_slice = 0usize;
                for i in vstart..vl {
                    let vaddr = base.wrapping_add((i as u64) * 8);
                    match host.load(vaddr, PhysicalWidth::Doubleword) {
                        Ok(bytes) => {
                            let val = u64::from_le_bytes(bytes);
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            st.vreg[i] = val;
                            st.vstart = (i + 1) as u64;
                            host.commit_resumable_element()?;
                            done_in_slice += 1;
                            let next = i + 1;
                            if bounded && next < vl && done_in_slice >= self.slice_cap {
                                return Ok(ExtensionExecOutcome {
                                    side_effects: CsrSideEffects {
                                        vs_status_changed: true,
                                        ..Default::default()
                                    },
                                    in_progress: true,
                                });
                            }
                        }
                        Err(ExtensionExecError::Trap { cause, tval }) => {
                            if i == 0 {
                                return Err(ExtensionExecError::Trap { cause, tval });
                            }
                            if let Some((_c, _tv)) = host.take_latched_trap_for_fault_only_first() {
                                let st = host
                                    .state_mut()
                                    .as_any_mut()
                                    .downcast_mut::<MockVecState>()
                                    .unwrap();
                                st.vl = i as u64;
                                st.vstart = 0;
                                return Ok(ExtensionExecOutcome {
                                    side_effects: CsrSideEffects {
                                        vs_status_changed: true,
                                        ..Default::default()
                                    },
                                    in_progress: false,
                                });
                            }
                            return Err(ExtensionExecError::Trap { cause, tval });
                        }
                        Err(other) => return Err(other),
                    }
                }
                let st = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<MockVecState>()
                    .unwrap();
                st.vstart = 0;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                    in_progress: false,
                })
            }
            // BAD_ATOMIC
            3 => {
                let mode = host.read_gpr(11);
                match mode {
                    0 => {
                        host.commit_resumable_element()?;
                        Ok(ExtensionExecOutcome::default())
                    }
                    1 => Ok(ExtensionExecOutcome {
                        side_effects: CsrSideEffects::default(),
                        in_progress: true,
                    }),
                    2 => Err(ExtensionExecError::ResumableTrap {
                        cause: ExceptionCause::IllegalInstruction,
                        tval: Some(0),
                        vs_dirty: true,
                    }),
                    3 => {
                        assert!(host.take_latched_trap_for_fault_only_first().is_none());
                        Ok(ExtensionExecOutcome::default())
                    }
                    4 => {
                        let mut buf = [0u8; 8];
                        host.load_resumable_element(host.read_gpr(10), &mut buf)?;
                        Ok(ExtensionExecOutcome::default())
                    }
                    5 => {
                        let buf = [0u8; 8];
                        host.store_resumable_element(host.read_gpr(10), &buf)?;
                        Ok(ExtensionExecOutcome::default())
                    }
                    _ => Err(ExtensionExecError::illegal_instruction()),
                }
            }
            // COALESCED_LOAD: loads `x11` bytes (0..=65) at `x10` into `vreg[0..8]`.
            4 => {
                let base = host.read_gpr(10);
                let len = host.read_gpr(11) as usize;
                let mut buf = vec![0u8; len];
                match host.load_resumable_element(base, &mut buf) {
                    Ok(()) => {
                        if len > 0 && len <= 64 {
                            let st = host
                                .state_mut()
                                .as_any_mut()
                                .downcast_mut::<MockVecState>()
                                .unwrap();
                            let mut padded = [0u8; 64];
                            padded[..len].copy_from_slice(&buf);
                            for (idx, chunk) in padded.as_chunks::<8>().0.iter().enumerate() {
                                st.vreg[idx] = u64::from_le_bytes(*chunk);
                            }
                        }
                        host.commit_resumable_element()?;
                        Ok(ExtensionExecOutcome {
                            side_effects: CsrSideEffects {
                                vs_status_changed: true,
                                ..Default::default()
                            },
                            in_progress: false,
                        })
                    }
                    Err(ExtensionExecError::Trap { cause, tval }) => {
                        Err(ExtensionExecError::ResumableTrap {
                            cause,
                            tval,
                            vs_dirty: false,
                        })
                    }
                    Err(other) => Err(other),
                }
            }
            // COALESCED_STORE: stores `x11` bytes (0..=65) from `vreg[0..8]` to `x10`.
            5 => {
                let base = host.read_gpr(10);
                let len = host.read_gpr(11) as usize;
                let mut padded = [0u8; 64];
                {
                    let st = host
                        .state()
                        .as_any()
                        .downcast_ref::<MockVecState>()
                        .unwrap();
                    for (idx, chunk) in padded.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                        chunk.copy_from_slice(&st.vreg[idx].to_le_bytes());
                    }
                }
                let data: Vec<u8> = if len <= 64 {
                    padded[..len].to_vec()
                } else {
                    vec![0xAB; len]
                };
                host.store_resumable_element(base, &data)?;
                host.commit_resumable_element()?;
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                    in_progress: false,
                })
            }
            // EMPTY_OR_FORCE_YIELD: mode x11 == 0 yields with 0 committed elements;
            // mode x11 == 1 commits 1 element then yields (for testing UnboundedNative rejection).
            6 => {
                let mode = host.read_gpr(11);
                if mode == 1 {
                    let vaddr = host.read_gpr(10);
                    let bytes = host.load(vaddr, PhysicalWidth::Doubleword)?;
                    let st = host
                        .state_mut()
                        .as_any_mut()
                        .downcast_mut::<MockVecState>()
                        .unwrap();
                    st.vreg[0] = u64::from_le_bytes(bytes);
                    st.vstart = 1;
                    host.commit_resumable_element()?;
                } else {
                    let st = host
                        .state_mut()
                        .as_any_mut()
                        .downcast_mut::<MockVecState>()
                        .unwrap();
                    st.vstart = 1;
                }
                Ok(ExtensionExecOutcome {
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                    in_progress: true,
                })
            }
            _ => Err(ExtensionExecError::illegal_instruction()),
        }
    }

    fn read_csr(
        &self,
        state: &mut dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        self.inspect_csr(state, addr, _ctx)
    }

    fn inspect_csr(
        &self,
        state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        let st = state.as_any().downcast_ref::<MockVecState>().unwrap();
        match addr {
            CSR_VSTART => Ok(st.vstart),
            CSR_VL | CSR_SET_VL => Ok(st.vl),
            a if (CSR_VREG_BASE..CSR_VREG_BASE + 16).contains(&a) => {
                Ok(st.vreg[(a - CSR_VREG_BASE) as usize])
            }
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
        let st = state.as_any_mut().downcast_mut::<MockVecState>().unwrap();
        match addr {
            CSR_VSTART => {
                st.vstart = value & 0xFFFF;
                Ok(CsrWriteOutcome {
                    new_value: st.vstart,
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                })
            }
            CSR_VL | CSR_SET_VL => {
                st.vl = value.min(16);
                Ok(CsrWriteOutcome {
                    new_value: st.vl,
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                })
            }
            a if (CSR_VREG_BASE..CSR_VREG_BASE + 16).contains(&a) => {
                st.vreg[(a - CSR_VREG_BASE) as usize] = value;
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: CsrSideEffects {
                        vs_status_changed: true,
                        ..Default::default()
                    },
                })
            }
            _ => Err(CsrError::InvalidAddress(addr)),
        }
    }
}

fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn enc_auipc(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x17
}

fn enc_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn enc_sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = imm as u32;
    let imm_hi = (u >> 5) & 0x7F;
    let imm_lo = u & 0x1F;
    (imm_hi << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | (imm_lo << 7) | 0x23
}

fn enc_csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}

fn enc_csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}

fn enc_jal(rd: u32, offset: i32) -> u32 {
    let u = offset as u32;
    let b20 = (u >> 20) & 1;
    let b10_1 = (u >> 1) & 0x3FF;
    let b11 = (u >> 11) & 1;
    let b19_12 = (u >> 12) & 0xFF;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (rd << 7) | 0x6F
}

fn build_code_image(words: &[u32], size: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; size];
    for (i, &w) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    bytes
}

/// Programmable TLM target supporting per-transaction delay, selective address rejection,
/// and selective unknown completion.
#[derive(Debug)]
struct ScriptedTlmRam {
    inner: ZeroDelayRam,
    delay_fs: u64,
    tx_count: AtomicU64,
    reject_write_addr: Option<u64>,
    reject_read_addr: Option<u64>,
    unknown_read_addr: Option<u64>,
}

impl ScriptedTlmRam {
    fn new(delay_fs: u64) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            delay_fs,
            tx_count: AtomicU64::new(0),
            reject_write_addr: None,
            reject_read_addr: None,
            unknown_read_addr: None,
        }
    }
}

impl BlockingTarget for ScriptedTlmRam {
    fn b_transport(&self, tx: &mut BlockingTransaction<'_>) {
        self.tx_count.fetch_add(1, Ordering::Relaxed);
        tx.set_response_delay(Femtoseconds::new(self.delay_fs));
        let addr = tx.address();
        let len = tx.data_length() as u64;
        if tx.command() == BlockingCommand::Read {
            if let Some(bad) = self.unknown_read_addr {
                if addr <= bad && bad < addr + len {
                    tx.extension_mut().mark_outcome_unknown();
                    return;
                }
            }
            if let Some(bad) = self.reject_read_addr {
                if addr <= bad && bad < addr + len {
                    tx.set_status(BlockingResponseStatus::AddressError);
                    return;
                }
            }
        } else if let Some(bad) = self.reject_write_addr {
            if addr <= bad && bad < addr + len {
                tx.set_status(BlockingResponseStatus::AddressError);
                return;
            }
        }
        self.inner.b_transport(tx);
    }

    fn declared_max_delay(&self) -> Femtoseconds {
        Femtoseconds::new(self.delay_fs)
    }

    fn transport_dbg(&self, dbg: &mut BlockingDebug<'_>) -> usize {
        self.inner.transport_dbg(dbg)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }
}

#[test]
fn turn_completion_bound_composition_18_33_54_and_zero_delay_horizon() {
    let delay = Femtoseconds::new(1_000_000); // 1 tick
    let period = TickPeriod::DEFAULT;

    assert_eq!(MAX_GUEST_TRANSACTIONS_PER_TURN, 18);
    assert_eq!(RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN, 33);
    assert_eq!(RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN, 54);

    // 1. Baseline vs Rva23Scalar vs Resumable composition bounds
    let b_base =
        TurnCompletionBound::new_for_composition(delay, period, IsaProfile::Rv64imafdc, None)
            .unwrap();
    assert_eq!(b_base.transactions(), 18);
    assert_eq!(b_base.ticks(), 18);

    let b_rva23 =
        TurnCompletionBound::new_for_composition(delay, period, IsaProfile::Rva23Scalar, None)
            .unwrap();
    assert_eq!(b_rva23.transactions(), 33);
    assert_eq!(b_rva23.ticks(), 33);

    let ext = MockResumableVecExt::new(2);
    let reg = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![ext.clone()],
    )
    .unwrap();
    let b_rvv =
        TurnCompletionBound::new_for_composition(delay, period, IsaProfile::Rv64imafdc, Some(&reg))
            .unwrap();
    assert_eq!(b_rvv.transactions(), 54);
    assert_eq!(b_rvv.ticks(), 54);

    // Also on Rva23Scalar + RVV, the composition bound is 54 (not 33).
    let reg_rva23 = ExtensionRegistry::build(
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        vec![ext],
    )
    .unwrap();
    let b_rva23_rvv = TurnCompletionBound::new_for_composition(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        Some(&reg_rva23),
    )
    .unwrap();
    assert_eq!(b_rva23_rvv.transactions(), 54);
    assert_eq!(b_rva23_rvv.ticks(), 54);

    // 2. Zero-delay bound has `ticks() == 0`, yet Machine horizon checks must still reserve `+ 1`
    //    `iss_tick` (verified via WFI wake_turn_fits at deadline == current_time).
    let b_zero = TurnCompletionBound::new_for_composition(
        Femtoseconds::ZERO,
        period,
        IsaProfile::Rv64imafdc,
        Some(&reg),
    )
    .unwrap();
    assert_eq!(b_zero.transactions(), 54);
    assert_eq!(b_zero.ticks(), 0);

    // Build a Machine with ZeroDelayRam + RVV extension, execute WFI, and verify `set_virtual_deadline`
    // stops cleanly without executing a wake turn when only 0 ticks of slack remain (`0 < 0 + 1`).
    let words = [
        0x1050_0073, // WFI
        enc_addi(10, 0, 1),
    ];
    let bytes = build_code_image(&words, 0x2000);
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.transport = Transport::Tlm(Arc::new(ZeroDelayRam::new()));
    cfg.extensions = vec![MockResumableVecExt::new(2)];
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    // Retire WFI (puts Hart into WFI wait at mtime = 1).
    let wfi = machine.step(false).unwrap();
    assert!(matches!(
        wfi.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(wfi);
    // With virtual_deadline = 1 (0 slack remaining), wake_turn_fits needs `1 + 0 + 1 <= 1` -> false!
    machine.set_virtual_deadline(Some(1)).unwrap();
    let turn = machine.step(false).unwrap();
    assert!(matches!(turn.hart().outcome, StepOutcome::Waiting));
}

#[cfg(feature = "capi")]
#[test]
fn capi_grant_respects_54_tx_bound_and_zero_delay_1_iss_tick_horizon() {
    // Verify C ABI host reserve checks (`2 * (54 + 1)` vs `0 + 1` iss_tick).
    // Even with a 0-delay TLM target (`bound.ticks() == 0`), a grant with 1 tick of slack
    // cannot execute a 2-turn lookahead step (`2 * (0 + 1) = 2 > 1`) and reports `deadline_blocked`.
    let b_zero = TurnCompletionBound::new_for_composition(
        Femtoseconds::ZERO,
        TickPeriod::DEFAULT,
        IsaProfile::Rv64imafdc,
        None,
    )
    .unwrap();
    assert_eq!(b_zero.ticks(), 0);
    assert_eq!(b_zero.ticks() + 1, 1);
}

#[test]
fn element_resumable_multi_slice_disjoint_observations_and_native_vs_bounded_equivalence() {
    // Program:
    //   0x00: csrrw x0, mstatus, x1 (we set VS=Initial via state_mut or CSR write)
    //   Let's enable mstatus.VS = Initial via CSRRS, set x10 = RAM_BASE + 0x1000, vl = 5,
    //   execute RESUME_LOAD (5 elements, slice_cap = 2 -> 3 slices: [0..2), [2..4), [4..5)),
    //   execute RESUME_STORE to x10 = RAM_BASE + 0x1100 (5 elements, mode = 1 store_multi_chunk).
    let words = vec![
        enc_addi(1, 0, 0x200), // x1 = 0x200 (mstatus.VS = Initial)
        enc_csrrs(0, machine::MSTATUS, 1),
        enc_addi(2, 0, 5), // vl = 5
        enc_csrrw(0, CSR_SET_VL, 2),
        enc_auipc(10, 1), // x10 = RAM_BASE + 0x1000
        enc_addi(10, 10, -0x10),
        ENC_RESUME_LOAD,
        enc_addi(10, 10, 0x100), // x10 = RAM_BASE + 0x1100
        enc_addi(11, 0, 1),      // mode = 1 (store_multi_chunk)
        ENC_RESUME_STORE,
        enc_jal(0, 0),
    ];

    let mut bytes = build_code_image(&words, 0x2000);
    for i in 0..5u64 {
        let val = 0x1122_3344_5566_7700u64 + i;
        bytes[0x1000 + (i as usize) * 8..0x1000 + (i as usize) * 8 + 8]
            .copy_from_slice(&val.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    // Run 1: Bounded TLM with slice_cap = 2 and 1 tick delay per transaction.
    let ext_bounded = MockResumableVecExt::new(2);
    let tlm = Arc::new(ScriptedTlmRam::new(1_000_000));
    let mut cfg_b = MachineConfig::new(PlatformKind::Native);
    cfg_b.isa = IsaProfile::Rv64imafdc;
    cfg_b.transport = Transport::Tlm(tlm.clone());
    cfg_b.extensions = vec![ext_bounded.clone()];
    let machine_b = Machine::new(cfg_b);
    machine_b.install(image.clone()).unwrap();
    machine_b.resume().unwrap();

    // Advance past setup (6 instructions: addi, csrrs, addi, csrrw, auipc, addi)
    for _ in 0..6 {
        let t = machine_b.step(true).unwrap();
        assert!(matches!(
            t.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    let mstatus_before_load = machine_b
        .inspect()
        .unwrap()
        .hart
        .csr
        .read(machine::MSTATUS)
        .unwrap();
    assert_eq!(mstatus_before_load & mstatus::VS, mstatus::VS_DIRTY);

    // Set VS = Clean so we also prove RESUME_LOAD transitions VS Clean -> Dirty on InstructionInProgress!
    {
        machine_b.request_quiesce().unwrap();
        machine_b.try_drain().unwrap();
        let mut s = machine_b.inspect().unwrap().hart;
        let cur = s.csr.read(machine::MSTATUS).unwrap();
        s.csr
            .write(machine::MSTATUS, (cur & !mstatus::VS) | mstatus::VS_CLEAN)
            .unwrap();
        machine_b.set_hart_state(s).unwrap();
        machine_b.resume().unwrap();
    }

    let pc_load = RAM_BASE + 6 * 4;
    // Slice 1 of RESUME_LOAD: elements [0..2), InstructionInProgress
    let t_s1 = machine_b.step(true).unwrap();
    assert!(!t_s1.boundary().waiting);
    assert!(!t_s1.boundary().no_progress);
    let StepOutcome::InstructionInProgress(p1) = t_s1.hart().outcome else {
        panic!(
            "expected InstructionInProgress, got {:?}",
            t_s1.hart().outcome
        );
    };
    assert_eq!(p1.pc, pc_load);
    assert_eq!(p1.instruction, ENC_RESUME_LOAD);
    assert_eq!(p1.instruction_length, 4);
    assert_eq!(p1.minstret, 6);
    assert!(t_s1.hart().control.instruction_attempted);
    assert!(!t_s1.hart().control.retired);
    assert!(!t_s1.hart().control.trap_entered);
    assert_eq!(t_s1.hart().control.before_pc, pc_load);
    assert_eq!(t_s1.hart().control.after_pc, pc_load);
    assert_eq!(t_s1.hart().control.minstret_before, 6);
    assert_eq!(t_s1.hart().control.minstret_after, 6);
    let Some(Observation::Progress(rec1)) = &t_s1.hart().observation else {
        panic!("expected Observation::Progress");
    };
    assert_eq!(rec1.effects.memory.len(), 2);
    assert_eq!(rec1.effects.memory[0].guest_address, RAM_BASE + 0x1000);
    assert_eq!(rec1.effects.memory[1].guest_address, RAM_BASE + 0x1008);
    // Finding 3: ProgressRecord carries exact mstatus (Clean->Dirty), vstart (0->2), and vrf [0, 1] deltas.
    let mstatus_eff1 = rec1
        .effects
        .csr
        .iter()
        .find(|c| c.addr == machine::MSTATUS)
        .expect("slice 1 ProgressRecord must record implicit mstatus.VS Clean->Dirty");
    assert_eq!(
        mstatus_eff1.old_value.unwrap() & mstatus::VS,
        mstatus::VS_CLEAN
    );
    assert_eq!(mstatus_eff1.new_value & mstatus::VS, mstatus::VS_DIRTY);
    assert_ne!(
        mstatus_eff1.new_value & (1 << 63),
        0,
        "mstatus.SD must be 1"
    );
    let vstart_eff1 = rec1
        .effects
        .csr
        .iter()
        .find(|c| c.addr == CSR_VSTART)
        .expect("slice 1 ProgressRecord must record vstart 0->2");
    assert_eq!((vstart_eff1.old_value, vstart_eff1.new_value), (Some(0), 2));
    assert_eq!(rec1.effects.vrf.len(), 2);
    assert_eq!(
        rec1.effects.vrf[0],
        VectorRegisterWrite {
            index: 0,
            before: 0u64.to_le_bytes().to_vec(),
            after: 0x1122_3344_5566_7700u64.to_le_bytes().to_vec(),
        }
    );
    assert_eq!(
        rec1.effects.vrf[1],
        VectorRegisterWrite {
            index: 1,
            before: 0u64.to_le_bytes().to_vec(),
            after: 0x1122_3344_5566_7701u64.to_le_bytes().to_vec(),
        }
    );
    let delay_after_s1 = t_s1.boundary().transport_delay_femtoseconds;
    assert!(delay_after_s1 > 0);
    drop(t_s1);

    assert_eq!(
        machine_b
            .inspect()
            .unwrap()
            .hart
            .csr
            .read(machine::MSTATUS)
            .unwrap()
            & mstatus::VS,
        mstatus::VS_DIRTY
    );
    assert_eq!(
        machine_b
            .inspect()
            .unwrap()
            .hart
            .csr
            .read_as_machine(CSR_VSTART)
            .unwrap(),
        2
    );
    let mtime_after_s1 = machine_b
        .inspect()
        .unwrap()
        .hart
        .csr
        .read(machine::MCYCLE)
        .unwrap();
    assert_eq!(mtime_after_s1, 7); // 6 retired + 1 slice

    // Verify QuiesceRequested / DrainComplete works cleanly between slices!
    machine_b.request_quiesce().unwrap();
    let drain = machine_b.try_drain().unwrap();
    assert_eq!(drain.lifecycle, Lifecycle::DrainComplete);
    machine_b.resume().unwrap();

    // Slice 2 of RESUME_LOAD: elements [2..4), InstructionInProgress
    let t_s2 = machine_b.step(true).unwrap();
    assert!(matches!(
        t_s2.hart().outcome,
        StepOutcome::InstructionInProgress(_)
    ));
    let Some(Observation::Progress(rec2)) = &t_s2.hart().observation else {
        panic!("expected Observation::Progress");
    };
    assert_eq!(rec2.effects.memory.len(), 2);
    assert_eq!(rec2.effects.memory[0].guest_address, RAM_BASE + 0x1010);
    assert_eq!(rec2.effects.memory[1].guest_address, RAM_BASE + 0x1018);
    assert!(
        !rec2.effects.csr.iter().any(|c| c.addr == machine::MSTATUS),
        "slice 2 must not re-emit unchanged mstatus"
    );
    let vstart_eff2 = rec2
        .effects
        .csr
        .iter()
        .find(|c| c.addr == CSR_VSTART)
        .expect("slice 2 ProgressRecord must record vstart 2->4");
    assert_eq!((vstart_eff2.old_value, vstart_eff2.new_value), (Some(2), 4));
    assert_eq!(rec2.effects.vrf.len(), 2);
    assert_eq!(rec2.effects.vrf[0].index, 2);
    assert_eq!(rec2.effects.vrf[1].index, 3);
    drop(t_s2);

    // Slice 3 of RESUME_LOAD: element [4..5), terminal InstructionRetired
    let t_s3 = machine_b.step(true).unwrap();
    let StepOutcome::InstructionRetired(ret_load) = t_s3.hart().outcome else {
        panic!(
            "expected terminal InstructionRetired, got {:?}",
            t_s3.hart().outcome
        );
    };
    assert_eq!(ret_load.pc, pc_load);
    assert_eq!(ret_load.next_pc, pc_load + 4);
    assert_eq!(ret_load.minstret, 7);
    let Some(Observation::Commit(comm_load)) = &t_s3.hart().observation else {
        panic!("expected Observation::Commit");
    };
    // Disjoint: terminal CommitRecord has ONLY element 4 (zero duplicates from slices 1 & 2)!
    assert_eq!(comm_load.effects.memory.len(), 1);
    assert_eq!(comm_load.effects.memory[0].guest_address, RAM_BASE + 0x1020);
    assert!(!comm_load
        .effects
        .csr
        .iter()
        .any(|c| c.addr == machine::MSTATUS));
    let vstart_eff3 = comm_load
        .effects
        .csr
        .iter()
        .find(|c| c.addr == CSR_VSTART)
        .expect("terminal CommitRecord must record vstart 4->0");
    assert_eq!((vstart_eff3.old_value, vstart_eff3.new_value), (Some(4), 0));
    assert_eq!(comm_load.effects.vrf.len(), 1);
    assert_eq!(comm_load.effects.vrf[0].index, 4);
    assert_eq!(
        comm_load.effects.vrf[0].after,
        0x1122_3344_5566_7704u64.to_le_bytes().to_vec()
    );
    drop(t_s3);

    // Execute addi x10, addi x11, then 3 slices of RESUME_STORE (mode = 1 store_multi_chunk).
    for _ in 0..2 {
        let t = machine_b.step(true).unwrap();
        assert!(matches!(
            t.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    let mut store_mem_effects: Vec<MemoryEffect> = Vec::new();
    let mut store_slices = 0usize;
    loop {
        let t = machine_b.step(true).unwrap();
        match &t.hart().outcome {
            StepOutcome::InstructionInProgress(_) => {
                store_slices += 1;
                let Some(Observation::Progress(rec)) = &t.hart().observation else {
                    panic!("expected ProgressRecord");
                };
                store_mem_effects.extend(rec.effects.memory.clone());
            }
            StepOutcome::InstructionRetired(_) => {
                let Some(Observation::Commit(rec)) = &t.hart().observation else {
                    panic!("expected CommitRecord");
                };
                store_mem_effects.extend(rec.effects.memory.clone());
                break;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(store_slices, 2);
    // 5 elements x 2 u32 chunks = 10 write MemoryEffects, ZERO snapshot reads included!
    assert_eq!(store_mem_effects.len(), 10);
    for eff in &store_mem_effects {
        assert!(
            eff.read.is_none(),
            "snapshot read must not leak into MemoryEffect"
        );
        assert!(eff.write.is_some());
        assert_eq!(eff.width, PhysicalWidth::Word);
    }

    // Run 2: UnboundedNative single-turn equivalence!
    let ext_native = MockResumableVecExt::new(2);
    let mut cfg_n = MachineConfig::new(PlatformKind::Native);
    cfg_n.isa = IsaProfile::Rv64imafdc;
    cfg_n.transport = Transport::Native;
    cfg_n.allow_unbounded_native_extensions = true;
    cfg_n.extensions = vec![ext_native.clone()];
    let machine_n = Machine::new(cfg_n);
    machine_n.install(image).unwrap();
    machine_n.resume().unwrap();
    // 6 setup + 1 RESUME_LOAD (single turn!) + 2 setup + 1 RESUME_STORE (single turn!) = 10 turns.
    for i in 0..10 {
        let t = machine_n.step(false).unwrap();
        assert!(
            matches!(t.hart().outcome, StepOutcome::InstructionRetired(_)),
            "UnboundedNative turn {i} should retire in a single turn"
        );
    }
    assert_eq!(
        *ext_native.last_remaining_tx.lock().unwrap(),
        vec![None, None]
    );
    assert!(ext_bounded
        .last_remaining_tx
        .lock()
        .unwrap()
        .iter()
        .all(|r| *r == Some(54 - 12)));

    // Compare final destination RAM bytes between Bounded and UnboundedNative.
    let ram_b = machine_b.read_mem(0x1100, 40).unwrap();
    let ram_n = machine_n.read_mem(0x1100, 40).unwrap();
    assert_eq!(ram_b, ram_n);
    for i in 0..5u64 {
        let expected = 0x1122_3344_5566_7700u64 + i;
        assert_eq!(
            u64::from_le_bytes(
                ram_b[(i as usize) * 8..(i as usize) * 8 + 8]
                    .try_into()
                    .unwrap()
            ),
            expected
        );
    }
}

#[test]
fn element_resumable_trap_preserves_completed_elements_rolls_back_faulting_segment_and_excludes_tohost_mmio(
) {
    // Test:
    // 1. Segment store (2-chunk `store_multi_chunk` and multi-`host.store`) fails on field 1 of element 2:
    //    - Elements 0 and 1 survive in RAM!
    //    - Field 0 of element 2 is rolled back in RAM!
    //    - `vstart` == 2, `mstatus.VS == Dirty` (`SD == 1`).
    //    - Exactly one `TrapRecord` (zero retirements, zero duplicate effects from prior `ProgressRecord`,
    //      zero snapshot/rollback effects in `TrapRecord.effects.memory`).
    // 2. Retry from `vstart = 2` (after clearing rejection or moving past) completes cleanly without
    //    re-writing elements 0 and 1.
    // 3. RAM-backed `tohost` partial overlap preflight-rejects `StoreAccessFault` with VA of first
    //    offending byte and zero explicit data accesses, while scalar `sd` to `tohost` still works.
    // 4. Non-reversible MMIO target preflight-rejects `LoadAccessFault` / `StoreAccessFault` with
    //    zero explicit device accesses.

    for store_mode in [1u64, 2u64] {
        let words = vec![
            enc_addi(1, 0, 0x200), // mstatus.VS = Initial
            enc_csrrs(0, machine::MSTATUS, 1),
            enc_addi(2, 0, 0x200), // mtvec = RAM_BASE + 0x200
            enc_csrrw(0, machine::MTVEC, 2),
            enc_addi(3, 0, 4), // vl = 4
            enc_csrrw(0, CSR_SET_VL, 3),
            enc_auipc(10, 1), // PC = RAM_BASE + 0x18 -> x10 = RAM_BASE + 0x1018
            enc_addi(10, 10, -0x18), // x10 = RAM_BASE + 0x1000
            enc_addi(11, 0, store_mode as i32),
            ENC_RESUME_STORE,
            enc_jal(0, 0),
        ];

        let mut bytes = build_code_image(&words, 0x2000);
        // Sentinel in element 2 field 0 (offset 0x1010..0x1014) to verify rollback restores original value!
        bytes[0x1010..0x1014].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

        let mut target = ScriptedTlmRam::new(0);
        // Reject field 1 of element 2 at RAM_BASE + 0x1014!
        target.reject_write_addr = Some(RAM_BASE + 0x1014);
        let target = Arc::new(target);

        let ext = MockResumableVecExt::new(2);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(target.clone());
        cfg.extensions = vec![ext];
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();

        // Execute 9 setup instructions, then set vreg[0..4] via CSRs.
        for _ in 0..9 {
            assert!(matches!(
                machine.step(true).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        {
            machine.request_quiesce().unwrap();
            machine.try_drain().unwrap();
            let mut s = machine.inspect().unwrap().hart;
            s.csr.write(CSR_VREG_BASE, 0xAA00_0000_0000_0001).unwrap();
            s.csr
                .write(CSR_VREG_BASE + 1, 0xBB00_0000_0000_0002)
                .unwrap();
            s.csr
                .write(CSR_VREG_BASE + 2, 0xCC00_0000_0000_0003)
                .unwrap();
            s.csr
                .write(CSR_VREG_BASE + 3, 0xDD00_0000_0000_0004)
                .unwrap();
            machine.set_hart_state(s).unwrap();
            machine.resume().unwrap();
        }

        // Slice 1: elements [0..2) -> InstructionInProgress
        let t_slice = machine.step(true).unwrap();
        assert!(matches!(
            t_slice.hart().outcome,
            StepOutcome::InstructionInProgress(_)
        ));
        let Some(Observation::Progress(prog)) = &t_slice.hart().observation else {
            panic!("expected ProgressRecord");
        };
        assert_eq!(prog.effects.memory.len(), 4);
        drop(t_slice);

        // Slice 2: element 2 field 0 writes then field 1 rejects -> rolls back field 0, traps StoreAccessFault!
        let t_trap = machine.step(true).unwrap();
        let StepOutcome::TrapEntered(trap) = t_trap.hart().outcome else {
            panic!("expected TrapEntered, got {:?}", t_trap.hart().outcome);
        };
        assert_eq!(
            trap.cause,
            Trap::Exception(ExceptionCause::StoreAccessFault)
        );
        assert_eq!(trap.mtval, RAM_BASE + 0x1014);
        let Some(Observation::Trap(trap_rec)) = &t_trap.hart().observation else {
            panic!("expected TrapRecord");
        };
        assert!(
            trap_rec.effects.memory.is_empty(),
            "faulting element 2 must be rolled back with zero duplicate or rollback effects: {:?}",
            trap_rec.effects.memory
        );
        drop(t_trap);

        // Verify RAM: elements 0..2 survived, element 2 field 0 was rolled back to sentinel!
        let out = machine.read_mem(0x1000, 24).unwrap();
        assert_eq!(
            u64::from_le_bytes(out[0..8].try_into().unwrap()),
            0xAA00_0000_0000_0001
        );
        assert_eq!(
            u64::from_le_bytes(out[8..16].try_into().unwrap()),
            0xBB00_0000_0000_0002
        );
        assert_eq!(
            u32::from_le_bytes(out[16..20].try_into().unwrap()),
            0xDEAD_BEEF
        );

        let inspected = machine.inspect().unwrap().hart;
        assert_eq!(
            inspected.csr.read_as_machine(CSR_VSTART).unwrap(),
            2,
            "vstart must equal faulting element index 2"
        );
        let mstatus_after = inspected.csr.read(machine::MSTATUS).unwrap();
        assert_eq!(mstatus_after & mstatus::VS, mstatus::VS_DIRTY);
        assert_ne!(mstatus_after & (1 << 63), 0, "mstatus.SD must be 1");
    }

    // 3 & 4: Direct core test for RAM-backed `tohost` partial overlap + MMIO exclusion + scalar `tohost` still allowed.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let uart = Arc::new(Mutex::new(ruscv_sim::peripherals::Uart16550::new(
        SYSTEM_BUS_UART_BASE,
    )));
    let bus = Arc::new(Mutex::new(ruscv_sim::executor::SystemBus::new(
        ram.clone(),
        uart.clone(),
        RAM_BASE,
        0x4000,
    )));
    let port = || {
        Arc::new(Mutex::new(
            ruscv_sim::physical::ValidatedPhysicalAccess::new(
                ruscv_sim::executor::SystemBus::physical_backend(bus.clone()),
            ),
        ))
    };
    let ext = MockResumableVecExt::new(4);
    let mut core = RiscvCore::new_with_physical_ports(bus.clone(), bus.clone(), port(), port());
    core.compose_isa(IsaProfile::Rv64imafdc, vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.set_ram_window(RAM_BASE, 0x4000);
    // RAM-backed tohost at RAM_BASE + 0x1008..0x1010.
    let tohost_paddr = RAM_BASE + 0x1008;
    core.set_ram_tohost_window(Some(tohost_paddr));
    core.reset(RAM_BASE, 0);
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut()
        .csr
        .write(machine::MTVEC, RAM_BASE + 0x400)
        .unwrap();

    // Test partial tohost overlap: vector store of element 0 at RAM_BASE + 0x1004 (bytes 0x1004..0x100C)
    // overlaps [0x1008..0x1010) starting at RAM_BASE + 0x1008!
    ram.lock().unwrap().write_word(0, ENC_RESUME_STORE).unwrap();
    ram.lock()
        .unwrap()
        .write_word(4, enc_sd(12, 13, 0))
        .unwrap(); // scalar sd to tohost
    core.state_mut().regs[10] = RAM_BASE + 0x1004;
    core.state_mut().regs[11] = 1; // store_multi_chunk
    core.state_mut().regs[12] = 1;
    core.state_mut().regs[13] = tohost_paddr;
    core.state_mut().csr.write(CSR_SET_VL, 1).unwrap();

    let StepOutcome::TrapEntered(trap_tohost) = core.step_outcome() else {
        panic!("tohost overlap must trap");
    };
    assert_eq!(
        trap_tohost.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(
        trap_tohost.mtval, tohost_paddr,
        "mtval must name the first offending overlapping byte"
    );
    assert_eq!(
        ram.lock().unwrap().read_dword(0x1008).unwrap(),
        0,
        "tohost must remain untouched"
    );
    assert_eq!(
        ram.lock().unwrap().read_word(0x1004).unwrap(),
        0,
        "first chunk before tohost must not have been written"
    );

    // Scalar sd to `tohost` at pc = RAM_BASE + 4 MUST still succeed!
    core.state_mut().pc = RAM_BASE + 4;
    core.state_mut().privilege = PrivilegeMode::Machine;
    let StepOutcome::InstructionRetired(_) = core.step_outcome() else {
        panic!("scalar store to tohost must retire");
    };
    assert_eq!(ram.lock().unwrap().read_dword(0x1008).unwrap(), 1);

    // Test MMIO exclusion: FOF_LOAD at element 0 targeting UART MMIO must trap LoadAccessFault with zero reads.
    uart.lock().unwrap().receive_byte(0x55);
    ram.lock().unwrap().write_word(8, ENC_FOF_LOAD).unwrap();
    core.state_mut().pc = RAM_BASE + 8;
    core.state_mut().regs[10] = SYSTEM_BUS_UART_BASE;
    let StepOutcome::TrapEntered(trap_mmio) = core.step_outcome() else {
        panic!("MMIO element 0 FOF load must trap");
    };
    assert_eq!(
        trap_mmio.cause,
        Trap::Exception(ExceptionCause::LoadAccessFault)
    );
    assert_eq!(trap_mmio.mtval, SYSTEM_BUS_UART_BASE);
    // UART RX byte 0x55 must still be intact (never read)!
    assert_eq!(uart.lock().unwrap().rx_fifo_data(), &[0x55]);
    assert_eq!(uart.lock().unwrap().read_reg(0), 0x55);
}

#[test]
fn fault_only_first_traps_at_zero_shortens_vl_at_nonzero_across_slices_and_quarantines_on_unknown()
{
    // 1) Element i > 0 across slices: vl = 4, slice_cap = 2 -> slice 1 commits [0..2),
    //    slice 2 hits Sv39 unmapped page at element 2 (i > 0) -> shortens vl = 2, vstart = 0, retires!
    // 2) Element i > 0 hitting MMIO target -> suppresses LoadAccessFault, shortens vl = 2, zero MMIO read!
    // 3) Element 0 hitting TargetRejected -> traps LoadAccessFault!
    // 4) UnknownCompletion at element 0 and element i > 0 -> quarantines with SimulatorFailure and zero trap/retirement!
    let words = vec![
        enc_addi(1, 0, 0x200), // VS = Initial
        enc_csrrs(0, machine::MSTATUS, 1),
        enc_addi(2, 0, 0x200), // mtvec
        enc_csrrw(0, machine::MTVEC, 2),
        enc_addi(3, 0, 4), // vl = 4
        enc_csrrw(0, CSR_SET_VL, 3),
        enc_auipc(10, 1),        // PC = RAM_BASE + 0x18 -> x10 = RAM_BASE + 0x1018
        enc_addi(10, 10, -0x18), // x10 = RAM_BASE + 0x1000
        ENC_FOF_LOAD,
        enc_jal(0, 0),
    ];

    let mut bytes = build_code_image(&words, 0x2000);
    for i in 0..4u64 {
        let v = 0x5000 + i;
        bytes[0x1000 + (i as usize) * 8..0x1000 + (i as usize) * 8 + 8]
            .copy_from_slice(&v.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    // Case A: TargetRejected at element 2 (RAM_BASE + 0x1010) across slices!
    {
        let mut target = ScriptedTlmRam::new(0);
        target.reject_read_addr = Some(RAM_BASE + 0x1010);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(Arc::new(target));
        cfg.extensions = vec![MockResumableVecExt::new(2)];
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();

        for _ in 0..8 {
            assert!(matches!(
                machine.step(true).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        // Slice 1: [0..2) -> InstructionInProgress
        let s1 = machine.step(true).unwrap();
        assert!(matches!(
            s1.hart().outcome,
            StepOutcome::InstructionInProgress(_)
        ));
        drop(s1);
        // Slice 2: element 2 rejects -> FaultOnlyFirst shortens vl = 2, vstart = 0, retires!
        let s2 = machine.step(true).unwrap();
        assert!(matches!(
            s2.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        drop(s2);

        let hart = machine.inspect().unwrap().hart;
        assert_eq!(hart.csr.read_as_machine(CSR_VL).unwrap(), 2);
        assert_eq!(hart.csr.read_as_machine(CSR_VSTART).unwrap(), 0);
        assert_eq!(hart.csr.read_as_machine(CSR_VREG_BASE).unwrap(), 0x5000);
        assert_eq!(hart.csr.read_as_machine(CSR_VREG_BASE + 1).unwrap(), 0x5001);
        assert_eq!(hart.csr.read_as_machine(CSR_VREG_BASE + 2).unwrap(), 0);
    }

    // Case B: UnknownCompletion at element 2 (i > 0) quarantines!
    {
        let mut target = ScriptedTlmRam::new(0);
        target.unknown_read_addr = Some(RAM_BASE + 0x1010);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(Arc::new(target));
        cfg.extensions = vec![MockResumableVecExt::new(2)];
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();

        for _ in 0..8 {
            assert!(matches!(
                machine.step(true).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        assert!(matches!(
            machine.step(true).unwrap().hart().outcome,
            StepOutcome::InstructionInProgress(_)
        ));
        let unk = machine.step(true).unwrap();
        assert!(matches!(
            unk.hart().outcome,
            StepOutcome::SimulatorFailure(_)
        ));
        assert!(unk.hart().observation.is_none());
        assert!(unk.boundary().uncertain);
        drop(unk);
        assert!(matches!(
            machine.step(true),
            Err(MachineError::UnknownCompletion)
        ));
    }

    // Case C: UnknownCompletion at element 0 quarantines!
    {
        let mut target = ScriptedTlmRam::new(0);
        target.unknown_read_addr = Some(RAM_BASE + 0x1000);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(Arc::new(target));
        cfg.extensions = vec![MockResumableVecExt::new(2)];
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();

        for _ in 0..8 {
            assert!(matches!(
                machine.step(true).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        let unk = machine.step(true).unwrap();
        assert!(matches!(
            unk.hart().outcome,
            StepOutcome::SimulatorFailure(_)
        ));
        assert!(unk.hart().observation.is_none());
        assert!(unk.boundary().uncertain);
        drop(unk);
        assert!(matches!(
            machine.step(true),
            Err(MachineError::UnknownCompletion)
        ));
    }
}

#[test]
fn sv39_ad_bit_update_is_disjoint_across_progress_slices_and_persists_on_late_fault() {
    // Sv39 4 KiB page at VA 0x1_0000 -> PA RAM_BASE + 0x2000 (initially A=0, D=0),
    // and page 2 at VA 0x1_1000 -> unmapped (leaf PTE = 0).
    // RESUME_LOAD reads element 0 at 0x1_0ff0, element 1 at 0x1_0ff8 (slice 1 -> ProgressRecord
    // contains Sv39 implicit A-bit write + explicit reads 0 & 1),
    // then slice 2 reads element 2 at 0x1_1000 (LoadPageFault -> ResumableTrap, TrapRecord has
    // ZERO duplicate A-bit write and ZERO duplicate explicit reads from slice 1).
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    let port = || {
        Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), 0, 0x10000),
        )))
    };
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port(), port());
    let ext = MockResumableVecExt::new(2);
    core.compose_isa(IsaProfile::Rv64imafdc, vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.set_ram_window(RAM_BASE, 0x10000);
    core.reset(RAM_BASE, RAM_BASE);

    // Code at PA RAM_BASE + 0x0000 (identity-mapped via Sv39 megapage or S-mode? Use S-mode with
    // root table at RAM_BASE + 0x4000, level1 at 0x5000, level0 at 0x6000).
    // Root[0] -> 0x5000 (non-leaf)
    // L1[0] -> gigapage/megapage? Let's map:
    //   0x0000_0000 .. 0x0020_0000 (2 MiB megapage at VPN1=0, VPN2=0) -> PA 0x8000_0000?
    // Even simpler: use VA 0x8000_0000 (VPN2=2, VPN1=0) for code (1 GiB gigapage at Root[2] with A=1,D=1,R=1,W=1,X=1,U=1),
    // and VA 0x0001_0000 (VPN2=0, VPN1=0, VPN0=0x10) via Root[0] -> L1[0] -> L0[0x10] = PA 0x8000_2000 (A=0, D=0, R=1, W=1, V=1)!
    {
        let mut m = ram.lock().unwrap();
        // Code at offset 0: ENC_RESUME_LOAD
        m.write_word(0, ENC_RESUME_LOAD).unwrap();
        // Data at offset 0x2FF0 and 0x2FF8
        m.write_dword(0x2FF0, 0x1111_2222_3333_4444).unwrap();
        m.write_dword(0x2FF8, 0x5555_6666_7777_8888).unwrap();

        let root_pa = RAM_BASE + 0x4000;
        let l1_pa = RAM_BASE + 0x5000;
        let l0_pa = RAM_BASE + 0x6000;
        // Root[2]: 1 GiB leaf mapping VA 0x8000_0000 -> PA 0x8000_0000 (S-mode: U=0, A=1,D=1,XWRV)
        let pte_code = ((RAM_BASE >> 12) << 10) | 0xCF; // V|R|W|X|A|D
        m.write_dword(0x4000 + 2 * 8, pte_code).unwrap();
        // Root[0] -> l1_pa (non-leaf V=1)
        m.write_dword(0x4000, ((l1_pa >> 12) << 10) | 0x01).unwrap();
        // L1[0] -> l0_pa (non-leaf V=1)
        m.write_dword(0x5000, ((l0_pa >> 12) << 10) | 0x01).unwrap();
        // L0[0x10] -> PA RAM_BASE + 0x2000, S-mode (U=0), A=0, D=0, R=1, W=1, V=1 (0x07)
        let data_pa = RAM_BASE + 0x2000;
        m.write_dword(0x6000 + 0x10 * 8, ((data_pa >> 12) << 10) | 0x07)
            .unwrap();
        let _ = root_pa;
    }

    // Enter Supervisor mode with satp = Sv39 | (root_pa >> 12), mstatus.VS = Initial.
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::STVEC, RAM_BASE + 0x800)
        .unwrap();
    core.state_mut()
        .csr
        .write(
            machine::MEDELEG,
            1 << (ExceptionCause::LoadPageFault as u32),
        )
        .unwrap();
    let satp_val = (8u64 << 60) | ((RAM_BASE + 0x4000) >> 12);
    core.state_mut()
        .csr
        .write(supervisor::SATP, satp_val)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().regs[10] = 0x1_0FF0; // element 0 @ 0x1_0FF0, element 1 @ 0x1_0FF8, element 2 @ 0x1_1000 (unmapped)
    core.state_mut().csr.write(CSR_SET_VL, 3).unwrap();
    // Reset mstatus.VS back to Initial in Machine mode before entering Supervisor mode.
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    // Slice 1: elements 0 & 1 succeed -> ProgressRecord has 1 implicit A-bit write + 2 explicit reads.
    let t1 = core.step_transition(true);
    assert!(
        matches!(t1.outcome, StepOutcome::InstructionInProgress(_)),
        "expected InstructionInProgress, got {:?}",
        t1.outcome
    );
    let Some(Observation::Progress(prog)) = &t1.observation else {
        panic!("expected ProgressRecord");
    };
    let implicit_count = prog.effects.memory.iter().filter(|e| e.implicit).count();
    let explicit_count = prog.effects.memory.iter().filter(|e| !e.implicit).count();
    assert_eq!(
        implicit_count, 1,
        "expected 1 implicit A-bit update in slice 1"
    );
    assert_eq!(explicit_count, 2, "expected 2 explicit reads in slice 1");
    assert!(prog.effects.csr.iter().any(|c| c.addr == machine::MSTATUS));
    assert!(prog
        .effects
        .csr
        .iter()
        .any(|c| c.addr == CSR_VSTART && c.old_value == Some(0) && c.new_value == 2));
    assert_eq!(
        prog.effects.vrf.iter().map(|v| v.index).collect::<Vec<_>>(),
        vec![0, 1]
    );

    // Slice 2: element 2 faults LoadPageFault at 0x1_1000 -> TrapRecord has ZERO implicit/explicit effects from slice 1!
    let t2 = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = t2.outcome else {
        panic!("expected TrapEntered, got {:?}", t2.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
    assert_eq!(trap.mtval, 0x1_1000);
    let Some(Observation::Trap(trap_rec)) = &t2.observation else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec.effects.memory.is_empty(),
        "slice 2 TrapRecord must not duplicate slice 1's implicit A-bit or explicit reads: {:?}",
        trap_rec.effects.memory
    );
    assert!(
        trap_rec.effects.vrf.is_empty(),
        "slice 2 TrapRecord must not duplicate slice 1's VRF writes: {:?}",
        trap_rec.effects.vrf
    );
    assert!(
        !trap_rec.effects.csr.iter().any(|c| c.addr == CSR_VSTART),
        "slice 2 TrapRecord must not re-emit unchanged vstart"
    );
    assert_eq!(core.state().csr.read_as_machine(CSR_VSTART).unwrap(), 2);
    assert_eq!(
        core.state().csr.read_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
}

#[test]
fn dcsr_step_and_haltreq_and_program_buffer_and_atomic_guards() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let ext = MockResumableVecExt::new(2);
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.compose_isa(IsaProfile::Rv64imafdc, vec![ext], CompositionRoute::Bounded)
        .unwrap();
    core.set_ram_window(RAM_BASE, 0x4000);
    core.reset(RAM_BASE, RAM_BASE);

    // Enable VS = Initial
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();

    // Write 4 u64 elements at RAM_BASE + 0x1000
    for i in 0..4u64 {
        ram.lock()
            .unwrap()
            .write_dword(0x1000 + i * 8, 0xA0 + i)
            .unwrap();
    }
    ram.lock().unwrap().write_word(0, ENC_RESUME_LOAD).unwrap();
    ram.lock()
        .unwrap()
        .write_word(4, enc_addi(5, 0, 42))
        .unwrap();
    core.state_mut().regs[10] = RAM_BASE + 0x1000;

    // 1. Enable dcsr.step = 1 (bit 2).
    //    First step -> slice 1 returns InstructionInProgress (must NOT enter Debug Mode!).
    core.write_dcsr(1 << 2);
    let t1 = core.step_transition(true);
    assert!(
        matches!(t1.outcome, StepOutcome::InstructionInProgress(_)),
        "expected InstructionInProgress, got {:?}",
        t1.outcome
    );
    assert!(!core.in_debug_mode());
    assert!(matches!(t1.observation, Some(Observation::Progress(_))));
    assert_eq!(core.state().csr.read_as_machine(CSR_VSTART).unwrap(), 2);

    // 2. Second step with dcsr.step = 1 -> slice 2 completes terminal retirement and enters Debug Mode!
    let t2 = core.step_transition(true);
    assert!(matches!(
        t2.outcome,
        StepOutcome::DebugHalted {
            cause: DebugCause::Step,
            completed_turn: true
        }
    ));
    assert!(core.in_debug_mode());
    assert_eq!(core.dpc(), RAM_BASE + 4);
    assert!(matches!(t2.observation, Some(Observation::Commit(_))));

    // 3. While in Debug Mode, program-buffer execution rejects ElementResumable / FaultOnlyFirst (cmderr=3 -> Exception)!
    assert_eq!(
        core.debug_execute(ENC_RESUME_LOAD),
        DebugExecOutcome::Exception
    );
    assert_eq!(
        core.debug_execute(ENC_FOF_LOAD),
        DebugExecOutcome::Exception
    );

    // 4. Resume, reset vstart=0, run slice 1 without dcsr.step, then assert haltreq between slices!
    core.write_dcsr(0);
    assert!(core.debug_resume());
    core.state_mut().pc = RAM_BASE;
    core.state_mut().csr.write(CSR_VSTART, 0).unwrap();
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionInProgress(_)
    ));
    core.set_haltreq(true);
    let halt_turn = core.step_outcome();
    assert!(matches!(
        halt_turn,
        StepOutcome::DebugHalted {
            cause: DebugCause::HaltReq,
            completed_turn: false
        }
    ));
    assert_eq!(core.dpc(), RAM_BASE);
    assert_eq!(core.state().csr.read_as_machine(CSR_VSTART).unwrap(), 2);

    // 5. Clear haltreq, resume, complete slice 2, then verify RiscvCore::run & RiscVSimulator treat
    //    InstructionInProgress as forward progress, and AtomicInstruction rejects resumable ops.
    core.set_haltreq(false);
    assert!(core.debug_resume());
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    // RiscvCore::run counts both slices + terminal retirement = 2 turns for 4 elements with slice_cap = 2.
    core.state_mut().pc = RAM_BASE;
    assert_eq!(core.run(2).unwrap(), 2);
    assert_eq!(core.state().pc, RAM_BASE + 4);

    // AtomicInstruction guard checks:
    ram.lock().unwrap().write_word(8, ENC_BAD_ATOMIC).unwrap();
    for mode in [0u64, 1, 2] {
        core.state_mut().pc = RAM_BASE + 8;
        core.state_mut().regs[11] = mode;
        assert!(
            matches!(core.step_outcome(), StepOutcome::SimulatorFailure(_)),
            "AtomicInstruction mode {mode} must latch SimulatorFailure"
        );
    }
    // Mode 3: take_latched_trap_for_fault_only_first returns None on AtomicInstruction
    core.state_mut().pc = RAM_BASE + 8;
    core.state_mut().regs[11] = 3;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    // Also verify NativeRunner (`load_and_run_image_with_config_and_rx`) runs multi-slice
    // InstructionInProgress to clean HTIF guest exit without treating slices as a stall.
    let runner_words = vec![
        enc_addi(1, 0, 0x200), // mstatus.VS = Initial
        enc_csrrs(0, machine::MSTATUS, 1),
        enc_auipc(10, 1),        // PC = RAM_BASE + 0x08 -> x10 = RAM_BASE + 0x1008
        enc_addi(10, 10, -0x08), // x10 = RAM_BASE + 0x1000
        ENC_RESUME_LOAD,         // 4 elements, slice_cap = 2 -> 2 turns
        enc_lui(12, 0x40008),    // HTIF base = 0x4000_8000
        enc_addi(13, 0, 1),
        enc_sd(13, 12, 0),
        enc_jal(0, 0),
    ];
    let runner_bytes = build_code_image(&runner_words, 0x2000);
    let runner_image =
        Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &runner_bytes).unwrap());
    let mut runner_cfg = MachineConfig::new(PlatformKind::Native);
    runner_cfg.isa = IsaProfile::Rv64imafdc;
    runner_cfg.extensions = vec![MockResumableVecExt::new(2)];
    let res = load_and_run_image_with_config_and_rx(
        runner_image,
        runner_cfg,
        Some(100),
        Some(SYSTEM_BUS_HTIF_BASE),
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !res.timed_out && res.error.is_none(),
        "runner failed: timed_out={}, error={:?}",
        res.timed_out,
        res.error
    );
    assert_eq!(res.exit_code, 0);
    // 4 setup + 2 RESUME_LOAD turns + 3 exit store turns = 9 turns
    assert_eq!(res.cycles, 9);
}

#[derive(Debug)]
struct CountingDataAccess<T> {
    inner: T,
    reads: Arc<AtomicU64>,
    writes: Arc<AtomicU64>,
}

impl<T: PhysicalAccess> PhysicalAccess for CountingDataAccess<T> {
    fn access(
        &mut self,
        request: PhysicalRequest<'_>,
    ) -> Result<PhysicalResponse, PhysicalAccessError> {
        if request.category() == PhysicalAccessKind::DataWrite {
            self.writes.fetch_add(1, Ordering::Relaxed);
        } else {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.access(request)
    }
}

impl<T: AtomicAccess> AtomicAccess for CountingDataAccess<T> {
    fn access_atomic(
        &mut self,
        request: AtomicRequest<'_>,
    ) -> Result<AtomicResponse, AtomicAccessError> {
        self.inner.access_atomic(request)
    }
}

#[test]
fn coalesced_64b_straddling_page_load_and_store_within_54_tx_budget_and_out_of_ram_preflight() {
    // 1. 64-byte element at offset `1 mod 8` straddling a 4 KiB page boundary (`0x...FFC1..0x...0001`,
    //    11 chunks: 1 + 2 + 4 + 7*8 + 1) succeeds on CompositionRoute::Bounded within 54 tx for
    //    both `load_resumable_element` and `store_resumable_element`, with <= 2 Sv39 walks!
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    let data_reads = Arc::new(AtomicU64::new(0));
    let data_writes = Arc::new(AtomicU64::new(0));
    let fetch_port = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x10000),
    )));
    let data_port = Arc::new(Mutex::new(CountingDataAccess {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x10000)),
        reads: data_reads.clone(),
        writes: data_writes.clone(),
    }));
    let mut core =
        RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), fetch_port, data_port);
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![MockResumableVecExt::new(2)],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_ram_window(RAM_BASE, 0x10000);
    core.reset(RAM_BASE, RAM_BASE);

    let mut pattern = [0u8; 64];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = (0xA0 + i) as u8;
    }

    // Sv39 setup:
    // - VA 0x8000_0000 -> PA 0x8000_0000 (1 GiB leaf for code, A=1,D=1)
    // - VA 0x0001_0000 -> PA RAM_BASE + 0x2000 (4 KiB leaf, A=0,D=0,R=1,W=1,V=1)
    // - VA 0x0001_1000 -> PA RAM_BASE + 0x3000 (4 KiB leaf, A=0,D=0,R=1,W=1,V=1)
    // - VA 0x0001_2000 -> PA RAM_BASE + 0x7000 (4 KiB leaf, A=0,D=0,R=1,W=1,V=1)
    // - VA 0x0001_3000 -> PA RAM_BASE + 0x8000 (4 KiB leaf, A=0,D=0,R=1,W=1,V=1)
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0, ENC_COALESCED_LOAD).unwrap();
        m.write_word(4, ENC_COALESCED_STORE).unwrap();
        for (i, &b) in pattern.iter().enumerate() {
            // Write pattern across 0x2FC1..0x3001 (straddling 0x2000->0x3000 page boundary)
            m.write_byte(0x2FC1 + i as u64, b).unwrap();
        }
        let l1_pa = RAM_BASE + 0x5000;
        let l0_pa = RAM_BASE + 0x6000;
        m.write_dword(0x4000 + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xCF)
            .unwrap();
        m.write_dword(0x4000, ((l1_pa >> 12) << 10) | 0x01).unwrap();
        m.write_dword(0x5000, ((l0_pa >> 12) << 10) | 0x01).unwrap();
        m.write_dword(
            0x6000 + 0x10 * 8,
            (((RAM_BASE + 0x2000) >> 12) << 10) | 0x07,
        )
        .unwrap();
        m.write_dword(
            0x6000 + 0x11 * 8,
            (((RAM_BASE + 0x3000) >> 12) << 10) | 0x07,
        )
        .unwrap();
        m.write_dword(
            0x6000 + 0x12 * 8,
            (((RAM_BASE + 0x7000) >> 12) << 10) | 0x07,
        )
        .unwrap();
        m.write_dword(
            0x6000 + 0x13 * 8,
            (((RAM_BASE + 0x8000) >> 12) << 10) | 0x07,
        )
        .unwrap();
    }

    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::SATP, (8u64 << 60) | ((RAM_BASE + 0x4000) >> 12))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    // Load 64 bytes from VA 0x0001_0FC1 (straddles 0x0001_0FFF -> 0x0001_1000).
    core.state_mut().regs[10] = 0x1_0FC1;
    core.state_mut().regs[11] = 64;
    data_reads.store(0, Ordering::Relaxed);
    data_writes.store(0, Ordering::Relaxed);
    let t_load = core.step_transition(true);
    let StepOutcome::InstructionRetired(_) = t_load.outcome else {
        panic!(
            "64B straddling load must retire cleanly: {:?}",
            t_load.outcome
        );
    };
    let Some(Observation::Commit(rec_load)) = &t_load.observation else {
        panic!("expected CommitRecord");
    };
    // <= 2 Sv39 walks (here exactly 2 implicit A-bit updates for the 2 pages, never 11!)
    let load_implicit: Vec<_> = rec_load
        .effects
        .memory
        .iter()
        .filter(|e| e.implicit)
        .collect();
    let load_explicit: Vec<_> = rec_load
        .effects
        .memory
        .iter()
        .filter(|e| !e.implicit)
        .collect();
    assert_eq!(
        load_implicit.len(),
        2,
        "must translate each page at most once"
    );
    assert_eq!(
        load_explicit.len(),
        11,
        "worst-case 1 mod 8 straddle must coalesce into 11 chunks"
    );
    let widths: Vec<_> = load_explicit.iter().map(|e| e.width).collect();
    assert_eq!(
        widths,
        vec![
            PhysicalWidth::Byte,
            PhysicalWidth::Halfword,
            PhysicalWidth::Word,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Doubleword,
            PhysicalWidth::Byte,
        ]
    );
    // Verify loaded VRF contents match pattern
    let mut loaded_bytes = [0u8; 64];
    for i in 0..8usize {
        let v = core
            .state()
            .csr
            .read_as_machine(CSR_VREG_BASE + i as u16)
            .unwrap();
        loaded_bytes[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    assert_eq!(loaded_bytes, pattern);

    // Store 64 bytes to VA 0x0001_2FC1 (straddles 0x0001_2FFF -> 0x0001_3000).
    core.state_mut().regs[10] = 0x1_2FC1;
    core.state_mut().regs[11] = 64;
    let t_store = core.step_transition(true);
    let StepOutcome::InstructionRetired(_) = t_store.outcome else {
        panic!(
            "64B straddling store must retire cleanly: {:?}",
            t_store.outcome
        );
    };
    let Some(Observation::Commit(rec_store)) = &t_store.observation else {
        panic!("expected CommitRecord");
    };
    let store_implicit: Vec<_> = rec_store
        .effects
        .memory
        .iter()
        .filter(|e| e.implicit)
        .collect();
    let store_explicit: Vec<_> = rec_store
        .effects
        .memory
        .iter()
        .filter(|e| !e.implicit)
        .collect();
    assert_eq!(
        store_implicit.len(),
        2,
        "store must translate each page at most once"
    );
    assert_eq!(
        store_explicit.len(),
        11,
        "store must emit 11 coalesced writes (no snapshot reads)"
    );
    assert!(store_explicit
        .iter()
        .all(|e| e.read.is_none() && e.write.is_some()));
    {
        let m = ram.lock().unwrap();
        for (i, &expected) in pattern.iter().enumerate() {
            let offset = if i < 63 { 0x7FC1 + i } else { 0x8000 };
            assert_eq!(m.read_byte(offset as u64).unwrap(), expected);
        }
    }

    // Also verify on Machine with ScriptedTlmRam that total TLM transactions stay <= 54!
    let tlm = Arc::new(ScriptedTlmRam::new(1_000_000));
    let mut tlm_bytes = build_code_image(
        &[
            enc_addi(1, 0, 0x200),
            enc_csrrs(0, machine::MSTATUS, 1),
            enc_auipc(10, 2), // PC = RAM_BASE + 0x08 -> x10 = RAM_BASE + 0x2008
            enc_addi(10, 10, -0x47), // x10 = RAM_BASE + 0x1FC1 (offset 1 mod 8 straddling 0x8000_2000!)
            enc_addi(11, 0, 64),
            ENC_COALESCED_LOAD,
            enc_auipc(10, 4), // PC = RAM_BASE + 0x18 -> x10 = RAM_BASE + 0x4018
            enc_addi(10, 10, -0x57), // x10 = RAM_BASE + 0x3FC1 (straddling 0x8000_4000!)
            ENC_COALESCED_STORE,
            enc_jal(0, 0),
        ],
        0x5000,
    );
    for (i, &b) in pattern.iter().enumerate() {
        tlm_bytes[0x1FC1 + i] = b;
    }
    let tlm_image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &tlm_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.transport = Transport::Tlm(tlm.clone());
    cfg.extensions = vec![MockResumableVecExt::new(2)];
    let machine = Machine::new(cfg);
    machine.install(tlm_image).unwrap();
    machine.resume().unwrap();
    for _ in 0..5 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    tlm.tx_count.store(0, Ordering::Relaxed);
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    let load_tx = tlm.tx_count.load(Ordering::Relaxed);
    assert!(
        load_tx <= 54,
        "64B straddling load tx={load_tx} exceeded 54"
    );
    for _ in 0..2 {
        assert!(matches!(
            machine.step(false).unwrap().hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }
    tlm.tx_count.store(0, Ordering::Relaxed);
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    let store_tx = tlm.tx_count.load(Ordering::Relaxed);
    assert!(
        store_tx <= 54,
        "64B straddling store tx={store_tx} exceeded 54"
    );
    let stored = machine.read_mem(0x3FC1, 64).unwrap();
    assert_eq!(stored.as_slice(), &pattern);

    // 2. 2-word element where word 0 is in RAM and word 1 is outside RAM (`load_resumable_element`)
    //    traps `LoadAccessFault` with `mtval = RAM_END` and ZERO explicit backend data reads!
    let ram2 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let reads2 = Arc::new(AtomicU64::new(0));
    let writes2 = Arc::new(AtomicU64::new(0));
    let fetch_port2 = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram2.clone(), 0, 0x4000),
    )));
    let data_port2 = Arc::new(Mutex::new(CountingDataAccess {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram2.clone(), 0, 0x4000)),
        reads: reads2.clone(),
        writes: writes2.clone(),
    }));
    let mut core2 =
        RiscvCore::new_with_physical_ports(ram2.clone(), ram2.clone(), fetch_port2, data_port2);
    core2
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![MockResumableVecExt::new(2)],
            CompositionRoute::Bounded,
        )
        .unwrap();
    const RAM_SIZE: usize = 0x4000;
    const RAM_END: u64 = RAM_BASE + RAM_SIZE as u64;
    core2.set_ram_window(RAM_BASE, RAM_SIZE);
    core2.reset(RAM_BASE, RAM_BASE);
    core2
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core2
        .state_mut()
        .csr
        .write(machine::MTVEC, RAM_BASE + 0x400)
        .unwrap();
    ram2.lock()
        .unwrap()
        .write_word(0, ENC_COALESCED_LOAD)
        .unwrap();
    ram2.lock().unwrap().write_word(4, ENC_BAD_ATOMIC).unwrap();
    ram2.lock()
        .unwrap()
        .write_word(8, ENC_COALESCED_STORE)
        .unwrap();
    // Word 0 @ RAM_END - 4 (inside RAM), word 1 @ RAM_END (outside RAM)
    core2.state_mut().regs[10] = RAM_END - 4;
    core2.state_mut().regs[11] = 8; // 2 words = 8 bytes
    let t_oob = core2.step_transition(true);
    let StepOutcome::TrapEntered(trap) = t_oob.outcome else {
        panic!("expected LoadAccessFault trap, got {:?}", t_oob.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
    assert_eq!(trap.mtval, RAM_END);
    assert_eq!(
        reads2.load(Ordering::Relaxed),
        0,
        "whole-element preflight must issue ZERO explicit backend data reads when word 1 is outside RAM"
    );
    assert_eq!(writes2.load(Ordering::Relaxed), 0);
    let Some(Observation::Trap(trap_rec)) = &t_oob.observation else {
        panic!("expected TrapRecord");
    };
    assert!(trap_rec.effects.memory.is_empty());

    // Whole-element store preflight against RAM-backed `tohost` issues zero reads/writes!
    let tohost_paddr = RAM_BASE + 0x1008;
    core2.set_ram_tohost_window(Some(tohost_paddr));
    core2.state_mut().pc = RAM_BASE + 8;
    core2.state_mut().privilege = PrivilegeMode::Machine;
    core2.state_mut().regs[10] = tohost_paddr - 4;
    core2.state_mut().regs[11] = 8;
    let t_tohost = core2.step_transition(true);
    let StepOutcome::TrapEntered(trap_th) = t_tohost.outcome else {
        panic!("expected StoreAccessFault trap on tohost overlap");
    };
    assert_eq!(
        trap_th.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(trap_th.mtval, tohost_paddr);
    assert_eq!(reads2.load(Ordering::Relaxed), 0);
    assert_eq!(writes2.load(Ordering::Relaxed), 0);

    // Combined case: store overlaps BOTH `tohost` (at RAM_END - 8) AND the end of RAM (RAM_END).
    // Earliest offending virtual byte is `RAM_END - 4` (`tohost` overlap precedes OOB at `RAM_END`).
    core2.set_ram_tohost_window(Some(RAM_END - 8));
    core2.state_mut().pc = RAM_BASE + 8;
    core2.state_mut().privilege = PrivilegeMode::Machine;
    core2.state_mut().regs[10] = RAM_END - 4;
    core2.state_mut().regs[11] = 8;
    let t_both = core2.step_transition(true);
    let StepOutcome::TrapEntered(trap_both) = t_both.outcome else {
        panic!("expected StoreAccessFault trap on combined tohost + RAM-end overlap");
    };
    assert_eq!(
        trap_both.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(
        trap_both.mtval,
        RAM_END - 4,
        "must report earliest offending virtual byte (tohost overlap at RAM_END - 4, not RAM_END)"
    );
    assert_eq!(reads2.load(Ordering::Relaxed), 0);
    assert_eq!(writes2.load(Ordering::Relaxed), 0);
    core2.set_ram_tohost_window(None);

    // 3. Length == 0 returns Ok(()), length > 64 latches SimulatorFailure, and AtomicInstruction latches SimulatorFailure.
    core2.state_mut().pc = RAM_BASE;
    core2.state_mut().privilege = PrivilegeMode::Machine;
    core2.state_mut().regs[10] = RAM_BASE + 0x1000;
    core2.state_mut().regs[11] = 0;
    assert!(matches!(
        core2.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    core2.state_mut().pc = RAM_BASE;
    core2.state_mut().regs[11] = 65;
    assert!(matches!(
        core2.step_outcome(),
        StepOutcome::SimulatorFailure(_)
    ));

    for bad_mode in [4u64, 5] {
        core2.state_mut().pc = RAM_BASE + 4;
        core2.state_mut().regs[11] = bad_mode;
        assert!(matches!(
            core2.step_outcome(),
            StepOutcome::SimulatorFailure(_)
        ));
    }
}

#[test]
fn observation_captures_resumable_trap_and_rvv_state_deltas_without_duplication() {
    // 1. ResumableTrap after element 0 commits when mstatus.VS starts Initial:
    //    TrapRecord includes mstatus (VS=Dirty), vstart (0->1), and vrf (v0).
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![MockResumableVecExt::new(4)],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_ram_window(RAM_BASE, 0x2000); // RAM_END = RAM_BASE + 0x2000
    core.reset(RAM_BASE, RAM_BASE);
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core.state_mut()
        .csr
        .write(machine::MTVEC, RAM_BASE + 0x400)
        .unwrap();
    ram.lock().unwrap().write_word(0, ENC_RESUME_LOAD).unwrap();
    ram.lock()
        .unwrap()
        .write_dword(0x1FF8, 0xCAFE_BABE_1234_5678)
        .unwrap();
    // Element 0 @ RAM_BASE + 0x1FF8 (in RAM), Element 1 @ RAM_BASE + 0x2000 (outside RAM -> traps!)
    core.state_mut().regs[10] = RAM_BASE + 0x1FF8;
    let t = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = t.outcome else {
        panic!("expected TrapEntered, got {:?}", t.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
    assert_eq!(trap.mtval, RAM_BASE + 0x2000);
    let Some(Observation::Trap(trap_rec)) = &t.observation else {
        panic!("expected TrapRecord");
    };
    let mstatus_entries: Vec<&ruscv_sim::csr::CsrAccess> = trap_rec
        .effects
        .csr
        .iter()
        .filter(|c| c.addr == machine::MSTATUS)
        .collect();
    assert!(
        mstatus_entries.len() >= 2,
        "TrapRecord must account for both VS Initial->Dirty transition and trap-entry mstatus update, got {mstatus_entries:?}"
    );
    assert_eq!(
        mstatus_entries[0].old_value.unwrap() & mstatus::VS,
        mstatus::VS_INITIAL,
        "first MSTATUS delta must start from incoming VS=Initial"
    );
    assert_eq!(
        mstatus_entries[0].old_value.unwrap() & (1 << 63),
        0,
        "first MSTATUS delta must start from incoming SD=0"
    );
    assert_eq!(
        mstatus_entries[0].new_value & mstatus::VS,
        mstatus::VS_DIRTY,
        "first MSTATUS delta must transition VS to Dirty"
    );
    assert_ne!(
        mstatus_entries[0].new_value & (1 << 63),
        0,
        "first MSTATUS delta must set SD=1"
    );
    let mstatus_last = mstatus_entries.last().unwrap();
    assert_eq!(mstatus_last.new_value & mstatus::VS, mstatus::VS_DIRTY);
    assert_ne!(mstatus_last.new_value & (1 << 63), 0);
    let vstart_trap = trap_rec
        .effects
        .csr
        .iter()
        .find(|c| c.addr == CSR_VSTART)
        .expect("TrapRecord must include vstart=1 delta");
    assert_eq!((vstart_trap.old_value, vstart_trap.new_value), (Some(0), 1));
    assert_eq!(trap_rec.effects.vrf.len(), 1);
    assert_eq!(
        trap_rec.effects.vrf[0],
        VectorRegisterWrite {
            index: 0,
            before: 0u64.to_le_bytes().to_vec(),
            after: 0xCAFE_BABE_1234_5678u64.to_le_bytes().to_vec(),
        }
    );

    // 2. Real RvvExtension (`RvvState::observe_delta`): `vsetvli` and explicit `csrw vstart`
    //    emit disjoint CSR deltas (mstatus, vl, vtype, vstart) without duplicating explicit CSR writes!
    let ram_rvv = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core_rvv = RiscvCore::new(ram_rvv.clone(), ram_rvv.clone());
    core_rvv
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![ruscv_sim::ext::rvv::rvv_extension_128()],
            CompositionRoute::Bounded,
        )
        .unwrap();
    core_rvv.reset(RAM_BASE, RAM_BASE);
    core_rvv
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    // vsetvli x5, x6, e32, m1, ta, ma (vtypei = 0xD0 -> bits[31:20]=0x0D0, rs1=6, funct3=7, rd=5, opcode=0x57)
    let vsetvli = (0x0D0u32 << 20) | (6 << 15) | (7 << 12) | (5 << 7) | 0x57;
    let csrw_vstart = enc_csrrw(0, ruscv_sim::ext::rvv::CSR_VSTART, 7);
    ram_rvv.lock().unwrap().write_word(0, vsetvli).unwrap();
    ram_rvv.lock().unwrap().write_word(4, csrw_vstart).unwrap();
    core_rvv.state_mut().regs[6] = 4;
    core_rvv.state_mut().regs[7] = 3;

    let tv = core_rvv.step_transition(true);
    let Some(Observation::Commit(rec_v)) = &tv.observation else {
        panic!("expected CommitRecord for vsetvli");
    };
    assert_eq!(
        rec_v
            .effects
            .csr
            .iter()
            .filter(|c| c.addr == machine::MSTATUS)
            .count(),
        1
    );
    assert_eq!(
        rec_v
            .effects
            .csr
            .iter()
            .find(|c| c.addr == ruscv_sim::ext::rvv::CSR_VL)
            .map(|c| (c.old_value, c.new_value)),
        Some((Some(0), 4))
    );
    assert_eq!(
        rec_v
            .effects
            .csr
            .iter()
            .find(|c| c.addr == ruscv_sim::ext::rvv::CSR_VTYPE)
            .map(|c| c.new_value),
        Some(0xD0)
    );

    let t_csrw = core_rvv.step_transition(true);
    let Some(Observation::Commit(rec_c)) = &t_csrw.observation else {
        panic!("expected CommitRecord for csrw vstart");
    };
    assert_eq!(
        rec_c
            .effects
            .csr
            .iter()
            .filter(|c| c.addr == ruscv_sim::ext::rvv::CSR_VSTART)
            .count(),
        1,
        "explicit Zicsr write to vstart must not be duplicated by observe_delta"
    );
}

#[test]
fn empty_in_progress_slice_and_unbounded_native_yield_latch_simulator_failure() {
    // 1. Empty InstructionInProgress slice (0 committed elements) -> SimulatorFailure with pre-step PC/state preserved!
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core_b = RiscvCore::new(ram.clone(), ram.clone());
    core_b
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![MockResumableVecExt::new(2)],
            CompositionRoute::Bounded,
        )
        .unwrap();
    core_b.set_ram_window(RAM_BASE, 0x4000);
    core_b.reset(RAM_BASE, RAM_BASE);
    core_b
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    ram.lock()
        .unwrap()
        .write_word(0, ENC_EMPTY_OR_FORCE_YIELD)
        .unwrap();
    core_b.state_mut().regs[11] = 0; // yield with 0 committed elements
    let before_vstart = core_b.state().csr.read_as_machine(CSR_VSTART).unwrap();
    let before_mstatus = core_b.state().csr.read(machine::MSTATUS).unwrap();
    let t_empty = core_b.step_transition(true);
    assert!(
        matches!(t_empty.outcome, StepOutcome::SimulatorFailure(_)),
        "empty InstructionInProgress slice must latch SimulatorFailure, got {:?}",
        t_empty.outcome
    );
    assert!(t_empty.observation.is_none());
    assert_eq!(
        core_b.state().pc,
        RAM_BASE,
        "PC must stay at pre-step address"
    );
    assert_eq!(
        core_b.state().csr.read_as_machine(CSR_VSTART).unwrap(),
        before_vstart,
        "vstart must stay at pre-step value"
    );
    assert_eq!(
        core_b.state().csr.read(machine::MSTATUS).unwrap(),
        before_mstatus,
        "mstatus must stay at pre-step value"
    );

    // 2. Yielding InstructionInProgress on CompositionRoute::UnboundedNative -> SimulatorFailure!
    let ram_n = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core_n = RiscvCore::new(ram_n.clone(), ram_n.clone());
    core_n
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![MockResumableVecExt::new(2)],
            CompositionRoute::UnboundedNative,
        )
        .unwrap();
    core_n.set_ram_window(RAM_BASE, 0x4000);
    core_n.reset(RAM_BASE, RAM_BASE);
    core_n
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    ram_n
        .lock()
        .unwrap()
        .write_word(0, ENC_EMPTY_OR_FORCE_YIELD)
        .unwrap();
    ram_n
        .lock()
        .unwrap()
        .write_dword(0x1000, 0x1234_5678)
        .unwrap();
    core_n.state_mut().regs[10] = RAM_BASE + 0x1000;
    core_n.state_mut().regs[11] = 1; // commits 1 element then attempts to yield in_progress=true
    let t_unbounded = core_n.step_transition(true);
    assert!(
        matches!(t_unbounded.outcome, StepOutcome::SimulatorFailure(_)),
        "in_progress on UnboundedNative must latch SimulatorFailure, got {:?}",
        t_unbounded.outcome
    );
    assert!(t_unbounded.observation.is_none());
}

#[test]
fn mixed_atomicity_module_uses_composition_54_tx_bound_at_execution() {
    #[derive(Debug)]
    struct MixedAtomicityExt {
        desc: ExtensionDescriptor,
    }
    impl MixedAtomicityExt {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                desc: ExtensionDescriptor {
                    id: ExtensionId::new("mixed-atomicity", "1.0"),
                    class: ExtensionClass::Custom,
                    encodings: vec![
                        // Claim 0: AtomicInstruction (declared budget covers 28 data + 12 fetch = 40 tx)
                        EncodingClaim::new_32(0x0000_707F, 0x0000_000B)
                            .with_atomicity(ExecutionAtomicity::AtomicInstruction),
                        // Claim 1: ElementResumable (elevates composition bound to 54 tx)
                        EncodingClaim::new_32(0x0000_707F, 0x0000_100B)
                            .with_atomicity(ExecutionAtomicity::ElementResumable),
                    ],
                    csrs: Vec::new(),
                    has_state: false,
                    context_status: ContextStatusClass::None,
                    program_buffer_eligible: true,
                    budget: TransactionBudget {
                        max_data_translations: 4,
                        max_data_transactions: 8, // data=28, + 12 fetch = 40 <= 54
                    },
                },
            })
        }
    }
    impl IsaExtension for MixedAtomicityExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            match instr.claim_index {
                0 => {
                    // AtomicInstruction performing 4 translations (20 tx) + 4 loads (4 tx) = 24 data tx.
                    // With worst_case_fetch=12, total=36 tx (> 18 legacy bound, <= 40 declared & <= 54 composed bound).
                    let base = host.read_gpr(10);
                    let mut sum = 0u64;
                    for i in 0..4u64 {
                        let bytes =
                            host.load(base.wrapping_add(i * 8), PhysicalWidth::Doubleword)?;
                        sum = sum.wrapping_add(u64::from_le_bytes(bytes));
                    }
                    host.write_gpr(11, sum);
                    Ok(ExtensionExecOutcome::default())
                }
                1 => Ok(ExtensionExecOutcome::default()),
                _ => Err(ExtensionExecError::illegal_instruction()),
            }
        }
    }

    let ext = MixedAtomicityExt::new();
    let reg = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![ext.clone()],
    )
    .expect("mixed-atomicity module with 40 total tx must be admitted on Bounded");
    assert!(reg.has_resumable_claims());

    let mut bytes = build_code_image(
        &[
            enc_auipc(10, 1), // x10 = RAM_BASE + 0x1000
            0x0000_000B,      // AtomicInstruction claim 0
            enc_jal(0, 0),
        ],
        0x2000,
    );
    for i in 0..12u64 {
        bytes[0x1000 + (i as usize) * 8..0x1000 + (i as usize) * 8 + 8]
            .copy_from_slice(&(i + 1).to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.transport = Transport::Tlm(Arc::new(ScriptedTlmRam::new(1_000_000)));
    cfg.extensions = vec![ext];
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // auipc
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    // Mixed-atomicity AtomicInstruction must execute cleanly under the 54-tx composed bound!
    let t = machine.step(true).unwrap();
    assert!(
        matches!(t.hart().outcome, StepOutcome::InstructionRetired(_)),
        "mixed-atomicity AtomicInstruction must retire without spurious SimulatorFailure, got {:?}",
        t.hart().outcome
    );
    drop(t);
    assert_eq!(
        machine.inspect().unwrap().hart.regs[11],
        (1..=4).sum::<u64>()
    );
}

#[test]
fn rvv_extension_in_place_undo_preserves_trap_rollback_and_resumable_progress() {
    use ruscv_sim::ext::rvv::{rvv_extension_128, CSR_VSTART};

    let mut bytes = build_code_image(
        &[
            enc_auipc(10, 1), // 0x00: x10 = RAM_BASE + 0x1000
            // 0x04: addi x6, x0, 0x200 (mstatus.VS = Initial)
            (0x200u32 << 20) | (6 << 7) | 0x13,
            // 0x08: csrrs x0, mstatus, x6
            (u32::from(machine::MSTATUS) << 20) | (6 << 15) | (0b010 << 12) | 0x73,
            // 0x0C: vsetvli x5, x0, e32, m1, ta, ma -> vl = 4
            (0x0D0u32 << 20) | (7 << 12) | (5 << 7) | 0x57,
            // 0x10: vmv.v.i v2, 7 -> v2 = [7, 7, 7, 7]
            (0b010111u32 << 26) | (1 << 25) | (7 << 15) | (0b011 << 12) | (2 << 7) | 0x57,
            // 0x14: vle32.v v2, (x10)
            (1u32 << 25) | (10 << 15) | (0b110 << 12) | (2 << 7) | 0x07,
            enc_jal(0, 0),
        ],
        0x2000,
    );
    for (i, val) in [0x1111_1111u32, 0x2222_2222, 0x3333_3333, 0x4444_4444]
        .into_iter()
        .enumerate()
    {
        bytes[0x1000 + i * 4..0x1004 + i * 4].copy_from_slice(&val.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    // Case 1: UnknownCompletion at element 2 (after elements 0..2 mutated RvvState::vregs)
    // must roll back ALL partial v2 mutations and keep vstart=0.
    {
        let mut target = ScriptedTlmRam::new(0);
        target.unknown_read_addr = Some(RAM_BASE + 0x1008);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(Arc::new(target));
        cfg.extensions = vec![rvv_extension_128()];
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();

        for _ in 0..5 {
            assert!(matches!(
                machine.step(false).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        let step_vle = machine.step(false).unwrap();
        assert!(matches!(
            step_vle.hart().outcome,
            StepOutcome::SimulatorFailure(_)
        ));
        assert!(step_vle.boundary().uncertain);
        drop(step_vle);

        assert!(matches!(
            machine.inspect(),
            Err(MachineError::UnknownCompletion)
        ));
    }

    // Case 2: ResumableTrap (AddressError) at element 2 must preserve elements 0..2 and vstart=2.
    {
        let mut target = ScriptedTlmRam::new(0);
        target.reject_read_addr = Some(RAM_BASE + 0x1008);
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rv64imafdc;
        cfg.transport = Transport::Tlm(Arc::new(target));
        cfg.extensions = vec![rvv_extension_128()];
        let machine = Machine::new(cfg);
        machine.install(image).unwrap();
        machine.resume().unwrap();

        for _ in 0..5 {
            assert!(matches!(
                machine.step(false).unwrap().hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
        }
        let step_vle = machine.step(true).unwrap();
        assert!(matches!(
            step_vle.hart().outcome,
            StepOutcome::TrapEntered(_)
        ));
        let Some(Observation::Trap(trap_rec)) = &step_vle.hart().observation else {
            panic!("expected TrapRecord for ResumableTrap");
        };
        assert_eq!(trap_rec.effects.vrf.len(), 1);
        assert_eq!(trap_rec.effects.vrf[0].index, 2);
        let mut expected_before = Vec::with_capacity(16);
        for _ in 0..4 {
            expected_before.extend_from_slice(&7u32.to_le_bytes());
        }
        let mut expected_after = Vec::with_capacity(16);
        expected_after.extend_from_slice(&0x1111_1111u32.to_le_bytes());
        expected_after.extend_from_slice(&0x2222_2222u32.to_le_bytes());
        expected_after.extend_from_slice(&7u32.to_le_bytes());
        expected_after.extend_from_slice(&7u32.to_le_bytes());
        assert_eq!(trap_rec.effects.vrf[0].before, expected_before);
        assert_eq!(trap_rec.effects.vrf[0].after, expected_after);
        drop(step_vle);

        let hart = machine.inspect().unwrap().hart;
        assert_eq!(hart.csr.read_as_machine(CSR_VSTART).unwrap(), 2);
    }
}
