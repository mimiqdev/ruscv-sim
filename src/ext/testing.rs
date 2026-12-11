//! Reusable A/B parity test helper comparing fast-batch vs. single-step extension execution.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::core::fast::FastRamSlice;
use crate::core::{PrivilegeMode, RiscvCore, StepOutcome};
use crate::csr::{machine, supervisor};
use crate::ext::{CompositionRoute, ExtensionState, IsaExtension};
use crate::fpu::Fpr;
use crate::isa::IsaProfile;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};

/// Default guest-physical RAM base address used by [`ExtensionParityCase`].
pub const DEFAULT_PARITY_RAM_BASE: u64 = 0x8000_0000;

/// Default guest-physical RAM window size (64 KiB) used by [`ExtensionParityCase`].
pub const DEFAULT_PARITY_RAM_SIZE: usize = 0x10000;

/// Callback invoked after execution completes to verify extension-specific [`ExtensionState`]
/// parity between the fast-batch runner and the authoritative single-step runner.
pub type ExtensionStateCheck = Box<dyn Fn(&[Box<dyn ExtensionState>], &[Box<dyn ExtensionState>])>;

/// Configuration and initial architectural state for a fast-path vs. single-step A/B parity
/// check executed by [`assert_extension_fast_vs_single_step_parity`].
pub struct ExtensionParityCase {
    /// Base ISA profile composed for both runners.
    pub isa: IsaProfile,
    /// Caller extension modules composed alongside `isa.builtin_extensions()`.
    pub extensions: Vec<Arc<dyn IsaExtension>>,
    /// Composition route policy (`CompositionRoute::Bounded` by default).
    pub route: CompositionRoute,
    /// Guest-physical RAM base address (`0x8000_0000` by default).
    pub ram_base: u64,
    /// Guest-physical RAM size in bytes (`0x10000` by default; rounded up to a 4 KiB page).
    pub ram_size: usize,
    /// Initial privilege mode for the bare native-RAM pass (`PrivilegeMode::Machine` by default).
    pub privilege: PrivilegeMode,
    /// Initial `mstatus` value applied via `CsrFile::write` (default: `0`).
    pub mstatus: u64,
    /// Initial `mtvec` CSR value (default: `0`).
    pub mtvec: u64,
    /// Initial general-purpose registers `x0..x31` (`x0` is always forced to `0`).
    pub initial_regs: [u64; 32],
    /// Initial floating-point registers `f0..f31` (raw 64-bit NaN-boxed bit patterns).
    pub initial_fprs: [u64; 32],
    /// Initial `fcsr` value (`frm` in bits `7:5`, `fflags` in bits `4:0`).
    pub fcsr: u32,
    /// Little-endian instruction bytes loaded at `ram_base`.
    pub program_bytes: Vec<u8>,
    /// Optional initial RAM contents as `(guest_paddr, bytes)` pairs.
    pub initial_memory: Vec<(u64, Vec<u8>)>,
    /// Stop PC (`None` defaults to `ram_base + program_bytes.len() as u64`).
    pub end_pc: Option<u64>,
    /// Maximum instruction retirements/traps before aborting a runaway test (`10_000` by default).
    pub max_steps: u64,
    /// Whether `run_fast_batch_on_ram` is expected to retire at least one instruction (`true` by
    /// default). When `false`, asserts `run_fast_batch_on_ram` retires `0` instructions (bail-out).
    pub expect_fast_batch_exec: bool,
    /// When `true`, also executes an identity-mapped Sv39 paged pass (`Supervisor` mode, or
    /// `User` mode if `privilege == PrivilegeMode::User`).
    pub test_sv39: bool,
    /// When `true`, architectural traps halt both runners so trap CSRs (`mcause`, `mepc`, `mtval`,
    /// `mstatus`) and post-trap state are compared. When `false` (default), any trap panics.
    pub allow_trap: bool,
    /// Optional callback asserting parity across extension-specific [`ExtensionState`] slices
    /// `(fast_ext_states, step_ext_states)`.
    pub custom_state_check: Option<ExtensionStateCheck>,
}

impl Default for ExtensionParityCase {
    fn default() -> Self {
        Self {
            isa: IsaProfile::Rv64imafdc,
            extensions: Vec::new(),
            route: CompositionRoute::Bounded,
            ram_base: DEFAULT_PARITY_RAM_BASE,
            ram_size: DEFAULT_PARITY_RAM_SIZE,
            privilege: PrivilegeMode::Machine,
            mstatus: 0,
            mtvec: 0,
            initial_regs: [0; 32],
            initial_fprs: [0; 32],
            fcsr: 0,
            program_bytes: Vec::new(),
            initial_memory: Vec::new(),
            end_pc: None,
            max_steps: 10_000,
            expect_fast_batch_exec: true,
            test_sv39: false,
            allow_trap: false,
            custom_state_check: None,
        }
    }
}

impl ExtensionParityCase {
    /// Creates a parity case for `isa` and `program_bytes` using default RAM/register settings.
    pub fn new(isa: IsaProfile, program_bytes: Vec<u8>) -> Self {
        Self {
            isa,
            program_bytes,
            ..Self::default()
        }
    }

    /// Encodes a slice of 32-bit RISC-V instruction words into little-endian `program_bytes`.
    pub fn encode_words(words: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for &w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes
    }

    /// Encodes a mixed stream of 16-bit (`len == 2`) and 32-bit (`len == 4`) instructions into
    /// little-endian `program_bytes`.
    pub fn encode_mixed(insns: &[(u32, u8)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &(raw, len) in insns {
            match len {
                2 => bytes.extend_from_slice(&(raw as u16).to_le_bytes()),
                4 => bytes.extend_from_slice(&raw.to_le_bytes()),
                other => panic!("instruction length must be 2 or 4, got {other}"),
            }
        }
        bytes
    }
}

/// Summary of a fast-batch vs. single-step A/B differential run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastParitySummary {
    /// Total instructions retired inside `run_fast_batch_on_ram` in bare mode.
    pub bare_fast_batch_executed: u64,
    /// Total instructions retired inside `run_fast_batch_on_ram` in Sv39 mode (0 if `test_sv39 == false`).
    pub sv39_fast_batch_executed: u64,
    /// Final architectural `pc` (verified equal across both runners).
    pub pc: u64,
    /// Final `x0..x31` register file (verified equal across both runners).
    pub regs: [u64; 32],
    /// Final `minstret` CSR (verified equal across both runners).
    pub minstret: u64,
    /// Final `mcycle` CSR (verified equal across both runners).
    pub mcycle: u64,
}

/// Runs `case` through both authoritative single-step (`RiscvCore::step_transition(false)`) and
/// `RiscvCore::run_fast_batch_on_ram` on bare native RAM (and optionally identity-mapped Sv39
/// paged RAM when `case.test_sv39` is `true`), asserting exact bit-for-bit architectural parity.
pub fn assert_extension_fast_vs_single_step_parity(case: &ExtensionParityCase) {
    assert!(
        !case.program_bytes.is_empty(),
        "ExtensionParityCase::program_bytes must not be empty"
    );
    let aligned_ram_size = case.ram_size.max(case.program_bytes.len()).div_ceil(4096) * 4096;

    run_parity_mode(case, aligned_ram_size, false, true);
    if case.test_sv39 {
        run_parity_mode(case, aligned_ram_size, true, true);
    }
}

/// Runs `case` through both authoritative single-step (`RiscvCore::step_transition(false)`) and
/// `RiscvCore::run_fast_batch_on_ram` on bare native RAM (and optionally identity-mapped Sv39
/// paged RAM when `case.test_sv39` is `true`), asserting exact bit-for-bit architectural parity
/// (`regs`, `pc`, `minstret`, `mcycle`, CSRs, and RAM) for base ISA / mixed programs without
/// requiring target extension instruction claims.
pub fn assert_fast_vs_single_step_parity(case: &ExtensionParityCase) -> FastParitySummary {
    assert!(
        !case.program_bytes.is_empty(),
        "ExtensionParityCase::program_bytes must not be empty"
    );
    let aligned_ram_size = case.ram_size.max(case.program_bytes.len()).div_ceil(4096) * 4096;

    let bare = run_parity_mode(case, aligned_ram_size, false, false);
    let sv39_fast_batch_executed = if case.test_sv39 {
        run_parity_mode(case, aligned_ram_size, true, false).0
    } else {
        0
    };
    FastParitySummary {
        bare_fast_batch_executed: bare.0,
        sv39_fast_batch_executed,
        pc: bare.1,
        regs: bare.2,
        minstret: bare.3,
        mcycle: bare.4,
    }
}

fn build_sv39_identity_tables(ram_base: u64, aligned_ram_size: usize, user_mode: bool) -> Vec<u8> {
    assert!(
        ram_base.is_multiple_of(4096),
        "Sv39 parity mode requires 4 KiB-aligned ram_base (got {ram_base:#x})"
    );
    let pt_base_pa = ram_base
        .checked_add(aligned_ram_size as u64)
        .expect("Sv39 page-table base overflow");
    assert!(
        pt_base_pa <= (1u64 << 38),
        "Sv39 identity mapping requires lower canonical VA/PA range (ram_base + ram_size <= 2^38, got {pt_base_pa:#x})"
    );
    let mut pt_bytes = vec![0u8; 4096]; // page 0 = L2 root
    let mut l1_tables: BTreeMap<u64, usize> = BTreeMap::new();
    let mut l0_tables: BTreeMap<(u64, u64), usize> = BTreeMap::new();

    let leaf_perm = if user_mode { 0xDFu64 } else { 0xCFu64 }; // V|R|W|X|A|D (+ U if User)
    let page_count = aligned_ram_size / 4096;

    for page_idx in 0..page_count {
        let pa = ram_base + (page_idx as u64) * 4096;
        let vpn2 = (pa >> 30) & 0x1FF;
        let vpn1 = (pa >> 21) & 0x1FF;
        let vpn0 = (pa >> 12) & 0x1FF;

        let l1_off = *l1_tables.entry(vpn2).or_insert_with(|| {
            let off = pt_bytes.len();
            pt_bytes.resize(off + 4096, 0);
            let l1_pa = pt_base_pa + off as u64;
            let pte = ((l1_pa >> 12) << 10) | 0x1;
            let slot = (vpn2 as usize) * 8;
            pt_bytes[slot..slot + 8].copy_from_slice(&pte.to_le_bytes());
            off
        });

        let l0_off = *l0_tables.entry((vpn2, vpn1)).or_insert_with(|| {
            let off = pt_bytes.len();
            pt_bytes.resize(off + 4096, 0);
            let l0_pa = pt_base_pa + off as u64;
            let pte = ((l0_pa >> 12) << 10) | 0x1;
            let slot = l1_off + (vpn1 as usize) * 8;
            pt_bytes[slot..slot + 8].copy_from_slice(&pte.to_le_bytes());
            off
        });

        let leaf_pte = ((pa >> 12) << 10) | leaf_perm;
        let slot = l0_off + (vpn0 as usize) * 8;
        pt_bytes[slot..slot + 8].copy_from_slice(&leaf_pte.to_le_bytes());
    }

    pt_bytes
}

fn setup_core(
    case: &ExtensionParityCase,
    aligned_ram_size: usize,
    pt_bytes: Option<&[u8]>,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>, usize) {
    let pt_len = pt_bytes.map_or(0, <[u8]>::len);
    let total_ram_size = aligned_ram_size + pt_len;
    let ram = Arc::new(Mutex::new(SimpleMemory::new(total_ram_size)));
    {
        let mut mem = ram.lock().unwrap();
        mem.write_bytes(0, &case.program_bytes)
            .expect("program_bytes must fit inside RAM window");
        for (paddr, data) in &case.initial_memory {
            let off = paddr
                .checked_sub(case.ram_base)
                .expect("initial_memory paddr below ram_base");
            assert!(
                off.checked_add(data.len() as u64)
                    .is_some_and(|end| end <= aligned_ram_size as u64),
                "initial_memory [{paddr:#x}..+{}) exceeds RAM window [{:#x}..{:#x})",
                data.len(),
                case.ram_base,
                case.ram_base + aligned_ram_size as u64
            );
            mem.write_bytes(off, data).expect("write initial_memory");
        }
        if let Some(pt) = pt_bytes {
            mem.write_bytes(aligned_ram_size as u64, pt)
                .expect("write Sv39 page tables");
        }
    }

    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), case.ram_base, total_ram_size),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), case.ram_base, total_ram_size),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.compose_isa(case.isa, case.extensions.clone(), case.route)
        .expect("ExtensionParityCase failed extension composition");
    core.set_ram_window(case.ram_base, total_ram_size);
    core.set_physical_storage_alignment(case.ram_base, total_ram_size);
    core.reset(case.ram_base, 0);

    let write_gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(write_gen, case.ram_base, total_ram_size);
    core.attach_native_ram_handle(ram.clone());

    let eff_priv = if pt_bytes.is_some() {
        match case.privilege {
            PrivilegeMode::User => PrivilegeMode::User,
            PrivilegeMode::Supervisor | PrivilegeMode::Machine => PrivilegeMode::Supervisor,
        }
    } else {
        case.privilege
    };

    {
        let st = core.state_mut();
        st.csr
            .write(machine::MSTATUS, case.mstatus)
            .expect("write mstatus");
        st.csr
            .write(machine::MTVEC, case.mtvec)
            .expect("write mtvec");
        if pt_bytes.is_some() {
            let pt_root_pa = case.ram_base + aligned_ram_size as u64;
            let satp = (8u64 << 60) | (pt_root_pa >> 12);
            st.csr
                .write(supervisor::SATP, satp)
                .expect("write Sv39 satp");
        }
        st.regs[1..32].copy_from_slice(&case.initial_regs[1..32]);
        st.regs[0] = 0;
        for (idx, &bits) in case.initial_fprs.iter().enumerate() {
            st.fpr.write(idx, Fpr::from_bits(bits));
        }
        st.fcsr.write(case.fcsr);
        st.privilege = eff_priv;
        st.csr.set_privilege(eff_priv);
    }

    if pt_bytes.is_some() {
        // Warm the initial fetch TLB entry without mutating counters or entering
        // traps on invalid mappings so instruction #0 executes in-batch in Sv39 mode.
        core.warm_fetch_tlb(case.ram_base);
    }

    (core, ram, total_ram_size)
}

fn is_target_extension_instruction(
    registry: Option<&Arc<super::ExtensionRegistry>>,
    builtin_count: usize,
    has_caller_extensions: bool,
    raw: u32,
    length: u8,
) -> bool {
    let Some(reg) = registry else {
        return false;
    };
    let Some(matched) = reg.lookup_instruction(raw, length) else {
        return false;
    };
    if has_caller_extensions {
        matched.ext_index >= builtin_count
    } else {
        true
    }
}

fn run_parity_mode(
    case: &ExtensionParityCase,
    aligned_ram_size: usize,
    sv39: bool,
    require_target_ext: bool,
) -> (u64, u64, [u64; 32], u64, u64) {
    let mode_label = if sv39 { "sv39" } else { "bare" };
    let pt_bytes = sv39.then(|| {
        build_sv39_identity_tables(
            case.ram_base,
            aligned_ram_size,
            case.privilege == PrivilegeMode::User,
        )
    });
    let end_pc = case
        .end_pc
        .unwrap_or_else(|| case.ram_base + case.program_bytes.len() as u64);

    let (mut fast_core, fast_ram, total_ram_size) =
        setup_core(case, aligned_ram_size, pt_bytes.as_deref());
    let (mut step_core, step_ram, _) = setup_core(case, aligned_ram_size, pt_bytes.as_deref());

    let builtin_count = case.isa.builtin_extensions().len();
    let has_caller_extensions = !case.extensions.is_empty();
    let registry = step_core.extensions().cloned();

    // 1. Fast-batch runner (with authoritative single-step fallback on bail-out).
    let mut fast_fallback_target_ext_retired = 0u64;
    let mut fast_batch_executed = 0u64;
    let mut fast_turns = 0u64;
    let mut fast_trapped = false;
    while fast_core.state().pc != end_pc {
        assert!(
            fast_turns < case.max_steps,
            "[{mode_label}] fast runner exceeded max_steps ({}) at pc={:#x}",
            case.max_steps,
            fast_core.state().pc
        );
        let remaining = case.max_steps - fast_turns;
        let max_batch = remaining.min(256);
        let (mut outcome, mut pre_gen) = fast_ram.lock().unwrap().with_fast_slice(
            |slice, track_writes, write_gen, record_write| {
                let out = fast_core.run_fast_batch_on_ram(
                    FastRamSlice {
                        bytes: slice,
                        base: case.ram_base,
                        write_gen,
                        tohost_offset: None,
                        track_writes,
                    },
                    max_batch,
                    |off, len| record_write.record(off, len),
                );
                ((out, write_gen), out.wrote_ram)
            },
        );
        if outcome.executed == 0 && fast_core.take_fast_fp_retry() {
            (outcome, pre_gen) = fast_ram.lock().unwrap().with_fast_slice(
                |slice, track_writes, write_gen, record_write| {
                    let out = fast_core.run_fast_batch_on_ram(
                        FastRamSlice {
                            bytes: slice,
                            base: case.ram_base,
                            write_gen,
                            tohost_offset: None,
                            track_writes,
                        },
                        max_batch,
                        |off, len| record_write.record(off, len),
                    );
                    ((out, write_gen), out.wrote_ram)
                },
            );
        }
        if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
            fast_core.tlb_advance_ram_write_gen(pre_gen, pre_gen.wrapping_add(1));
        }
        if outcome.executed > 0 {
            fast_batch_executed += outcome.executed;
            fast_turns += outcome.executed;
            continue;
        }

        let transition = fast_core.step_transition(false);
        match transition.outcome {
            StepOutcome::InstructionRetired(ret) => {
                if is_target_extension_instruction(
                    registry.as_ref(),
                    builtin_count,
                    has_caller_extensions,
                    ret.instruction,
                    ret.instruction_length,
                ) {
                    fast_fallback_target_ext_retired += 1;
                }
                fast_turns += 1;
            }
            StepOutcome::InstructionInProgress(_) => {
                fast_turns += 1;
            }
            StepOutcome::TrapEntered(trap) => {
                assert!(
                    case.allow_trap,
                    "[{mode_label}] fast runner entered unexpected trap {trap:?} at pc={:#x}",
                    trap.faulting_pc
                );
                fast_trapped = true;
                break;
            }
            other => panic!(
                "[{mode_label}] fast runner unexpected outcome at pc={:#x}: {other:?}",
                fast_core.state().pc
            ),
        }
    }

    // 2. Authoritative single-step runner.
    let mut step_target_ext_retired = 0u64;
    let mut step_turns = 0u64;
    let mut step_trapped = false;
    while step_core.state().pc != end_pc {
        assert!(
            step_turns < case.max_steps,
            "[{mode_label}] step runner exceeded max_steps ({}) at pc={:#x}",
            case.max_steps,
            step_core.state().pc
        );
        let transition = step_core.step_transition(false);
        match transition.outcome {
            StepOutcome::InstructionRetired(ret) => {
                if is_target_extension_instruction(
                    registry.as_ref(),
                    builtin_count,
                    has_caller_extensions,
                    ret.instruction,
                    ret.instruction_length,
                ) {
                    step_target_ext_retired += 1;
                }
                step_turns += 1;
            }
            StepOutcome::InstructionInProgress(_) => {
                step_turns += 1;
            }
            StepOutcome::TrapEntered(trap) => {
                assert!(
                    case.allow_trap,
                    "[{mode_label}] step runner entered unexpected trap {trap:?} at pc={:#x}",
                    trap.faulting_pc
                );
                step_trapped = true;
                break;
            }
            other => panic!(
                "[{mode_label}] step runner unexpected outcome at pc={:#x}: {other:?}",
                step_core.state().pc
            ),
        }
    }

    assert_eq!(
        fast_trapped, step_trapped,
        "[{mode_label}] trap-entry mismatch: fast_trapped={fast_trapped} vs step_trapped={step_trapped}"
    );

    let fast_batch_target_ext_executed =
        step_target_ext_retired.saturating_sub(fast_fallback_target_ext_retired);
    if require_target_ext {
        if case.expect_fast_batch_exec {
            assert!(
                step_target_ext_retired > 0,
                "[{mode_label}] expect_fast_batch_exec=true requires at least one target extension instruction to retire"
            );
            assert!(
                fast_batch_target_ext_executed > 0,
                "[{mode_label}] expected run_fast_batch_on_ram to retire > 0 target extension instructions in-batch (step retired {step_target_ext_retired}, fast fallback retired {fast_fallback_target_ext_retired})"
            );
        } else {
            assert_eq!(
                fast_batch_target_ext_executed, 0,
                "[{mode_label}] expected target extension instructions to bail out of run_fast_batch_on_ram (in-batch target ext executed == 0), got {fast_batch_target_ext_executed}"
            );
        }
    } else if case.expect_fast_batch_exec {
        assert!(
            fast_batch_executed > 0,
            "[{mode_label}] expected run_fast_batch_on_ram to retire > 0 instructions in-batch"
        );
    } else {
        assert_eq!(
            fast_batch_executed, 0,
            "[{mode_label}] expected instructions to bail out of run_fast_batch_on_ram (executed == 0), got {fast_batch_executed}"
        );
    }

    assert_architectural_parity(
        case,
        mode_label,
        &fast_core,
        &step_core,
        &fast_ram,
        &step_ram,
        total_ram_size,
    );

    let minstret = fast_core
        .state()
        .csr
        .read_as_machine(machine::MINSTRET)
        .unwrap();
    let mcycle = fast_core
        .state()
        .csr
        .read_as_machine(machine::MCYCLE)
        .unwrap();
    (
        fast_batch_executed,
        fast_core.state().pc,
        fast_core.state().regs,
        minstret,
        mcycle,
    )
}

fn assert_architectural_parity(
    case: &ExtensionParityCase,
    mode_label: &str,
    fast: &RiscvCore,
    step: &RiscvCore,
    fast_ram: &Arc<Mutex<SimpleMemory>>,
    step_ram: &Arc<Mutex<SimpleMemory>>,
    total_ram_size: usize,
) {
    assert_eq!(
        fast.state().pc,
        step.state().pc,
        "[{mode_label}] pc mismatch"
    );
    assert_eq!(
        fast.state().privilege,
        step.state().privilege,
        "[{mode_label}] privilege mismatch"
    );
    assert_eq!(
        fast.state().regs,
        step.state().regs,
        "[{mode_label}] GPR mismatch"
    );
    assert_eq!(
        fast.state().regs[0],
        0,
        "[{mode_label}] x0 must remain zero"
    );
    assert_eq!(
        fast.state().fcsr.read(),
        step.state().fcsr.read(),
        "[{mode_label}] fcsr mismatch"
    );
    for idx in 0..32 {
        assert_eq!(
            fast.state().fpr.read(idx).bits(),
            step.state().fpr.read(idx).bits(),
            "[{mode_label}] FPR f{idx} mismatch"
        );
    }
    assert_eq!(
        fast.state().csr.mstatus(),
        step.state().csr.mstatus(),
        "[{mode_label}] mstatus mismatch"
    );
    for (csr, name) in [
        (machine::MINSTRET, "minstret"),
        (machine::MCYCLE, "mcycle"),
        (machine::MCAUSE, "mcause"),
        (machine::MEPC, "mepc"),
        (machine::MTVAL, "mtval"),
        (supervisor::SCAUSE, "scause"),
        (supervisor::SEPC, "sepc"),
        (supervisor::STVAL, "stval"),
    ] {
        assert_eq!(
            fast.state().csr.read_as_machine(csr).unwrap(),
            step.state().csr.read_as_machine(csr).unwrap(),
            "[{mode_label}] CSR {name} ({csr:#x}) mismatch"
        );
    }

    let ram_fast = fast_ram.lock().unwrap();
    let ram_step = step_ram.lock().unwrap();
    for off in (0..total_ram_size as u64).step_by(8) {
        assert_eq!(
            ram_fast.read_dword(off).unwrap(),
            ram_step.read_dword(off).unwrap(),
            "[{mode_label}] RAM mismatch at offset {off:#x}"
        );
    }

    if let Some(check) = &case.custom_state_check {
        check(fast.state().csr.ext_states(), step.state().csr.ext_states());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csr::mstatus;
    use crate::ext::{rvv_extension_128, RvvState};

    const fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    const fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    const fn enc_vsetivli(rd: u32, uimm: u32, vtypei: u32) -> u32 {
        (0b11 << 30)
            | ((vtypei & 0x3FF) << 20)
            | ((uimm & 0x1F) << 15)
            | (0b111 << 12)
            | (rd << 7)
            | 0x57
    }

    const fn enc_opv(
        funct6: u32,
        vm: bool,
        vs2: u32,
        vs1_or_rs1: u32,
        funct3: u32,
        vd: u32,
    ) -> u32 {
        ((funct6 & 0x3F) << 26)
            | ((vm as u32) << 25)
            | ((vs2 & 0x1F) << 20)
            | ((vs1_or_rs1 & 0x1F) << 15)
            | ((funct3 & 0x7) << 12)
            | ((vd & 0x1F) << 7)
            | 0x57
    }

    #[test]
    fn parity_helper_scalar_lowered_zicond() {
        let words = [
            enc_r(0x07, 2, 1, 0b101, 3, 0x33), // czero.eqz x3, x1, x2 (x2==0 -> 0)
            enc_r(0x07, 4, 1, 0b101, 5, 0x33), // czero.eqz x5, x1, x4 (x4!=0 -> x1)
            enc_r(0x07, 4, 1, 0b111, 6, 0x33), // czero.nez x6, x1, x4 (x4!=0 -> 0)
            enc_r(0x07, 2, 1, 0b111, 7, 0x33), // czero.nez x7, x1, x2 (x2==0 -> x1)
        ];
        let mut initial_regs = [0u64; 32];
        initial_regs[1] = 0xDEAD_BEEF_CAFE_BABE;
        initial_regs[2] = 0;
        initial_regs[4] = 1;

        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            initial_regs,
            program_bytes: ExtensionParityCase::encode_words(&words),
            expect_fast_batch_exec: true,
            test_sv39: true,
            ..Default::default()
        });
    }

    #[test]
    fn parity_helper_in_batch_ext_call_zfa_and_rvv() {
        let vtype_e32_m1 = (1u32 << 6) | (0b010 << 3); // vta=1, e32, m1
        let words = [
            enc_i(0, 0, 0, 0, 0x13),              // nop (warms Sv39 TLB on first step)
            enc_vsetivli(5, 4, vtype_e32_m1),     // vsetivli x5, 4, e32, m1
            enc_opv(0x14, true, 0, 17, 0b010, 1), // vid.v v1
            enc_opv(0x00, true, 1, 5, 0b011, 2),  // vadd.vi v2, v1, 5
            enc_r(0x78, 1, 16, 0b000, 1, 0x53),   // zfa: fli.s f1, 16 (1.0f)
            enc_opv(0x12, true, 2, 3, 0b001, 3),  // vfcvt.f.x.v v3, v2
            enc_opv(0x00, true, 3, 1, 0b101, 4),  // vfadd.vf v4, v3, f1
            enc_r(0x50, 1, 1, 0b100, 6, 0x53),    // zfa: fleq.s x6, f1, f1
        ];
        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            extensions: vec![rvv_extension_128()],
            mstatus: mstatus::FS_INITIAL | mstatus::VS_INITIAL,
            program_bytes: ExtensionParityCase::encode_words(&words),
            expect_fast_batch_exec: true,
            test_sv39: true,
            custom_state_check: Some(Box::new(|fast_exts, step_exts| {
                let fast_rvv = fast_exts
                    .iter()
                    .find_map(|s| s.as_any().downcast_ref::<RvvState>())
                    .expect("fast RvvState");
                let step_rvv = step_exts
                    .iter()
                    .find_map(|s| s.as_any().downcast_ref::<RvvState>())
                    .expect("step RvvState");
                assert_eq!(fast_rvv, step_rvv, "RvvState mismatch");
            })),
            ..Default::default()
        });
    }

    #[test]
    fn parity_helper_bails_out_on_vs_off_and_memory_access() {
        // 1. VS == Off traps IllegalInstruction and bails out of run_fast_batch_on_ram (executed == 0).
        let vadd = enc_opv(0x00, true, 1, 2, 0b000, 3);
        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            extensions: vec![rvv_extension_128()],
            mstatus: 0, // VS == Off
            mtvec: DEFAULT_PARITY_RAM_BASE + 0x400,
            program_bytes: ExtensionParityCase::encode_words(&[vadd]),
            expect_fast_batch_exec: false,
            test_sv39: true,
            allow_trap: true,
            ..Default::default()
        });

        // 2. `.with_memory_access()` ops (Zcb c.sb / c.lbu) bail out of fast batch and match RAM/GPRs.
        let mut initial_regs = [0u64; 32];
        initial_regs[12] = DEFAULT_PARITY_RAM_BASE + 0x2000; // x12 (rs1')
        initial_regs[9] = 0x1234_56AB; // x9 (rs2')
        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            initial_regs,
            program_bytes: ExtensionParityCase::encode_mixed(&[
                (0x8A04, 2), // c.sb x9, 0(x12)
                (0x8200, 2), // c.lbu x8, 0(x12)
            ]),
            expect_fast_batch_exec: false,
            ..Default::default()
        });
    }

    #[test]
    fn parity_helper_single_instruction_executes_in_batch_under_sv39() {
        // Instruction #0 must run in-batch under Sv39 without a leading `nop`.
        let mut initial_regs = [0u64; 32];
        initial_regs[1] = 0x1234_5678;
        initial_regs[2] = 1;
        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            initial_regs,
            program_bytes: ExtensionParityCase::encode_words(&[enc_r(0x07, 2, 1, 0b101, 3, 0x33)]),
            expect_fast_batch_exec: true,
            test_sv39: true,
            ..Default::default()
        });
    }

    #[test]
    #[should_panic(
        expected = "expected run_fast_batch_on_ram to retire > 0 target extension instructions in-batch"
    )]
    fn parity_helper_rejects_scalar_spoofed_expect_fast_batch_exec() {
        // Leading scalar `nop` + `addi` retire in-batch, while the Tier 3 memory op (`c.sb`)
        // always bails out; `expect_fast_batch_exec: true` must still fail.
        let mut initial_regs = [0u64; 32];
        initial_regs[12] = DEFAULT_PARITY_RAM_BASE + 0x2000;
        initial_regs[9] = 0xAB;
        assert_extension_fast_vs_single_step_parity(&ExtensionParityCase {
            isa: IsaProfile::Rva23Scalar,
            initial_regs,
            program_bytes: ExtensionParityCase::encode_mixed(&[
                (enc_i(0, 0, 0, 0, 0x13), 4), // nop
                (enc_i(1, 0, 0, 5, 0x13), 4), // addi x5, x0, 1
                (0x8A04, 2),                  // c.sb x9, 0(x12) (Tier 3: memory access)
            ]),
            expect_fast_batch_exec: true,
            test_sv39: true,
            ..Default::default()
        });
    }
}
