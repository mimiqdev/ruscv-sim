//! Component tests verifying unified single-step retirement semantics across
//! base instructions, RVA23 misaligned scalar accesses, and ISA extensions.

use super::fast::FastRamSlice;
use super::observation::Observation;
use super::{PrivilegeMode, RiscvCore, StepOutcome, VERBOSE_STEP_LOG_CAPTURE};
use crate::csr::{machine, mstatus};
use crate::ext::{
    rvv_extension_128, CompositionRoute, ContextStatusClass, CsrSideEffects, EncodingClaim,
    ExtensionClass, ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
    ExtensionId, ExtensionInstruction, IsaExtension, TransactionBudget,
};
use crate::isa::IsaProfile;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x10_000;
const WARM_PC: u64 = RAM_BASE + 0x400;

const fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

const fn enc_ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
}

const fn enc_sh1add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b0010000 << 25) | (rs2 << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x33
}

const fn enc_cbo_zero(rs1: u32) -> u32 {
    (0x004 << 20) | (rs1 << 15) | (0b010 << 12) | 0x0F
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_vse8(vs3: u32, rs1: u32) -> u32 {
    (vs3 << 7) | (rs1 << 15) | (1 << 25) | 0x27
}

struct VerboseCaptureGuard;

impl VerboseCaptureGuard {
    fn start() -> Self {
        VERBOSE_STEP_LOG_CAPTURE.with(|capture| {
            *capture.borrow_mut() = Some(Vec::new());
        });
        Self
    }

    fn take_lines(&self) -> Vec<String> {
        VERBOSE_STEP_LOG_CAPTURE.with(|capture| {
            capture
                .borrow_mut()
                .as_mut()
                .map(std::mem::take)
                .unwrap_or_default()
        })
    }
}

impl Drop for VerboseCaptureGuard {
    fn drop(&mut self) {
        VERBOSE_STEP_LOG_CAPTURE.with(|capture| {
            *capture.borrow_mut() = None;
        });
    }
}

/// Custom extension claiming `custom-0` (`0x0000_000B`) that sets `invalidate_fast_cache`
/// through `CsrSideEffects`, exercising `take_fast_cache_invalidation()` on the extension path.
#[derive(Debug)]
struct FastCacheFlushExt {
    descriptor: ExtensionDescriptor,
}

impl FastCacheFlushExt {
    fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("test-fast-cache-flush", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![EncodingClaim::new_32(0xFFFF_FFFF, 0x0000_000B)],
                csrs: Vec::new(),
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget: TransactionBudget::ZERO,
            },
        }
    }
}

impl IsaExtension for FastCacheFlushExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }

    fn execute(
        &self,
        _instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        host.write_gpr(10, 0xBEEF);
        host.write_gpr(0, 0xDEAD);
        Ok(ExtensionExecOutcome {
            in_progress: false,
            side_effects: CsrSideEffects {
                invalidate_fast_cache: true,
                ..CsrSideEffects::default()
            },
        })
    }
}

fn setup_rva23_core(
    extra_exts: Vec<Arc<dyn IsaExtension>>,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.reset(RAM_BASE, 0);
    core.set_physical_storage_alignment(RAM_BASE, RAM_SIZE);
    core.set_ram_window(RAM_BASE, RAM_SIZE);
    let gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(gen, RAM_BASE, RAM_SIZE);
    core.attach_native_ram_handle(ram.clone());
    core.compose_isa(
        IsaProfile::Rva23Scalar,
        extra_exts,
        CompositionRoute::Bounded,
    )
    .expect("compose Rva23Scalar");
    (core, ram)
}

fn write_u32(ram: &Arc<Mutex<SimpleMemory>>, offset: u64, word: u32) {
    ram.lock().unwrap().write_word(offset, word).unwrap();
}

fn warm_fast_cache_block(core: &mut RiscvCore, ram: &Arc<Mutex<SimpleMemory>>) {
    let saved_pc = core.state().pc;
    let saved_verbose = core.verbose();
    core.set_verbose(false);
    core.state_mut().pc = WARM_PC;
    {
        let ram_guard = ram.lock().unwrap();
        let outcome = ram_guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                1,
                |off, len| rec.record(off, len),
            );
            let wrote = out.wrote_ram;
            (out, wrote)
        });
        assert_eq!(outcome.executed, 1);
    }
    assert!(core.fast_cache_has_block(WARM_PC));
    core.state_mut().pc = saved_pc;
    core.set_verbose(saved_verbose);
}

#[test]
fn single_step_retirement_unified_across_base_rva23_and_extensions() {
    let (mut core, ram) = setup_rva23_core(vec![Arc::new(FastCacheFlushExt::new())]);
    core.set_verbose(true);
    let capture = VerboseCaptureGuard::start();

    // Seed instructions:
    //   0x00: addi x10, x0, 42         (base)
    //   0x04: ld   x10, 1(x11)         (RVA23 misaligned load)
    //   0x08: sh1add x10, x5, x6       (Zba extension)
    //   0x0C: cbo.zero 0(x11)          (Zicbom/Zicboz extension)
    //   0x10: custom fast-cache-flush  (extension setting CsrSideEffects::invalidate_fast_cache)
    //   0x400: nop (used only to warm a FastBlockCache entry at WARM_PC)
    let base_insn = enc_addi(10, 0, 42);
    let rva23_insn = enc_ld(10, 11, 1);
    let zba_insn = enc_sh1add(10, 5, 6);
    let cbo_insn = enc_cbo_zero(11);
    let custom_insn = 0x0000_000B_u32;

    write_u32(&ram, 0x00, base_insn);
    write_u32(&ram, 0x04, rva23_insn);
    write_u32(&ram, 0x08, zba_insn);
    write_u32(&ram, 0x0C, cbo_insn);
    write_u32(&ram, 0x10, custom_insn);
    write_u32(&ram, WARM_PC - RAM_BASE, enc_addi(0, 0, 0));

    // Seed data for misaligned `ld x10, 1(x11)` at RAM_BASE + 0x2001 and `cbo.zero` at 0x2040.
    {
        let mut mem = ram.lock().unwrap();
        let bytes = 0x0102_0304_0506_0708_u64.to_le_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            mem.write_byte(0x2001 + i as u64, b).unwrap();
        }
        mem.write_dword(0x2040, 0xDEAD_BEEF_CAFE_BABE).unwrap();
    }

    // Enable `menvcfg.CBZE` so `cbo.zero` is permitted, and seed GPRs.
    let menvcfg = core.state().csr.read(machine::MENVCFG).unwrap();
    core.state_mut()
        .csr
        .write(machine::MENVCFG, menvcfg | (1u64 << 7))
        .unwrap();
    core.state_mut().regs[5] = 10;
    core.state_mut().regs[6] = 100;
    core.state_mut().regs[11] = RAM_BASE + 0x2000;

    struct RetireCase {
        label: &'static str,
        insn: u32,
        pc: u64,
        expected_a0: u64,
        cbo_addr: Option<u64>,
        preset_csr_flush: bool,
        expect_gpr_write: bool,
    }

    let cases = [
        RetireCase {
            label: "base addi",
            insn: base_insn,
            pc: RAM_BASE,
            expected_a0: 42,
            cbo_addr: None,
            preset_csr_flush: true,
            expect_gpr_write: true,
        },
        RetireCase {
            label: "rva23 misaligned ld",
            insn: rva23_insn,
            pc: RAM_BASE + 4,
            expected_a0: 0x0102_0304_0506_0708,
            cbo_addr: None,
            preset_csr_flush: true,
            expect_gpr_write: true,
        },
        RetireCase {
            label: "ext zba sh1add",
            insn: zba_insn,
            pc: RAM_BASE + 8,
            expected_a0: 120,
            cbo_addr: None,
            preset_csr_flush: true,
            expect_gpr_write: true,
        },
        RetireCase {
            label: "ext zicboz cbo.zero",
            insn: cbo_insn,
            pc: RAM_BASE + 12,
            expected_a0: 120,
            cbo_addr: Some(RAM_BASE + 0x2040),
            preset_csr_flush: true,
            expect_gpr_write: false,
        },
        RetireCase {
            label: "ext custom flush",
            insn: custom_insn,
            pc: RAM_BASE + 16,
            expected_a0: 0xBEEF,
            cbo_addr: None,
            preset_csr_flush: false,
            expect_gpr_write: true,
        },
    ];

    for (idx, case) in cases.iter().enumerate() {
        let RetireCase {
            label,
            insn: expected_insn,
            pc: expected_pc,
            expected_a0,
            cbo_addr,
            preset_csr_flush,
            expect_gpr_write,
        } = *case;
        if let Some(addr) = cbo_addr {
            core.state_mut().regs[11] = addr;
        }
        warm_fast_cache_block(&mut core, &ram);
        if preset_csr_flush {
            core.state_mut().csr.apply_side_effects_for(
                CsrSideEffects {
                    invalidate_fast_cache: true,
                    ..CsrSideEffects::default()
                },
                false,
                false,
            );
        }

        let minstret_before = core.state().csr.minstret_value();
        let mcycle_before = core.state().csr.read(machine::MCYCLE).unwrap();

        let turn = core.step_transition(true);
        assert_eq!(core.state().regs[0], 0, "{label}: x0 must remain 0");
        assert_eq!(core.state().regs[10], expected_a0, "{label}: x10 value");

        let minstret_after = core.state().csr.minstret_value();
        let mcycle_after = core.state().csr.read(machine::MCYCLE).unwrap();
        assert_eq!(
            minstret_after - minstret_before,
            1,
            "{label}: minstret must advance by 1"
        );
        assert_eq!(
            mcycle_after - mcycle_before,
            1,
            "{label}: mcycle must advance by 1"
        );

        // Pending CSR fast-cache invalidation must be drained and fast_cache invalidated.
        assert!(
            !core.state_mut().csr.take_fast_cache_invalidation(),
            "{label}: take_fast_cache_invalidation must be drained on retirement"
        );
        assert!(
            !core.fast_cache_has_block(WARM_PC),
            "{label}: fast_cache must be invalidated when CSR flag or side effect requested it"
        );

        let StepOutcome::InstructionRetired(retired) = turn.outcome else {
            panic!(
                "{label}: expected InstructionRetired, got {:?}",
                turn.outcome
            );
        };
        assert_eq!(retired.pc, expected_pc, "{label}: retired.pc");
        assert_eq!(retired.next_pc, expected_pc + 4, "{label}: retired.next_pc");
        assert_eq!(
            retired.instruction, expected_insn,
            "{label}: retired.instruction"
        );
        assert_eq!(
            retired.instruction_length, 4,
            "{label}: retired.instruction_length"
        );
        assert_eq!(retired.privilege, PrivilegeMode::Machine);
        assert_eq!(retired.next_privilege, PrivilegeMode::Machine);
        assert_eq!(retired.minstret, minstret_after);
        assert!(!retired.explicit_minstret_write);

        let Some(Observation::Commit(commit)) = turn.observation else {
            panic!("{label}: expected Observation::Commit");
        };
        assert_eq!(
            commit.retired, retired,
            "{label}: CommitRecord retired payload"
        );
        assert_eq!(commit.instruction_length, 4);
        if expect_gpr_write {
            assert_eq!(
                commit.effects.gpr.len(),
                1,
                "{label}: CommitRecord should record x10 write"
            );
            assert_eq!(commit.effects.gpr[0].index, 10);
            assert_eq!(commit.effects.gpr[0].after, expected_a0);
        } else {
            assert!(
                commit.effects.gpr.is_empty(),
                "{label}: CommitRecord should record no GPR writes"
            );
        }

        let lines = capture.take_lines();
        assert_eq!(
            lines.len(),
            2,
            "{label}: expected [STEP] and [REGS] log lines"
        );
        assert_eq!(
            lines[0],
            format!(
                "[STEP] PC: {:#010x} -> {:#010x}, branch_taken=false, instr={:#010x}",
                expected_pc,
                expected_pc + 4,
                expected_insn
            ),
            "{label}: [STEP] log format mismatch"
        );
        assert!(
            lines[1].starts_with("[REGS] a0(x10)="),
            "{label}: [REGS] log format mismatch: {}",
            lines[1]
        );
        assert_eq!(
            turn.control.minstret_after - turn.control.minstret_before,
            1
        );
        assert!(turn.control.retired, "{label} #{idx}: control.retired");
    }

    // Verify cbo.zero actually zeroed RAM at 0x2040.
    assert_eq!(ram.lock().unwrap().read_dword(0x2040).unwrap(), 0);
}

#[test]
fn single_step_retirement_preserves_debug_suppression_x0_and_in_progress_separation() {
    let (mut core, ram) = setup_rva23_core(vec![rvv_extension_128()]);

    // Enable MSTATUS.VS for RVV.
    let mstatus = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus | mstatus::VS_INITIAL)
        .unwrap();

    // 1. x0 clamping in RVA23 misaligned load (`ld x0, 1(x11)`): x0 stays 0 and CommitRecord records no GPR write.
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, enc_ld(0, 11, 1)).unwrap();
        for (i, &b) in 0x1122_3344_5566_7788_u64.to_le_bytes().iter().enumerate() {
            mem.write_byte(0x1001 + i as u64, b).unwrap();
        }
        // 2. Resumable RVV turn (`vsetvli x0, x12, e8, m1` + `vse8.v v0, (x11)`):
        //    `vse8.v` with vl=16 under bounded turn limit splits into InstructionInProgress turns before InstructionRetired.
        mem.write_word(0x04, enc_vsetvli(0, 12, 0)).unwrap();
        mem.write_word(0x08, enc_vse8(0, 11)).unwrap();
    }

    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = 16;

    let rva23_x0 = core.step_transition(true);
    assert_eq!(core.state().regs[0], 0);
    let Some(Observation::Commit(commit)) = rva23_x0.observation else {
        panic!("expected Observation::Commit for ld x0");
    };
    assert!(
        commit.effects.gpr.is_empty(),
        "x0 destination must not emit GPR write in CommitRecord"
    );

    // Step `vsetvli`: completes in one retired extension turn.
    let vsetvli_turn = core.step_transition(false);
    assert!(matches!(
        vsetvli_turn.outcome,
        StepOutcome::InstructionRetired(_)
    ));

    // Step `vse8.v` with `verbose = true`: intermediate slice must return InstructionInProgress
    // without incrementing minstret or emitting `[STEP]` retirement log.
    core.state_mut().regs[11] = RAM_BASE + 0x2000;
    core.set_verbose(true);
    let capture = VerboseCaptureGuard::start();
    let minstret_before = core.state().csr.minstret_value();
    let mcycle_before = core.state().csr.read(machine::MCYCLE).unwrap();

    let mut saw_in_progress = false;
    let mut retired_final = false;
    for _ in 0..32 {
        let turn = core.step_transition(true);
        match turn.outcome {
            StepOutcome::InstructionInProgress(_) => {
                saw_in_progress = true;
                assert!(
                    capture.take_lines().is_empty(),
                    "InstructionInProgress must remain distinct from completed retirement logs"
                );
                assert!(matches!(turn.observation, Some(Observation::Progress(_))));
                assert_eq!(core.state().csr.minstret_value(), minstret_before);
            }
            StepOutcome::InstructionRetired(_) => {
                retired_final = true;
                assert_eq!(capture.take_lines().len(), 2);
                assert!(matches!(turn.observation, Some(Observation::Commit(_))));
                assert_eq!(core.state().csr.minstret_value(), minstret_before + 1);
                assert!(core.state().csr.read(machine::MCYCLE).unwrap() > mcycle_before);
                break;
            }
            other => panic!("unexpected outcome during resumable RVV store: {other:?}"),
        }
    }
    assert!(
        saw_in_progress,
        "expected at least one InstructionInProgress turn"
    );
    assert!(
        retired_final,
        "expected resumable RVV store to eventually retire"
    );

    // 3. Debug Mode program-buffer execution suppresses minstret/mcycle on all three paths.
    core.set_verbose(false);
    core.set_haltreq(true);
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));

    let dbg_minstret = core.state().csr.minstret_value();
    let dbg_mcycle = core.state().csr.read(machine::MCYCLE).unwrap();
    core.state_mut().regs[5] = 7;
    core.state_mut().regs[6] = 3;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    for insn in [
        enc_addi(10, 0, 5),   // base
        enc_ld(10, 11, 1),    // RVA23 misaligned load
        enc_sh1add(10, 5, 6), // Zba extension
    ] {
        let dbg = core.debug_execute(insn);
        assert_eq!(dbg, super::DebugExecOutcome::Completed);
        assert_eq!(core.state().csr.minstret_value(), dbg_minstret);
        assert_eq!(core.state().csr.read(machine::MCYCLE).unwrap(), dbg_mcycle);
    }
}
