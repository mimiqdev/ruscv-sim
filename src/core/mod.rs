//! RISC-V RV64I core module
//!
//! Implements RISC-V processor core fetch-decode-execute cycle

mod adapters;
pub mod commits;
mod debug_mode;
mod ext_exec;
pub(crate) mod fast;
pub(crate) mod fast_stats;
#[cfg(test)]
#[path = "m7b_tests.rs"]
mod m7b_tests;
pub mod observation;
mod observed_memory;
pub(crate) mod pmp;
mod translation;
pub(crate) use snapshot::validate_core_snapshot_bytes;
#[cfg(test)]
pub(crate) use translation::SoftwareTlbStats;
pub use translation::{PhysicalPermissionChecker, PhysicalPermissionFault};
pub mod trap;
use crate::csr::{hstatus, machine, mstatus, CsrFile};
use crate::decode::{DecodeError, DecodedInstruction, InstructionDecoder, Opcode};
use crate::execute::{ExecuteError, Executor};
use crate::fpu::{Fcsr, Fpr, FpuRegisterFile};
use crate::isa::rv64a::ReservationSet;
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
use crate::physical::{
    PhysicalAccess, PhysicalAccessKind, PhysicalDataAccess, PhysicalRequest, PhysicalWidth,
};
use adapters::{hart_issued_paddr, NoMemory};
pub use adapters::{
    LegacyTypedMemoryAdapter, MemoryAdapter, PhysicalAtomicAdapter, PhysicalMemoryAdapter,
    SharedDataAccess, SharedPhysicalAccess,
};
use anyhow::Result;
pub use debug_mode::DebugCause;
use observation::{ControlFacts, FpCsrAlias, HartTransition, MemoryEffect, MemoryJournal};
use observed_memory::ObservedMemory;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use trap::TrapExtra;
pub use trap::{
    ExceptionCause, InterruptCause, Trap, TrapContext, TrapDelegation, TrapEntryError, TrapHandler,
};

mod config;
mod csr_access;
mod debug_access;
mod exec;
pub(crate) use exec::{topi_value_for_csr, TopLevel};
mod exec_support;
mod state;
pub use state::{
    CoreState, CoreStepOutcome, DebugExecOutcome, DebugMemFault, HartStepOutcome,
    InstructionInProgress, InstructionRetired, PrivilegeMode, SimulatorFailure,
    SimulatorFailureKind, StepOutcome, TrapContinuationPolicy, TrapEntered,
};

/// Explicit caller capability overrides on a Hart, kept separate from resolved
/// effective values so switching between ISA presets preserves explicit overrides
/// even when an override coincides with an intermediate preset's default.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CapabilityOverrides {
    pub(in crate::core) max_paging: Option<crate::isa::MaxPagingMode>,
    pub(in crate::core) pmp_entries: Option<crate::isa::PmpEntries>,
    pub(in crate::core) pointer_masking: Option<bool>,
    pub(in crate::core) svinval: Option<bool>,
    pub(in crate::core) svnapot: Option<bool>,
    pub(in crate::core) svade: Option<bool>,
    pub(in crate::core) svadu: Option<bool>,
    pub(in crate::core) ssstateen: Option<bool>,
    pub(in crate::core) sscofpmf: Option<bool>,
    pub(in crate::core) hypervisor: Option<bool>,
}

/// RISC-V core
pub struct RiscvCore {
    /// Immutable hardware thread ID assigned at construction and preserved
    /// across all resets and host `set_hart_state` edits (ADR-0006 §2.1).
    pub(in crate::core) hart_id: u32,
    /// True when this core belongs to a multi-hart SMP `Machine` (`num_harts > 1`).
    pub(in crate::core) smp_mode: bool,
    /// core state
    pub(in crate::core) state: CoreState,
    /// 指令存储器
    pub(in crate::core) instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// 数据存储器
    pub(in crate::core) data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// Instruction decoder
    pub(in crate::core) decoder: InstructionDecoder,
    /// Executor
    pub(in crate::core) executor: Executor,
    /// Optional raw physical fetch port.  It is separate from the legacy
    /// instruction-memory handle so old callers retain their supplied object.
    pub(in crate::core) instruction_access: Option<SharedPhysicalAccess>,
    /// Optional validated data port for ordinary integer/FP accesses and for
    /// AMO/LR/SC atomic envelopes.  One port object serves both categories
    /// (dev-plan §7.2); cores without it keep the labeled non-conforming
    /// typed adapter route.
    pub(in crate::core) data_access: Option<SharedDataAccess>,
    /// Optional native RAM range whose storage-offset alignment must retain
    /// the legacy typed-memory rejection.  This is set by the native facade;
    /// generic raw targets remain free to accept unaligned physical spans.
    pub(in crate::core) physical_storage_alignment: Option<(u64, usize)>,
    /// Declared guest-physical RAM window `(ram_base, ram_size)` for both
    /// Native and Flat platforms, used by `Zicbo*` and `Zicclsm` pre-checks.
    pub(in crate::core) ram_window: Option<(u64, usize)>,
    /// Optional guest-physical base address of the RAM-backed `tohost` 8-byte word
    /// (`[tohost_paddr .. tohost_paddr + 8)`), excluded from resumable vector stores.
    pub(in crate::core) ram_tohost_window: Option<u64>,
    /// A completion whose effect cannot be established is terminal for this
    /// Hart until the host explicitly resolves/reconstructs the physical
    /// domain.  Keeping the fact here prevents an accidental retry.
    pub(in crate::core) unresolved_physical_access: Option<SimulatorFailure>,
    /// Internal per-call demand/journals, never an external observer callback.
    pub(in crate::core) observation_demand: bool,
    pub(in crate::core) memory_journal: Option<MemoryJournal>,
    pub(in crate::core) gpr_destinations: u32,
    /// Machine-mode synchronous trap handler.
    pub(in crate::core) trap_handler: TrapHandler,
    /// Base address for virtual address translation (loaded ELF base address)
    pub(in crate::core) base_addr: u64,
    /// Verbose output flag
    pub(in crate::core) verbose: bool,
    /// A legal WFI has retired and no top interrupt candidate was pending at
    /// that sample. Privileged specification 20250508 §3.3.3. The next
    /// pre-fetch sample is the wake check.
    pub(in crate::core) wfi_wait: bool,
    pub(in crate::core) debug: debug_mode::HartDebug,
    /// Program-buffer opcode being executed in Debug Mode. While set, the
    /// instruction source is this word, guests traps and counters are bypassed.
    pub(in crate::core) debug_word: Option<u32>,
    /// After a successful fetch, set `haltreq` and keep going. The bit is
    /// sampled only at the next `execute_turn` boundary. A check between
    /// the fetch and retirement would abandon the instruction.
    #[cfg(test)]
    pub(in crate::core) inject_haltreq_after_fetch: bool,
    /// Machine-selected ISA profile, fixed for this Hart's lifetime
    /// (contract D3, §3). It selects IALIGN, `misa`, and compressed decode.
    pub(in crate::core) isa: crate::isa::IsaProfile,
    /// Length of the instruction executing this step, in bytes: 2 for a
    /// compressed instruction, otherwise 4. Links and fall-through add it.
    pub(in crate::core) current_instruction_length: u8,
    /// Lazy direct-mapped cache of pre-decoded basic blocks for the fast path.
    pub(in crate::core) fast_cache: Option<Box<fast::FastBlockCache>>,
    /// Opt-in host-side fast-path diagnostic counters (`None` by default).
    pub(in crate::core) fast_stats: Option<Box<fast_stats::FastPathStats>>,
    /// Native RAM committed-write generation and physical window binding,
    /// present only when the Hart is connected to the native `SimpleMemory`
    /// route (dev-plan D2). Absent on TLM and custom physical-port routes so
    /// those never bypass walks.
    pub(in crate::core) native_ram_tlb: Option<translation::NativeRamTlbBinding>,
    /// Direct handle to native guest RAM so superseded or discarded Hart
    /// reservations release their committed-write watches immediately instead
    /// of lingering in `SimpleMemory`'s watch table.
    pub(in crate::core) native_ram_handle: Option<Arc<Mutex<crate::memory::SimpleMemory>>>,
    /// Hart-owned software TLB for unobserved native RAM execution (dev-plan D2).
    pub(in crate::core) software_tlb: Option<Box<translation::SoftwareTlb>>,
    /// Optional physical-permission checker (e.g., future PMP). `None` means
    /// allow-all with zero runtime overhead on the hot path.
    pub(in crate::core) physical_permission_checker:
        Option<Arc<dyn translation::PhysicalPermissionChecker>>,
    /// Maximum virtual-memory paging mode capability configured on this Hart.
    pub(in crate::core) max_paging_mode: crate::isa::MaxPagingMode,
    /// Configured PMP entry count (`Disabled` = 0 read-only-zero, `Sixteen` = 16 entries at G=0).
    pub(in crate::core) pmp_entries: crate::isa::PmpEntries,
    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled.
    pub(in crate::core) pointer_masking: bool,
    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    pub(in crate::core) svinval: bool,
    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    pub(in crate::core) svnapot: bool,
    pub(in crate::core) svade: bool,
    pub(in crate::core) svadu: bool,
    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    pub(in crate::core) ssstateen: bool,
    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`, `LCOFI`) is enabled.
    pub(in crate::core) sscofpmf: bool,
    /// True when `H` (Hypervisor 1.0) is enabled.
    pub(in crate::core) hypervisor: bool,
    /// Machine-selected AIA mode and GEILEN (construction configuration).
    pub(in crate::core) aia_mode: crate::csr::AiaMode,
    pub(in crate::core) aia_geilen: u8,
    /// Provenance of explicit capability overrides so preset switches retain them.
    pub(in crate::core) capability_overrides: CapabilityOverrides,
    /// Per-Hart extension state owned by the Hart (not `CsrFile`) so base CSR,
    /// AMO, FP, and trap `CoreState::clone()` calls never copy extension state.
    pub(in crate::core) ext_states: Vec<Box<dyn crate::ext::ExtensionState>>,
    /// Pre-step snapshot of the single touched extension state during an observed
    /// turn (`step_transition(true)`), `None` on all unobserved or base turns.
    pub(in crate::core) observed_before_ext: Option<(usize, Box<dyn crate::ext::ExtensionState>)>,
    pub(in crate::core) observed_ext_vrf: Option<Vec<observation::VectorRegisterWrite>>,
    /// Immutable validated pluggable ISA/CSR extension registry (ADR-0005).
    pub(in crate::core) extensions: Option<Arc<crate::ext::ExtensionRegistry>>,
}

mod fast_fp;
mod rva23_mem;
mod snapshot;

pub(in crate::core) struct ExecutedTransition {
    pub(in crate::core) csr_access: Option<crate::csr::CsrAccess>,
    pub(in crate::core) destination: Option<u8>,
    pub(in crate::core) committed_port_store: bool,
}

pub(in crate::core) enum DispatchExecError {
    Execute(ExecuteError),
    HostBackend(&'static str),
}

pub(in crate::core) struct DispatchMemoryConfig<'a> {
    pub(in crate::core) data_access_port: Option<&'a SharedDataAccess>,
    pub(in crate::core) data_mem: &'a Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    pub(in crate::core) base_addr: u64,
    pub(in crate::core) physical_storage_alignment: Option<(u64, usize)>,
    pub(in crate::core) memory_journal: Option<&'a MemoryJournal>,
    pub(in crate::core) data_access: Option<(bool, u64, u64)>,
    pub(in crate::core) translation_delta: Option<u64>,
}

pub(in crate::core) struct RetireContext<'a> {
    pub(in crate::core) decoded: &'a DecodedInstruction,
    pub(in crate::core) pc_before: u64,
    pub(in crate::core) instruction: u32,
    pub(in crate::core) instruction_length: u8,
    pub(in crate::core) pre_store_gen: Option<u64>,
    pub(in crate::core) translated_data_pa: Option<u64>,
    pub(in crate::core) data_access: Option<(bool, u64, u64)>,
    pub(in crate::core) pre_mcountinhibit: u64,
}

#[derive(Clone, Copy)]
pub(in crate::core) enum HypervisorMemOp {
    Load {
        rs1: u8,
        rd: u8,
        width: usize,
        signed: bool,
        is_hlvx: bool,
    },
    Store {
        rs1: u8,
        rs2: u8,
        width: usize,
    },
}

pub(in crate::core) enum SingleStepTlbInvalidation {
    None,
    All,
    Fence,
}

pub(in crate::core) struct SingleStepRetirePlan {
    pub(in crate::core) pc_before: u64,
    pub(in crate::core) instruction: u32,
    pub(in crate::core) instruction_length: u8,
    pub(in crate::core) gpr_destinations: u32,
    pub(in crate::core) explicit_minstret_write: bool,
    pub(in crate::core) explicit_mcycle_write: bool,
    pub(in crate::core) pre_mcountinhibit: u64,
    pub(in crate::core) invalidate_fast_cache: bool,
    pub(in crate::core) tlb_invalidation: SingleStepTlbInvalidation,
    pub(in crate::core) is_lr: bool,
    pub(in crate::core) allow_wfi_wait: bool,
    pub(in crate::core) staged: Option<CoreState>,
}

#[cfg(test)]
thread_local! {
    pub(in crate::core) static VERBOSE_STEP_LOG_CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

#[cfg(test)]
#[path = "retire_tests.rs"]
mod retire_tests;

#[cfg(test)]
#[path = "ext_decouple_tests.rs"]
mod ext_decouple_tests;

#[cfg(test)]
#[path = "supm_tests.rs"]
mod supm_tests;

#[cfg(test)]
#[path = "svinval_svnapot_tests.rs"]
mod svinval_svnapot_tests;

#[cfg(test)]
#[path = "hypervisor_m4b_tests.rs"]
mod hypervisor_m4b_tests;

#[cfg(test)]
#[path = "m6_b_parity_tests.rs"]
mod m6_b_parity_tests;

#[cfg(test)]
#[path = "m6_c_parity_tests.rs"]
mod m6_c_parity_tests;
#[cfg(test)]
#[path = "stateen_sscofpmf_tests.rs"]
mod stateen_sscofpmf_tests;

#[cfg(test)]
#[path = "hypervisor_tests.rs"]
mod hypervisor_tests;

#[cfg(test)]
#[path = "interrupt_selection_tests.rs"]
mod interrupt_selection_tests;

#[cfg(test)]
#[path = "aia_tests.rs"]
mod aia_tests;

pub(in crate::core) enum ExtStoreTracking {
    /// All spans lay inside native RAM and were precisely tracked against TLB and block cache.
    TrackedNativeRam,
    /// Span(s) lay outside native RAM (MMIO/device); no RAM write occurred.
    NonRam,
    /// Native RAM tracking is inactive (observed turn, debug mode, or non-native port).
    Untracked,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_core_initialization() {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let core = RiscvCore::new(mem.clone(), mem);

        assert_eq!(core.state.pc, 0);
        assert_eq!(core.state.regs[0], 0); // x0 always returns 0
        assert_eq!(core.state.privilege, PrivilegeMode::Machine);
    }

    #[test]
    fn test_core_reset() {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let mut core = RiscvCore::new(mem.clone(), mem);

        core.state.pc = 0x100;
        core.state.regs[1] = 42;

        core.reset(0x200, 0x80000000);

        assert_eq!(core.state.pc, 0x200);
        assert_eq!(core.state.regs[1], 0); // regs cleared after reset
    }

    #[test]
    fn test_memory_adapter_va_to_pa() {
        let mut mem = SimpleMemory::new(0x10000);
        let base_addr = 0x80000000u64;

        // Write to physical address 0x100 using raw memory
        mem.write_dword(0x100, 0x12345678).unwrap();

        // Create adapter and read from virtual address
        let adapter = MemoryAdapter::new(&mut mem, base_addr);

        // Read from virtual address 0x80000100
        // VA 0x80000100 -> PA 0x100
        let value = adapter.read_dword(0x80000100).unwrap();
        assert_eq!(value, 0x12345678);
    }

    #[test]
    fn test_memory_adapter_different_base() {
        let mut mem = SimpleMemory::new(0x10000);
        let base_addr = 0x40000000u64;

        // Write to physical address 0x200
        mem.write_dword(0x200, 0xDEADBEEF).unwrap();

        let adapter = MemoryAdapter::new(&mut mem, base_addr);

        // Read from virtual address 0x40000200
        let value = adapter.read_dword(0x40000200).unwrap();
        assert_eq!(value, 0xDEADBEEF);
    }

    #[test]
    fn test_memory_adapter_byte_access() {
        let mut mem = SimpleMemory::new(0x1000);
        let base_addr = 0x80000000u64;

        // Write byte to physical address 0x50
        mem.write_byte(0x50, 0xAB).unwrap();

        let adapter = MemoryAdapter::new(&mut mem, base_addr);

        // Read from virtual address 0x80000050
        let value = adapter.read_byte(0x80000050).unwrap();
        assert_eq!(value, 0xAB);
    }

    /// §7 item 3 negative mutation. `haltreq` becomes set after the fetch and
    /// before decode. Accepting it there enters Debug Mode instead of retiring
    /// `addi`, leaves `x1` clear, and stores `dpc` at the interrupted PC.
    #[test]
    fn haltreq_after_fetch_does_not_abandon_the_instruction() {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        mem.lock().unwrap().write_word(0, 0x0010_0093).unwrap();
        let mut core = RiscvCore::new(mem.clone(), mem);
        core.reset(0, 0);
        core.inject_haltreq_after_fetch = true;

        match core.step_outcome() {
            StepOutcome::InstructionRetired(_) => {}
            other => panic!("haltreq was accepted mid-instruction: {other:?}"),
        }
        assert_eq!(core.state().regs[1], 1, "addi did not retire");
        assert_eq!(core.state().pc, 4);
        assert!(!core.in_debug_mode());
        assert!(core.haltreq());
        assert_eq!(core.state().csr.minstret_value(), 1);

        match core.step_outcome() {
            StepOutcome::DebugHalted {
                cause: DebugCause::HaltReq,
                completed_turn: false,
            } => {}
            other => panic!("the next boundary did not halt: {other:?}"),
        }
        assert_eq!(
            core.dpc(),
            4,
            "dpc is the instruction after the one that retired"
        );
        assert_ne!(
            core.dpc(),
            0,
            "haltreq must not abandon the interrupted addi"
        );
        assert_eq!(core.state().csr.minstret_value(), 1);
    }

    #[test]
    fn observed_and_unobserved_single_step_produce_identical_architectural_state() {
        use crate::peripherals::Uart16550;
        use crate::physical::ValidatedPhysicalAccess;
        use crate::platform::SystemBus;

        const PROGRAM: &[u32] = &[
            0x00a0_0093, // addi x1, x0, 10
            0x0140_0113, // addi x2, x0, 20
            0x0020_8033, // add x0, x1, x2 (x0 stays 0)
            0x0220_81b3, // mul x3, x1, x2 (x3 = 200)
            0x0020_8463, // beq x1, x2, +8 (untaken)
            0x0010_8463, // beq x1, x1, +8 (taken)
            0x0000_0013, // nop (skipped)
            0x0000_1237, // lui x4, 1 (x4 = 0x1000)
            0x0032_3023, // sd x3, 0(x4)
            0x0002_3283, // ld x5, 0(x4)
            0x0002_3087, // fld f1, 0(x4)
            0x0210_8153, // fadd.d f2, f1, f1
            0x0022_3427, // fsd f2, 8(x4)
            0x3403_d373, // csrrwi x6, mscratch, 7
            0xb020_23f3, // csrrs x7, minstret, x0
            0x0000_100f, // fence.i
            0x0080_046f, // jal x8, +8
            0x0000_0013, // nop (skipped)
            0x0000_0073, // ecall (traps to mtvec=0x800, then mret returns to +4)
            0x0012_2483, // lw x9, 1(x4) (misaligned load trap)
            0xffff_ffff, // illegal instruction trap
        ];

        fn init_memory(mem: &mut SimpleMemory) {
            for (idx, &word) in PROGRAM.iter().enumerate() {
                mem.write_word((idx * 4) as u64, word).unwrap();
            }
            // Trap handler at 0x800: advance mepc by 4 using x31 and mret.
            mem.write_word(0x800, 0x3410_2ff3).unwrap();
            mem.write_word(0x804, 0x004f_8f93).unwrap();
            mem.write_word(0x808, 0x341f_9073).unwrap();
            mem.write_word(0x80c, 0x3020_0073).unwrap();
        }

        fn init_core(core: &mut RiscvCore) {
            core.set_isa_profile(crate::isa::IsaProfile::Rv64imafdc)
                .unwrap();
            core.reset(0, 0);
            let mstatus = core.state().csr.mstatus() | crate::csr::mstatus::FS_INITIAL;
            core.state_mut().csr.set_mstatus(mstatus);
            core.state_mut()
                .csr
                .write(crate::csr::machine::MTVEC, 0x800)
                .unwrap();
        }

        fn make_port_core() -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
            let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
            init_memory(&mut ram.lock().unwrap());
            let uart = Arc::new(Mutex::new(Uart16550::new(0x1000_0000)));
            let bus = Arc::new(Mutex::new(SystemBus::new(ram.clone(), uart, 0, 0x4000)));
            let port = || {
                Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
                    SystemBus::physical_backend(bus.clone()),
                )))
            };
            let mut core =
                RiscvCore::new_with_physical_ports(bus.clone(), bus.clone(), port(), port());
            init_core(&mut core);
            (core, ram)
        }

        fn make_legacy_core() -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
            let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
            init_memory(&mut ram.lock().unwrap());
            let mut core = RiscvCore::new(ram.clone(), ram.clone());
            init_core(&mut core);
            (core, ram)
        }

        fn assert_step_parity(
            mut observed: RiscvCore,
            obs_ram: Arc<Mutex<SimpleMemory>>,
            mut plain: RiscvCore,
            plain_ram: Arc<Mutex<SimpleMemory>>,
        ) {
            for step in 0..32 {
                let obs_turn = observed.step_transition(true);
                let plain_turn = plain.step_transition(false);
                assert!(
                    obs_turn.observation.is_some(),
                    "step {step}: expected Some(Observation)"
                );
                assert!(
                    plain_turn.observation.is_none(),
                    "step {step}: expected None observation"
                );
                assert_eq!(obs_turn.outcome, plain_turn.outcome, "step {step} outcome");
                assert_eq!(obs_turn.control, plain_turn.control, "step {step} control");
                assert_eq!(observed.state().pc, plain.state().pc, "step {step} pc");
                assert_eq!(
                    observed.state().regs,
                    plain.state().regs,
                    "step {step} regs"
                );
                assert_eq!(
                    observed.state().privilege,
                    plain.state().privilege,
                    "step {step} privilege"
                );
                assert_eq!(
                    observed.state().fcsr.read(),
                    plain.state().fcsr.read(),
                    "step {step} fcsr"
                );
                for f in 0..32 {
                    assert_eq!(
                        observed.state().fpr.read(f).bits(),
                        plain.state().fpr.read(f).bits(),
                        "step {step} f{f}"
                    );
                }
                for addr in [
                    crate::csr::machine::MSTATUS,
                    crate::csr::machine::MSCRATCH,
                    crate::csr::machine::MEPC,
                    crate::csr::machine::MCAUSE,
                    crate::csr::machine::MTVAL,
                    crate::csr::machine::MINSTRET,
                    crate::csr::machine::MCYCLE,
                ] {
                    assert_eq!(
                        observed.state().csr.read(addr),
                        plain.state().csr.read(addr),
                        "step {step} csr {addr:#x}"
                    );
                }
                assert_eq!(
                    obs_ram.lock().unwrap().read_dword(0x1008).unwrap(),
                    plain_ram.lock().unwrap().read_dword(0x1008).unwrap(),
                    "step {step} ram[0x1008]"
                );
            }
            assert_eq!(observed.state().regs[3], 200);
            assert_eq!(observed.state().regs[5], 200);
            assert_eq!(observed.state().regs[6], 0);
            assert_eq!(
                observed
                    .state()
                    .csr
                    .read(crate::csr::machine::MSCRATCH)
                    .unwrap(),
                7
            );
            assert_eq!(observed.state().regs[0], 0);
            assert_eq!(
                obs_ram.lock().unwrap().read_dword(0x1008).unwrap(),
                400,
                "fadd.d of subnormal bit patterns 200 + 200 yields 400"
            );
        }

        let (obs_port, obs_port_ram) = make_port_core();
        let (plain_port, plain_port_ram) = make_port_core();
        assert_step_parity(obs_port, obs_port_ram, plain_port, plain_port_ram);

        let (obs_leg, obs_leg_ram) = make_legacy_core();
        let (plain_leg, plain_leg_ram) = make_legacy_core();
        assert_step_parity(obs_leg, obs_leg_ram, plain_leg, plain_leg_ram);
    }
}
