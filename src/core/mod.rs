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

/// RISC-V privilege mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeMode {
    User = 0,
    Supervisor = 1,
    Machine = 3,
}

/// Continuation selected for a completed synchronous trap boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapContinuationPolicy {
    /// Consume the trap fact at the Runner boundary and execute the guest
    /// handler from the selected trap vector on the next turn.
    ContinueToGuestHandler,
}

/// Facts for one retired guest instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionRetired {
    /// Architectural PC before the instruction.
    pub pc: u64,
    /// Architectural PC after retirement.
    pub next_pc: u64,
    /// Instruction bits fetched by the Hart: the original 16-bit parcel for
    /// a compressed instruction, never its 32-bit expansion (contract D7).
    pub instruction: u32,
    /// Retired instruction length in bytes: 2 or 4 (contract D7).
    pub instruction_length: u8,
    /// Privilege in which the instruction started.
    pub privilege: PrivilegeMode,
    /// Privilege after retirement (different for a legal `MRET`).
    pub next_privilege: PrivilegeMode,
    /// Authoritative retirement counter after this boundary.
    pub minstret: u64,
    /// Whether this instruction explicitly wrote `minstret`.
    pub explicit_minstret_write: bool,
}

/// Facts for one non-terminal slice of a bounded resumable vector instruction
/// (ADR-0001 2026-12-10 amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionInProgress {
    /// Architectural PC (unchanged across the slice).
    pub pc: u64,
    /// Instruction bits fetched by the Hart.
    pub instruction: u32,
    /// Instruction length in bytes (`2` or `4`).
    pub instruction_length: u8,
    /// Privilege in which the slice executed.
    pub privilege: PrivilegeMode,
    /// Authoritative `minstret` value (unincremented on this slice).
    pub minstret: u64,
}

/// Facts for one completed trap entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrapEntered {
    /// Architectural exception or interrupt cause.
    pub cause: Trap,
    /// PC of the faulting or interrupted instruction, or the faulting fetch.
    pub faulting_pc: u64,
    /// Diagnostic value committed to `mtval`.
    pub mtval: u64,
    /// Trap-vector target after entry.
    pub vector_pc: u64,
    /// Privilege before trap entry.
    pub source_privilege: PrivilegeMode,
    /// Privilege selected to handle the trap.
    pub handler_privilege: PrivilegeMode,
    /// Explicit continuation policy consumed by the Runner.
    pub continuation: TrapContinuationPolicy,
    /// Instruction bits when fetch/decode made them available: the original
    /// 16-bit parcel for a compressed instruction (contract D7).
    pub instruction: Option<u32>,
    /// Length in bytes of `instruction`, 2 or 4 when it is present.
    pub instruction_length: Option<u8>,
}

/// Typed simulator-side failure.  This is never converted into guest trap
/// state; the Runner reports it as an execution error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatorFailureKind {
    /// A host lock, allocation, or backend resource prevented completion.
    HostBackend,
    /// The encoding is legal for the profile but this implementation does not
    /// support that operation yet.
    UnsupportedLegalInstruction,
    /// The Hart or adapter violated an internal invariant.
    Invariant,
}

/// Facts for a step that could not complete architecturally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatorFailure {
    /// PC at the start of the failed turn.
    pub pc: u64,
    /// Typed failure class.
    pub kind: SimulatorFailureKind,
    /// Diagnostic context for the Runner/frontend.
    pub message: String,
}

/// One and only one semantic Hart-step outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// One guest instruction retired exactly once.
    InstructionRetired(InstructionRetired),
    /// One non-terminal slice of a resumable vector instruction committed forward progress
    /// (`vstart` updated, `PC` unchanged, zero retirements).
    InstructionInProgress(InstructionInProgress),
    /// Architectural trap entry completed; no instruction retired.
    TrapEntered(TrapEntered),
    /// The Hart could not complete an architectural operation.
    SimulatorFailure(SimulatorFailure),
    /// A retired WFI is waiting. No instruction retired on this call.
    Waiting,
    /// The Hart is in Debug Mode.
    ///
    /// `completed_turn` is true only when this call retired an instruction or
    /// took a trap and then entered (single-step). A `haltreq` entry, an
    /// `ebreak` entry, and a call that finds the Hart already halted are not
    /// completed turns: `mtime`, `mcycle`, `minstret`, and
    /// `ExecutionResult.cycles` stay put (Debug 1.0 `dcsr.stopcount` /
    /// `stoptime`, privileged §3.1.10, contract D9).
    DebugHalted {
        cause: DebugCause,
        /// This call completed one Hart turn before the entry.
        completed_turn: bool,
    },
}

/// A debugger physical access failed without trapping.
///
/// Debug Spec 1.0 §3.7.1.3 maps an M-mode exception to `abstractcs.cmderr` 3.
/// `Misaligned` is the failure an M-mode load or store would report as an
/// address-misaligned exception (contract D15). `AccessFault` is every other
/// rejection of that M-mode access, including an unmapped address, a missing
/// data port, and a width the target refuses. `Other` is a simulator fault
/// (Debug Spec 1.0 §3.14 `cmderr` 7): a backend, protocol, or unknown
/// completion, or a poisoned data-port lock. Those are not M-mode exceptions.
/// An unknown completion may already have changed target state, which
/// `cmderr` 3 would report as not having happened.
/// Result of one program-buffer instruction. Not a guest retirement or trap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugExecOutcome {
    /// The instruction completed.
    Completed,
    /// EBREAK ended the buffer successfully.
    Ebreak,
    /// An exception stopped the buffer (`cmderr=3`). Guest trap state is unchanged.
    Exception,
    /// Host or backend failure, including unknown physical completion.
    Failure(SimulatorFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugMemFault {
    /// `addr` is not a multiple of `size`. Checked before the data port.
    Misaligned,
    /// The physical data port is absent or the target rejected the access.
    AccessFault,
    /// The host could not complete the access, or cannot say whether it did.
    Other,
}

/// Descriptive aliases for callers that name the boundary after the Hart/core.
pub type HartStepOutcome = StepOutcome;
pub type CoreStepOutcome = StepOutcome;

/// RISC-V core state (RV64I)
#[derive(Debug, Clone)]
pub struct CoreState {
    /// 程序计数器 (64-bit for RV64)
    pub pc: u64,
    /// General purpose registers x0-x31 (64-bit for RV64)
    pub regs: [u64; 32],
    /// privilege mode
    pub privilege: PrivilegeMode,
    /// Hypervisor virtualization state (`V` bit: `false` = M/HS/U, `true` = VS/VU).
    pub virtualized: bool,
    /// CSR file
    pub csr: CsrFile,
    /// FPU register file (f0-f31)
    pub fpr: FpuRegisterFile,
    /// FCSR (Floating-Point Control and Status Register)
    pub fcsr: Fcsr,
    /// Track if last instruction was a taken branch (used to skip pc += 4)
    pub branch_taken: bool,
    /// Length in bytes of the instruction the Hart is executing (2 or 4).
    /// JAL/JALR link `pc + length` under the selected profile (contract D5).
    /// Architectural code outside a Hart step always sees 4.
    pub instruction_length: u8,
    /// The Hart's single atomic reservation record (dev-plan §5.4, C16/C23).
    ///
    /// A successful LR replaces it, an executed SC consumes it, and reset or
    /// image reload clears it because both install a fresh `CoreState`.  The
    /// record keys the exact reserved byte span by the address issued at the
    /// Hart's access route plus the LR-time committed-write snapshot.
    pub reservation: Option<ReservationSet>,
}

impl Default for CoreState {
    fn default() -> Self {
        Self {
            pc: 0x0000_0000_0000_0000,
            regs: [0; 32],
            privilege: PrivilegeMode::Machine,
            virtualized: false,
            csr: CsrFile::default(),
            fpr: FpuRegisterFile::new(),
            fcsr: Fcsr::new(),
            branch_taken: false,
            instruction_length: 4,
            reservation: None,
        }
    }
}

impl CoreState {
    /// Effective privilege for explicit data accesses (`mstatus.MPRV=1` in M-mode adopts `MPP`).
    #[inline]
    pub(crate) fn effective_data_privilege(&self) -> PrivilegeMode {
        let status = self.csr.mstatus();
        if self.privilege == PrivilegeMode::Machine && (status & mstatus::MPRV) != 0 {
            match (status >> mstatus::MPP_SHIFT) & 0b11 {
                0 => PrivilegeMode::User,
                1 => PrivilegeMode::Supervisor,
                _ => PrivilegeMode::Machine,
            }
        } else {
            self.privilege
        }
    }

    /// Synchronizes `self.csr`'s mirrored privilege and virtualization flags from
    /// `self.privilege` and `self.virtualized`. When `H` is disabled, preserves
    /// any caller-supplied `self.csr` privilege (existing non-H component tests)
    /// and clears virtualization; when `H` is enabled, updates privilege before
    /// virtualization so `PrivilegeMode::Machine` always forces `V = false`.
    pub fn sync_csr_mode(&mut self) {
        if !self.csr.hypervisor() {
            self.virtualized = false;
            self.csr.set_virtualized(false);
            return;
        }
        self.csr.set_privilege(self.privilege);
        self.csr.set_virtualized(self.virtualized);
        if self.privilege == PrivilegeMode::Machine {
            self.virtualized = false;
        }
    }

    /// True when the Hypervisor extension is enabled and explicit data accesses
    /// execute under guest virtualization (`V == 1`, or M-mode `MPRV=1 && MPP!=M && MPV=1`).
    #[inline]
    pub(crate) fn effective_data_virtualized(&self) -> bool {
        if !self.csr.hypervisor() {
            return false;
        }
        if self.privilege != PrivilegeMode::Machine {
            return self.virtualized;
        }
        let status = self.csr.mstatus();
        let mpp = (status >> mstatus::MPP_SHIFT) & 0b11;
        (status & mstatus::MPRV) != 0 && mpp != 0b11 && (status & mstatus::MPV) != 0
    }

    #[inline]
    fn is_effective_paged_in_mode(&self, priv_mode: PrivilegeMode, virtualized: bool) -> bool {
        if priv_mode == PrivilegeMode::Machine {
            return false;
        }
        // Pointer masking sign-extends only when stage-1 (`satp` / `vsatp`) translation is paged;
        // when `vsatp == Bare` (even with G-stage `hgatp` paged), addresses are guest-physical
        // and must be zero-extended (Privileged ISA Zpm §17.1).
        translation::PagingMode::from_satp_capped(
            self.csr.satp_for_virtualized(virtualized),
            self.csr.max_paging_mode(),
        )
        .is_paged()
    }

    /// Applies ratified pointer masking (`Smnpm`/`Ssnpm`/`Supm`) to an explicit data
    /// virtual address according to the effective data privilege and its active
    /// translation mode (`Bare` zero-extends; paged `Sv39`/`Sv48`/`Sv57` sign-extends).
    #[inline]
    pub(crate) fn mask_data_address(&self, addr: u64) -> u64 {
        if !self.csr.pointer_masking() {
            return addr;
        }
        let data_priv = self.effective_data_privilege();
        let data_v = self.effective_data_virtualized();
        let pmlen = self.csr.effective_data_pmlen_in_mode(data_priv, data_v);
        if pmlen == 0 {
            return addr;
        }
        let paged = self.is_effective_paged_in_mode(data_priv, data_v);
        translation::apply_pointer_mask(addr, pmlen, paged)
    }

    /// Applies pointer masking for `hlv.*`/`hlvx.*`/`hsv.*` according to
    /// `hstatus.HUPMM` (in U-mode with `HU=1`) or `henvcfg.PMM`/`senvcfg.PMM`
    /// selected by `hstatus.SPVP` (in M/HS-mode).
    #[inline]
    pub(crate) fn mask_hypervisor_data_address(&self, addr: u64) -> u64 {
        if !self.csr.pointer_masking() {
            return addr;
        }
        let pmlen = self.csr.effective_hlv_pmlen(self.privilege);
        if pmlen == 0 {
            return addr;
        }
        let spvp_priv = if (self.csr.hstatus() & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        let paged = self.is_effective_paged_in_mode(spvp_priv, true);
        translation::apply_pointer_mask(addr, pmlen, paged)
    }

    /// The selected profile has architectural floating-point state.
    fn fp_state_enabled(&self) -> bool {
        self.csr.has_fp()
    }

    /// The D6 legality rule for `fflags`/`frm`/`fcsr`.
    ///
    /// The three CSRs exist only under an FP profile.  Under an FP profile
    /// every access is illegal-instruction while `mstatus.FS` is Off.
    fn check_fp_csr(&self, addr: u16) -> Result<(), crate::csr::CsrError> {
        use crate::csr::CsrError;
        if !self.fp_state_enabled() {
            return Err(CsrError::InvalidAddress(addr));
        }
        if !self.csr.fp_state_not_off() {
            return Err(CsrError::FpStateDisabled(addr));
        }
        Ok(())
    }

    /// Read `fflags`, `frm` or `fcsr` out of the single architectural `fcsr`
    /// (contract D5).  Reserved `fcsr` bits read zero.
    pub(crate) fn read_fp_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.check_fp_csr(addr)?;
        self.fp_csr_value(addr)
            .ok_or(crate::csr::CsrError::InvalidAddress(addr))
    }

    /// Write `fflags`, `frm` or `fcsr`, then set `mstatus.FS` to Dirty
    /// (contract D5/D6).  The caller decides whether the operation writes.
    pub(crate) fn write_fp_csr(
        &mut self,
        addr: u16,
        value: u64,
    ) -> Result<(), crate::csr::CsrError> {
        use crate::csr::unprivileged;
        self.check_fp_csr(addr)?;
        if !self.set_fp_csr_value(addr, value) {
            return Err(crate::csr::CsrError::InvalidAddress(addr));
        }
        // Contract D9: pinned Spike logs the underlying CSRs, so an `fcsr`
        // write is both an `frm` and an `fflags` write, and an equal-value
        // write is still a write.
        let (flags, frm) = (
            u64::from(self.fcsr.flags_bits()),
            u64::from(self.fcsr.frm_bits()),
        );
        match addr {
            unprivileged::FFLAGS => self.csr.observe_fp_csr_write(FpCsrAlias::Fflags, flags),
            unprivileged::FRM => self.csr.observe_fp_csr_write(FpCsrAlias::Frm, frm),
            _ => {
                self.csr.observe_fp_csr_write(FpCsrAlias::Fflags, flags);
                self.csr.observe_fp_csr_write(FpCsrAlias::Frm, frm);
            }
        }
        // D6: an instruction that writes `fflags`/`frm`/`fcsr` sets FS to
        // Dirty.  CSRRW/CSRRWI always write; CSRRS/CSRRC with rs1=x0 and
        // CSRRSI/CSRRCI with a zero immediate never reach this method.
        self.mark_fs_dirty();
        Ok(())
    }

    /// The architectural value of the three floating-point CSRs, without the
    /// profile or `mstatus.FS` legality check.  `None` for any other address.
    fn fp_csr_value(&self, addr: u16) -> Option<u64> {
        use crate::csr::unprivileged;
        match addr {
            unprivileged::FFLAGS => Some(u64::from(self.fcsr.flags_bits())),
            unprivileged::FRM => Some(u64::from(self.fcsr.frm_bits())),
            unprivileged::FCSR => Some(u64::from(self.fcsr.read())),
            _ => None,
        }
    }

    /// Store the architectural `fflags`, `frm` or `fcsr` bits without the
    /// legality check and without the D6 FS-Dirty side effect.  Returns
    /// whether `addr` is one of the three.
    fn set_fp_csr_value(&mut self, addr: u16, value: u64) -> bool {
        use crate::csr::unprivileged;
        match addr {
            unprivileged::FFLAGS => self.fcsr.write_flags_bits(value as u8),
            unprivileged::FRM => self.fcsr.write_frm_bits(value as u8),
            unprivileged::FCSR => self.fcsr.write(value as u32),
            _ => return false,
        }
        true
    }

    /// Set `mstatus.FS` (and `vsstatus.FS` when `V=1`) to Dirty as a Hart-owned transition (contract D6).
    pub(crate) fn mark_fs_dirty(&mut self) {
        self.csr.mark_fs_dirty();
    }
}

/// Explicit caller capability overrides on a Hart, kept separate from resolved
/// effective values so switching between ISA presets preserves explicit overrides
/// even when an override coincides with an intermediate preset's default.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CapabilityOverrides {
    max_paging: Option<crate::isa::MaxPagingMode>,
    pmp_entries: Option<crate::isa::PmpEntries>,
    pointer_masking: Option<bool>,
    svinval: Option<bool>,
    svnapot: Option<bool>,
    svade: Option<bool>,
    svadu: Option<bool>,
    ssstateen: Option<bool>,
    sscofpmf: Option<bool>,
    hypervisor: Option<bool>,
}

/// RISC-V core
pub struct RiscvCore {
    /// Immutable hardware thread ID assigned at construction and preserved
    /// across all resets and host `set_hart_state` edits (ADR-0006 §2.1).
    hart_id: u32,
    /// True when this core belongs to a multi-hart SMP `Machine` (`num_harts > 1`).
    smp_mode: bool,
    /// core state
    state: CoreState,
    /// 指令存储器
    instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// 数据存储器
    data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// Instruction decoder
    decoder: InstructionDecoder,
    /// Executor
    executor: Executor,
    /// Optional raw physical fetch port.  It is separate from the legacy
    /// instruction-memory handle so old callers retain their supplied object.
    instruction_access: Option<SharedPhysicalAccess>,
    /// Optional validated data port for ordinary integer/FP accesses and for
    /// AMO/LR/SC atomic envelopes.  One port object serves both categories
    /// (dev-plan §7.2); cores without it keep the labeled non-conforming
    /// typed adapter route.
    data_access: Option<SharedDataAccess>,
    /// Optional native RAM range whose storage-offset alignment must retain
    /// the legacy typed-memory rejection.  This is set by the native facade;
    /// generic raw targets remain free to accept unaligned physical spans.
    physical_storage_alignment: Option<(u64, usize)>,
    /// Declared guest-physical RAM window `(ram_base, ram_size)` for both
    /// Native and Flat platforms, used by `Zicbo*` and `Zicclsm` pre-checks.
    ram_window: Option<(u64, usize)>,
    /// Optional guest-physical base address of the RAM-backed `tohost` 8-byte word
    /// (`[tohost_paddr .. tohost_paddr + 8)`), excluded from resumable vector stores.
    ram_tohost_window: Option<u64>,
    /// A completion whose effect cannot be established is terminal for this
    /// Hart until the host explicitly resolves/reconstructs the physical
    /// domain.  Keeping the fact here prevents an accidental retry.
    unresolved_physical_access: Option<SimulatorFailure>,
    /// Internal per-call demand/journals, never an external observer callback.
    observation_demand: bool,
    memory_journal: Option<MemoryJournal>,
    gpr_destinations: u32,
    /// Machine-mode synchronous trap handler.
    trap_handler: TrapHandler,
    /// Base address for virtual address translation (loaded ELF base address)
    base_addr: u64,
    /// Verbose output flag
    verbose: bool,
    /// A legal WFI has retired and `mip & mie` was zero at that sample.
    /// Privileged specification 20250508 §3.3.3. The next pre-fetch sample
    /// is the wake check.
    wfi_wait: bool,
    debug: debug_mode::HartDebug,
    /// Program-buffer opcode being executed in Debug Mode. While set, the
    /// instruction source is this word, guests traps and counters are bypassed.
    debug_word: Option<u32>,
    /// After a successful fetch, set `haltreq` and keep going. The bit is
    /// sampled only at the next `execute_turn` boundary. A check between
    /// the fetch and retirement would abandon the instruction.
    #[cfg(test)]
    inject_haltreq_after_fetch: bool,
    /// Machine-selected ISA profile, fixed for this Hart's lifetime
    /// (contract D3, §3). It selects IALIGN, `misa`, and compressed decode.
    isa: crate::isa::IsaProfile,
    /// Length of the instruction executing this step, in bytes: 2 for a
    /// compressed instruction, otherwise 4. Links and fall-through add it.
    current_instruction_length: u8,
    /// Lazy direct-mapped cache of pre-decoded basic blocks for the fast path.
    fast_cache: Option<Box<fast::FastBlockCache>>,
    /// Opt-in host-side fast-path diagnostic counters (`None` by default).
    fast_stats: Option<Box<fast_stats::FastPathStats>>,
    /// Native RAM committed-write generation and physical window binding,
    /// present only when the Hart is connected to the native `SimpleMemory`
    /// route (dev-plan D2). Absent on TLM and custom physical-port routes so
    /// those never bypass walks.
    native_ram_tlb: Option<translation::NativeRamTlbBinding>,
    /// Direct handle to native guest RAM so superseded or discarded Hart
    /// reservations release their committed-write watches immediately instead
    /// of lingering in `SimpleMemory`'s watch table.
    native_ram_handle: Option<Arc<Mutex<crate::memory::SimpleMemory>>>,
    /// Hart-owned software TLB for unobserved native RAM execution (dev-plan D2).
    software_tlb: Option<Box<translation::SoftwareTlb>>,
    /// Optional physical-permission checker (e.g., future PMP). `None` means
    /// allow-all with zero runtime overhead on the hot path.
    physical_permission_checker: Option<Arc<dyn translation::PhysicalPermissionChecker>>,
    /// Maximum virtual-memory paging mode capability configured on this Hart.
    max_paging_mode: crate::isa::MaxPagingMode,
    /// Configured PMP entry count (`Disabled` = 0 read-only-zero, `Sixteen` = 16 entries at G=0).
    pmp_entries: crate::isa::PmpEntries,
    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled.
    pointer_masking: bool,
    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    svinval: bool,
    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    svnapot: bool,
    svade: bool,
    svadu: bool,
    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    ssstateen: bool,
    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`, `LCOFI`) is enabled.
    sscofpmf: bool,
    /// True when `H` (Hypervisor 1.0) is enabled.
    hypervisor: bool,
    /// Provenance of explicit capability overrides so preset switches retain them.
    capability_overrides: CapabilityOverrides,
    /// Per-Hart extension state owned by the Hart (not `CsrFile`) so base CSR,
    /// AMO, FP, and trap `CoreState::clone()` calls never copy extension state.
    ext_states: Vec<Box<dyn crate::ext::ExtensionState>>,
    /// Pre-step snapshot of the single touched extension state during an observed
    /// turn (`step_transition(true)`), `None` on all unobserved or base turns.
    observed_before_ext: Option<(usize, Box<dyn crate::ext::ExtensionState>)>,
    observed_ext_vrf: Option<Vec<observation::VectorRegisterWrite>>,
    /// Immutable validated pluggable ISA/CSR extension registry (ADR-0005).
    extensions: Option<Arc<crate::ext::ExtensionRegistry>>,
}

impl RiscvCore {
    /// Create a core over legacy typed `MemoryInterface` handles.
    ///
    /// AMO/LR/SC use the typed read/write compatibility route here, which is a
    /// labeled non-conforming adapter: it cannot provide indivisible physical
    /// envelopes or committed-write visibility. Standard facades install
    /// validated physical ports instead.
    ///
    /// The raw compatibility constructors stay `rv64ima` by explicit
    /// selection (contract D2); the Machine-level `rv64imafdc` default does
    /// not reach this path. The selected profile's CSR state (`misa`,
    /// `epc_ialign32`, FP enablement) is installed at construction, not only
    /// after `reset()`.
    pub fn new(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    ) -> Self {
        let mut core = Self {
            hart_id: 0,
            smp_mode: false,
            state: CoreState::default(),
            instruction_mem,
            data_mem,
            decoder: InstructionDecoder::new(),
            executor: Executor::new(),
            instruction_access: None,
            data_access: None,
            physical_storage_alignment: None,
            ram_window: None,
            ram_tohost_window: None,
            unresolved_physical_access: None,
            observation_demand: false,
            memory_journal: None,
            gpr_destinations: 0,
            trap_handler: TrapHandler::new(),
            base_addr: 0,
            verbose: false,
            wfi_wait: false,
            debug: debug_mode::HartDebug::default(),
            debug_word: None,
            #[cfg(test)]
            inject_haltreq_after_fetch: false,
            // The compatibility default before set_isa_profile below runs;
            // the explicit assignment is what makes the selection explicit.
            isa: crate::isa::IsaProfile::Rv64ima,
            current_instruction_length: 4,
            fast_cache: None,
            fast_stats: None,
            native_ram_tlb: None,
            native_ram_handle: None,
            software_tlb: None,
            physical_permission_checker: None,
            max_paging_mode: crate::isa::MaxPagingMode::Sv39,
            pmp_entries: crate::isa::PmpEntries::Disabled,
            pointer_masking: false,
            svinval: false,
            svnapot: false,
            svade: false,
            svadu: false,
            ssstateen: false,
            sscofpmf: false,
            hypervisor: false,
            capability_overrides: CapabilityOverrides::default(),
            ext_states: Vec::new(),
            observed_before_ext: None,
            observed_ext_vrf: None,
            extensions: None,
        };
        let _ = core.set_isa_profile(crate::isa::IsaProfile::Rv64ima);
        core
    }

    /// Attaches the native RAM committed-write generation handle and
    /// guest-physical RAM window `(ram_base, ram_size)` so the Hart enables
    /// its software TLB on unobserved native RAM turns (dev-plan D2).
    pub(crate) fn enable_native_ram_tlb(
        &mut self,
        ram_write_gen: Arc<std::sync::atomic::AtomicU64>,
        ram_base: u64,
        ram_size: usize,
    ) {
        let write_gen = ram_write_gen.load(std::sync::atomic::Ordering::Acquire);
        let csr_epoch = self.state.csr.translation_epoch();
        let satp = self.state.csr.satp();
        let mstatus_ctrl = self.state.csr.mstatus() & mstatus::TRANSLATION_CONTROL_MASK;
        let svpbmt_enabled = self.state.csr.svpbmt_enabled();
        let svnapot_enabled = self.state.csr.svnapot();
        self.native_ram_tlb = Some(translation::NativeRamTlbBinding {
            write_gen: ram_write_gen,
            ram_base,
            ram_size,
        });
        self.software_tlb = Some(Box::new(translation::SoftwareTlb::with_epochs(
            write_gen,
            csr_epoch,
            satp,
            mstatus_ctrl,
            svpbmt_enabled,
            svnapot_enabled,
        )));
        self.sync_software_tlb();
    }

    /// Attaches the native `SimpleMemory` backing handle so superseded or
    /// cleared reservations release their watched spans in O(1).
    pub(crate) fn attach_native_ram_handle(
        &mut self,
        ram: Arc<Mutex<crate::memory::SimpleMemory>>,
    ) {
        self.native_ram_handle = Some(ram);
    }

    pub(crate) fn release_ram_reservation_span(
        &self,
        span: crate::physical::PhysicalSpan,
        snapshot: &crate::physical::CommittedWriteSnapshot,
    ) {
        let Some(ram) = self.native_ram_handle.as_ref() else {
            return;
        };
        let ram_base = self
            .native_ram_tlb
            .as_ref()
            .map(|b| b.ram_base)
            .unwrap_or(self.base_addr);
        let guest_pa = span.paddr.wrapping_add(self.base_addr);
        let Some(offset) = guest_pa.checked_sub(ram_base) else {
            return;
        };
        if let Ok(guard) = ram.lock() {
            guard.release_reservation_snapshot_for_hart(
                self.hart_id,
                offset,
                span.width.bytes(),
                snapshot.as_bytes(),
            );
        }
    }

    /// Returns this Hart's immutable architectural `mhartid` (`u32`).
    #[inline]
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }

    /// Enables or disables SMP mode (`num_harts > 1`) on this Hart.
    #[inline]
    pub(crate) fn set_smp_mode(&mut self, enabled: bool) {
        self.smp_mode = enabled;
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            cache.smp_mode = enabled;
        }
    }

    /// Returns `true` when executing `(raw, length_bytes)` yields the
    /// remainder of this Hart's SMP slice under `num_harts > 1` (ADR-0006 §3.1.4).
    #[inline]
    pub(crate) fn instruction_yields_smp_slice(&self, raw: u32, length_bytes: u8) -> bool {
        (length_bytes == 4 && raw == 0x0100_000F)
            || self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.yields_smp_slice(raw, length_bytes))
    }

    /// Synchronizes this Hart's `FastBlockCache` and `SoftwareTlb` against an
    /// already-locked native `SimpleMemory`'s [`crate::memory::DirtyPageLog`].
    pub(crate) fn sync_caches_with_locked_ram(&mut self, ram: &crate::memory::SimpleMemory) {
        if !self.smp_mode {
            return;
        }
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        let ram_base = binding.ram_base;
        let ram_size = binding.ram_size;
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            let cursor = cache.dirty_cursor();
            let reason = ram.sync_dirty_log(cursor, |sync| cache.sync_with_dirty_log(sync));
            if let Some(reason) = reason {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            let cursor = tlb.dirty_cursor();
            let _ = ram.sync_dirty_log(cursor, |sync| {
                tlb.sync_with_dirty_log(ram_base, ram_size, sync)
            });
        }
    }

    /// Synchronizes this Hart's `FastBlockCache` and `SoftwareTlb` against the
    /// attached native RAM's [`crate::memory::DirtyPageLog`] (lock-free fast
    /// skip when `write_generation` already matches both cursors).
    pub(crate) fn sync_caches_with_dirty_log(&mut self) {
        if !self.smp_mode {
            return;
        }
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        let current_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        let cache_stale = self
            .fast_cache
            .as_deref()
            .is_some_and(|c| c.dirty_cursor().write_gen != current_gen);
        let tlb_stale = self
            .software_tlb
            .as_deref()
            .is_some_and(|t| t.dirty_cursor().write_gen != current_gen);
        if !cache_stale && !tlb_stale {
            return;
        }
        let Some(ram_arc) = self.native_ram_handle.clone() else {
            return;
        };
        let guard = ram_arc.lock();
        if let Ok(ram) = guard {
            self.sync_caches_with_locked_ram(&ram);
        }
    }

    /// Updates `FastBlockCache` (and optionally `SoftwareTlb`) dirty-log cursor
    /// after an SMP fast-path batch that wrote RAM without hitting cached code
    /// or tracked page-table pages.
    pub(crate) fn set_caches_dirty_cursor(
        &mut self,
        cursor: crate::memory::DirtyLogCursor,
        update_tlb: bool,
    ) {
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            cache.set_dirty_cursor(cursor);
        }
        if update_tlb {
            if let Some(tlb) = self.software_tlb.as_deref_mut() {
                tlb.set_dirty_cursor(cursor);
            }
        }
    }

    pub(crate) fn release_ram_reservation(
        &self,
        reservation: &crate::isa::rv64a::lr_sc::ReservationSet,
    ) {
        if let Some(snapshot) = reservation.snapshot.as_ref() {
            self.release_ram_reservation_span(reservation.reserved, snapshot);
        }
    }

    /// Clears the Hart's reservation and releases its backing native-RAM watch.
    pub(crate) fn clear_reservation(&mut self) {
        if let Some(discarded) = self.state.reservation.take() {
            self.release_ram_reservation(&discarded);
        }
    }

    #[cfg(test)]
    pub(crate) fn software_tlb_stats(&self) -> Option<translation::SoftwareTlbStats> {
        self.software_tlb.as_deref().map(|tlb| tlb.stats())
    }

    #[cfg(test)]
    pub(crate) fn fast_cache_has_block(&self, pa: u64) -> bool {
        self.fast_cache
            .as_deref()
            .is_some_and(|cache| cache.has_cached_block(pa))
    }

    /// Active [`crate::isa::IsaProfile`] of this Hart.
    pub const fn isa_profile(&self) -> crate::isa::IsaProfile {
        self.isa
    }

    /// Maximum virtual-memory paging mode capability supported by this Hart.
    pub const fn max_paging_mode(&self) -> crate::isa::MaxPagingMode {
        self.max_paging_mode
    }

    /// Builder helper configuring the maximum paging mode capability (`Sv39` / `Sv48` / `Sv57`).
    ///
    /// Re-validates any installed extension registry transactionally (ADR-0005 §2.1.2).
    pub fn with_max_paging_mode(
        mut self,
        mode: crate::isa::MaxPagingMode,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_max_paging_mode(mode)?;
        Ok(self)
    }

    /// Configures the maximum paging mode capability (`Sv39` / `Sv48` / `Sv57`),
    /// transactionally re-validating any installed extension registry against the
    /// ADR-0004/ADR-0005 turn budget, sanitizing `satp` if downgraded, and flushing
    /// translation/fast-path caches if the capability changed.
    pub fn set_max_paging_mode(
        &mut self,
        mode: crate::isa::MaxPagingMode,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.max_paging_mode == mode {
            self.capability_overrides.max_paging = Some(mode);
            self.state.csr.set_max_paging_mode(mode);
            return Ok(());
        }
        if let Some(reg) = &self.extensions {
            let caller_exts = reg.caller_extensions().to_vec();
            let route = reg.route();
            self.compose_isa_with_paging(self.isa, mode, caller_exts, route)?;
            self.capability_overrides.max_paging = Some(mode);
            return Ok(());
        }
        self.set_max_paging_mode_unchecked(mode);
        self.capability_overrides.max_paging = Some(mode);
        Ok(())
    }

    /// Configured PMP entry count (`Disabled` = 0, `Sixteen` = 16 entries at `G = 0`).
    pub const fn pmp_entries(&self) -> crate::isa::PmpEntries {
        self.pmp_entries
    }

    /// Builder helper configuring the hardware PMP entry count (`Disabled` or `Sixteen`).
    pub fn with_pmp_entries(mut self, entries: crate::isa::PmpEntries) -> Self {
        self.set_pmp_entries(entries);
        self
    }

    /// Configures the hardware PMP entry count (`Disabled` or `Sixteen`), synchronizing
    /// `CsrFile` and flushing translation/fast-path caches when the capability changes.
    pub fn set_pmp_entries(&mut self, entries: crate::isa::PmpEntries) {
        self.capability_overrides.pmp_entries = Some(entries);
        if self.pmp_entries != entries {
            self.pmp_entries = entries;
            self.state.csr.set_pmp_entries(entries);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_pmp_entries(entries);
        }
    }

    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled on this Hart.
    pub const fn pointer_masking(&self) -> bool {
        self.pointer_masking
    }

    /// Builder helper enabling or disabling Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`).
    pub fn with_pointer_masking(mut self, enabled: bool) -> Self {
        self.set_pointer_masking(enabled);
        self
    }

    /// Configures Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`), synchronizing `CsrFile`
    /// and flushing translation/fast-path caches when the capability changes.
    pub fn set_pointer_masking(&mut self, enabled: bool) {
        self.capability_overrides.pointer_masking = Some(enabled);
        if self.pointer_masking != enabled {
            self.pointer_masking = enabled;
            self.state.csr.set_pointer_masking(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_pointer_masking(enabled);
        }
    }

    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    pub const fn svinval(&self) -> bool {
        self.svinval
    }

    /// Builder helper enabling or disabling `Svinval` 1.0, transactionally
    /// re-validating any installed extension registry against Svinval's
    /// primary-decoder encodings (ADR-0005 §2.1.4).
    pub fn with_svinval(mut self, enabled: bool) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_svinval(enabled)?;
        Ok(self)
    }

    /// Configures `Svinval` 1.0, transactionally re-validating any installed
    /// extension registry against Svinval's primary-decoder encodings before
    /// mutating state, and flushing translation/fast-path caches on change.
    pub fn set_svinval(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.svinval == enabled {
            self.capability_overrides.svinval = Some(enabled);
            self.state.csr.set_svinval(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    true,
                    self.ssstateen,
                    self.sscofpmf,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_svinval_unchecked(enabled);
        self.capability_overrides.svinval = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction where
    /// `ExtensionRegistry::build_with_capabilities` has already validated `enabled`.
    pub(crate) fn set_svinval_unchecked(&mut self, enabled: bool) {
        if self.svinval != enabled {
            self.svinval = enabled;
            self.state.csr.set_svinval(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_svinval(enabled);
        }
    }

    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    pub const fn svnapot(&self) -> bool {
        self.svnapot
    }

    /// Builder helper enabling or disabling `Svnapot` 1.0.
    pub fn with_svnapot(mut self, enabled: bool) -> Self {
        self.set_svnapot(enabled);
        self
    }

    /// Configures `Svnapot` 1.0, synchronizing `CsrFile` and flushing translation
    /// and fast-path caches when the capability changes.
    pub fn set_svnapot(&mut self, enabled: bool) {
        self.capability_overrides.svnapot = Some(enabled);
        if self.svnapot != enabled {
            self.svnapot = enabled;
            self.state.csr.set_svnapot(enabled);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_svnapot(enabled);
        }
    }

    /// True when `Svade` is enabled.
    pub const fn svade(&self) -> bool {
        self.svade
    }

    /// Builder helper enabling or disabling `Svade`.
    pub fn with_svade(mut self, enabled: bool) -> Self {
        self.set_svade(enabled);
        self
    }

    /// Configures `Svade` and synchronizes the CSR file.
    pub fn set_svade(&mut self, enabled: bool) {
        self.capability_overrides.svade = Some(enabled);
        self.svade = enabled;
        self.state.csr.set_svade(enabled);
    }

    /// True when `Svadu` is enabled.
    pub const fn svadu(&self) -> bool {
        self.svadu
    }

    /// Builder helper enabling or disabling `Svadu`.
    pub fn with_svadu(mut self, enabled: bool) -> Self {
        self.set_svadu(enabled);
        self
    }

    /// Configures `Svadu` and synchronizes the CSR file.
    pub fn set_svadu(&mut self, enabled: bool) {
        self.capability_overrides.svadu = Some(enabled);
        self.svadu = enabled;
        self.state.csr.set_svadu(enabled);
    }

    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    pub const fn ssstateen(&self) -> bool {
        self.ssstateen
    }

    /// Builder helper enabling or disabling `Smstateen`/`Ssstateen` 1.0,
    /// transactionally re-validating any installed extension registry against
    /// `mstateen0..3`/`sstateen0..3` CSR ownership (ADR-0005 §2.1.4).
    pub fn with_ssstateen(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_ssstateen(enabled)?;
        Ok(self)
    }

    /// Configures `Smstateen`/`Ssstateen` 1.0, validating any installed extension
    /// registry in-place without resetting live `ext_states`.
    pub fn set_ssstateen(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.ssstateen == enabled {
            self.capability_overrides.ssstateen = Some(enabled);
            self.state.csr.set_ssstateen(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.svinval,
                    true,
                    self.sscofpmf,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_ssstateen_unchecked(enabled);
        self.capability_overrides.ssstateen = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_ssstateen_unchecked(&mut self, enabled: bool) {
        if self.ssstateen != enabled {
            self.ssstateen = enabled;
            self.state.csr.set_ssstateen(enabled);
            self.invalidate_fast_cache();
        } else {
            self.state.csr.set_ssstateen(enabled);
        }
    }

    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*`, `LCOFI`) is enabled.
    pub const fn sscofpmf(&self) -> bool {
        self.sscofpmf
    }

    /// Builder helper enabling or disabling `Sscofpmf` 1.0, transactionally
    /// re-validating any installed extension registry against
    /// `scountovf`/`hpmcounter3..31` CSR ownership (ADR-0005 §2.1.4).
    pub fn with_sscofpmf(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_sscofpmf(enabled)?;
        Ok(self)
    }

    /// Configures `Sscofpmf` 1.0, validating any installed extension registry
    /// in-place without resetting live `ext_states`.
    pub fn set_sscofpmf(&mut self, enabled: bool) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.sscofpmf == enabled {
            self.capability_overrides.sscofpmf = Some(enabled);
            self.state.csr.set_sscofpmf(enabled);
            return Ok(());
        }
        if enabled {
            if let Some(reg) = &self.extensions {
                crate::ext::oracle::validate_extensions_with_all_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.svinval,
                    self.ssstateen,
                    true,
                    self.hypervisor,
                    reg.route(),
                    reg.extensions(),
                )?;
            }
        }
        self.set_sscofpmf_unchecked(enabled);
        self.capability_overrides.sscofpmf = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_sscofpmf_unchecked(&mut self, enabled: bool) {
        if self.sscofpmf != enabled {
            self.sscofpmf = enabled;
            self.state.csr.set_sscofpmf(enabled);
            self.invalidate_fast_cache();
        } else {
            self.state.csr.set_sscofpmf(enabled);
        }
    }

    /// True when `H` (Hypervisor 1.0) is enabled.
    pub const fn hypervisor(&self) -> bool {
        self.hypervisor
    }

    /// Builder helper enabling or disabling `H` (Hypervisor 1.0), transactionally
    /// re-validating any installed extension registry against H/VS CSR ownership.
    pub fn with_hypervisor(
        mut self,
        enabled: bool,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.set_hypervisor(enabled)?;
        Ok(self)
    }

    /// Configures `H` (Hypervisor 1.0), validating any installed extension
    /// registry in-place without resetting live `ext_states`.
    pub fn set_hypervisor(
        &mut self,
        enabled: bool,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        if self.hypervisor == enabled {
            self.capability_overrides.hypervisor = Some(enabled);
            self.set_hypervisor_unchecked(enabled);
            return Ok(());
        }
        if let Some(reg) = &self.extensions {
            crate::ext::oracle::validate_extensions_with_all_capabilities(
                self.isa,
                self.max_paging_mode,
                self.svinval,
                self.ssstateen,
                self.sscofpmf,
                enabled,
                reg.route(),
                reg.extensions(),
            )?;
        }
        self.set_hypervisor_unchecked(enabled);
        self.capability_overrides.hypervisor = Some(enabled);
        Ok(())
    }

    /// Pre-validated internal setter used during `Machine` construction.
    pub(crate) fn set_hypervisor_unchecked(&mut self, enabled: bool) {
        let changed = self.hypervisor != enabled;
        self.hypervisor = enabled;
        self.debug.hypervisor = enabled;
        if !enabled {
            self.state.virtualized = false;
            self.debug.ebreakvs = false;
            self.debug.ebreakvu = false;
            self.debug.v = false;
        }
        if let Some(reg) = self.extensions.as_ref() {
            if reg.hypervisor() != enabled {
                let updated = Arc::new(reg.with_hypervisor_enabled(enabled));
                self.state.csr.set_extension_layout(
                    Some(updated.composed_misa()),
                    updated.has_vector_vs(),
                    updated.has_custom_extensions(),
                    self.compute_xs_bits_split(),
                );
                self.extensions = Some(updated);
            }
        }
        self.state.csr.set_hypervisor(enabled);
        if changed {
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        }
    }

    /// Pre-validated internal setter used during `Machine` construction where
    /// `ExtensionRegistry::build_with_paging` has already validated `mode`.
    pub(crate) fn set_max_paging_mode_unchecked(&mut self, mode: crate::isa::MaxPagingMode) {
        if self.max_paging_mode != mode {
            self.max_paging_mode = mode;
            self.state.csr.set_max_paging_mode(mode);
            self.invalidate_fast_cache();
            self.invalidate_tlb();
        } else {
            self.state.csr.set_max_paging_mode(mode);
        }
    }

    /// Installed validated [`crate::ext::ExtensionRegistry`], if any extensions are active.
    pub fn extensions(&self) -> Option<&Arc<crate::ext::ExtensionRegistry>> {
        self.extensions.as_ref()
    }

    /// Atomically composes `(isa recipe + caller_extensions + route)` on this Hart (ADR-0005 §2.1.2).
    ///
    /// Validates the full candidate set before mutating any live state. On error, the previous
    /// profile, extension registry, per-Hart extension states, `misa`, and caches remain intact.
    /// An empty `caller_extensions` list retains all built-in recipe modules for `isa`.
    pub fn compose_isa(
        &mut self,
        isa: crate::isa::IsaProfile,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let max_paging = self
            .capability_overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_extensions, route)
    }

    /// Atomically composes `(isa recipe + max_paging + caller_extensions + route)` on this Hart,
    /// recording `max_paging` as an explicit paging override upon successful validation.
    pub fn compose_isa_with_paging(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_extensions, route)?;
        self.capability_overrides.max_paging = Some(max_paging);
        Ok(())
    }

    fn compose_isa_with_resolved_paging(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        caller_extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let pmp_entries = self
            .capability_overrides
            .pmp_entries
            .unwrap_or_else(|| isa.default_pmp_entries());
        let pointer_masking = self
            .capability_overrides
            .pointer_masking
            .unwrap_or_else(|| isa.default_pointer_masking());
        let svinval = self
            .capability_overrides
            .svinval
            .unwrap_or_else(|| isa.default_svinval());
        let svnapot = self
            .capability_overrides
            .svnapot
            .unwrap_or_else(|| isa.default_svnapot());
        let ssstateen = self
            .capability_overrides
            .ssstateen
            .unwrap_or_else(|| isa.default_ssstateen());
        let sscofpmf = self
            .capability_overrides
            .sscofpmf
            .unwrap_or_else(|| isa.default_sscofpmf());
        let hypervisor = self
            .capability_overrides
            .hypervisor
            .unwrap_or_else(|| isa.default_hypervisor());
        let built = crate::ext::ExtensionRegistry::build_with_all_capabilities(
            isa,
            max_paging,
            svinval,
            ssstateen,
            sscofpmf,
            hypervisor,
            route,
            caller_extensions,
        )?;
        let installed = if built.is_empty() {
            None
        } else {
            Some(Arc::new(built))
        };
        self.max_paging_mode = max_paging;
        self.pmp_entries = pmp_entries;
        self.pointer_masking = pointer_masking;
        self.svinval = svinval;
        self.svnapot = svnapot;
        self.svade = self
            .capability_overrides
            .svade
            .unwrap_or_else(|| isa.default_svade());
        self.svadu = self
            .capability_overrides
            .svadu
            .unwrap_or_else(|| isa.default_svadu());
        self.ssstateen = ssstateen;
        self.sscofpmf = sscofpmf;
        self.hypervisor = hypervisor;
        self.install_composed_registry(isa, installed);
        Ok(())
    }

    /// Installs a pre-validated extension registry for `isa`.
    pub(crate) fn install_composed_registry(
        &mut self,
        isa: crate::isa::IsaProfile,
        installed: Option<Arc<crate::ext::ExtensionRegistry>>,
    ) {
        self.isa = isa;
        self.debug.compressed = isa.allows_compressed();
        self.debug.hypervisor = self.hypervisor;
        if !self.hypervisor {
            self.state.virtualized = false;
            self.debug.ebreakvs = false;
            self.debug.ebreakvu = false;
            self.debug.v = false;
        }
        self.extensions = installed.clone();
        self.ext_states = installed
            .as_ref()
            .map_or_else(Vec::new, |reg| reg.init_states());
        let (composed_misa, has_vector_vs, has_custom, xs_bits) = match &self.extensions {
            Some(reg) => (
                Some(if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }),
                reg.has_vector_vs(),
                reg.has_custom_extensions(),
                self.compute_xs_bits_split(),
            ),
            None => (None, false, false, (0, 0)),
        };
        self.state
            .csr
            .set_extension_layout(composed_misa, has_vector_vs, has_custom, xs_bits);
        self.state
            .csr
            .set_isa_with_capabilities(isa, self.max_paging_mode, self.pointer_masking);
        self.state.csr.set_pmp_entries(self.pmp_entries);
        self.state.csr.set_svinval(self.svinval);
        self.state.csr.set_svnapot(self.svnapot);
        self.state.csr.set_svade(self.svade);
        self.state.csr.set_svadu(self.svadu);
        self.state.csr.set_ssstateen(self.ssstateen);
        self.state.csr.set_sscofpmf(self.sscofpmf);
        self.state.csr.set_hypervisor(self.hypervisor);
        self.invalidate_fast_cache();
        self.invalidate_tlb();
    }

    /// Borrows all registered extensions' per-Hart states in registry index order.
    pub fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        &self.ext_states
    }

    /// Borrows a registered extension's per-Hart state by index.
    pub fn ext_state(&self, index: usize) -> &dyn crate::ext::ExtensionState {
        self.ext_states[index].as_ref()
    }

    /// Synthesizes `mstatus.XS` across all stateful user-context extensions per
    /// RISC-V Privileged Spec §3.1.6.6 (`Dirty > Clean > Initial > Off`).
    pub fn synthesized_xs(&self) -> crate::ext::ExtensionStatus {
        crate::ext::ExtensionStatus::from_bits(u64::from(self.compute_xs_bits()))
    }

    fn compute_xs_bits_split_from(
        extensions: Option<&Arc<crate::ext::ExtensionRegistry>>,
        ext_states: &[Box<dyn crate::ext::ExtensionState>],
    ) -> (u8, u8) {
        let Some(reg) = extensions else {
            return (0, 0);
        };
        if !reg.has_xs_extensions() {
            return (0, 0);
        }
        let mut non_custom = crate::ext::ExtensionStatus::Off;
        let mut custom = crate::ext::ExtensionStatus::Off;
        for (ext, state) in reg.extensions().iter().zip(ext_states.iter()) {
            let desc = ext.descriptor();
            if desc.tracks_xs() {
                if matches!(desc.class, crate::ext::ExtensionClass::Custom) {
                    custom = custom.aggregate(state.xs_status());
                } else {
                    non_custom = non_custom.aggregate(state.xs_status());
                }
            }
        }
        (non_custom as u8, custom as u8)
    }

    pub(crate) fn compute_xs_bits_split(&self) -> (u8, u8) {
        Self::compute_xs_bits_split_from(self.extensions.as_ref(), &self.ext_states)
    }

    pub(crate) fn compute_xs_bits(&self) -> u8 {
        let (non_custom, custom) = self.compute_xs_bits_split();
        non_custom.max(custom)
    }

    pub(crate) fn sync_extension_xs(&mut self) {
        let (non_custom, custom) = self.compute_xs_bits_split();
        self.state.csr.set_xs_bits_split(non_custom, custom);
    }

    pub(crate) fn sync_csr_extension_metadata(&mut self) {
        self.sync_csr_extension_metadata_inner(false);
    }

    /// Synchronizes extension layout and unconditionally sanitizes capability-gated
    /// CSR state (used on `Machine::set_hart_state` state import).
    pub(crate) fn sync_and_sanitize_csr_metadata(&mut self) {
        self.sync_csr_extension_metadata_inner(true);
    }

    fn sync_csr_extension_metadata_inner(&mut self, force_sanitize: bool) {
        if force_sanitize || self.state.csr.hypervisor() != self.hypervisor {
            self.state.csr.set_hypervisor(self.hypervisor);
        }
        if !self.hypervisor || self.state.privilege == PrivilegeMode::Machine {
            self.state.virtualized = false;
        }
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }
        if self.state.csr.virtualized() != self.state.virtualized {
            self.state.csr.set_virtualized(self.state.virtualized);
        }
        let expected_misa = self.extensions.as_ref().map(|reg| {
            if self.hypervisor {
                reg.composed_misa() | crate::csr::MISA_H_BIT
            } else {
                reg.composed_misa() & !crate::csr::MISA_H_BIT
            }
        });
        let expected_vs = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_vector_vs());
        let expected_custom = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_custom_extensions());
        let expected_xs = self.compute_xs_bits_split();
        if !self.state.csr.extension_layout_matches(
            expected_misa,
            expected_vs,
            expected_custom,
            self.isa,
        ) {
            self.state.csr.set_extension_layout(
                expected_misa,
                expected_vs,
                expected_custom,
                expected_xs,
            );
            self.state.csr.set_isa_with_capabilities(
                self.isa,
                self.max_paging_mode,
                self.pointer_masking,
            );
        } else if self.state.csr.xs_bits_split() != expected_xs {
            self.state
                .csr
                .set_xs_bits_split(expected_xs.0, expected_xs.1);
        }
        if force_sanitize || self.state.csr.max_paging_mode() != self.max_paging_mode {
            self.state.csr.set_max_paging_mode(self.max_paging_mode);
        }
        if force_sanitize || self.state.csr.pmp_entries() != self.pmp_entries {
            self.state.csr.set_pmp_entries(self.pmp_entries);
        }
        if force_sanitize || self.state.csr.pointer_masking() != self.pointer_masking {
            self.state.csr.set_pointer_masking(self.pointer_masking);
        }
        if force_sanitize || self.state.csr.svinval() != self.svinval {
            self.state.csr.set_svinval(self.svinval);
        }
        if force_sanitize || self.state.csr.svnapot() != self.svnapot {
            self.state.csr.set_svnapot(self.svnapot);
        }
        if force_sanitize || self.state.csr.svade() != self.svade {
            self.state.csr.set_svade(self.svade);
        }
        if force_sanitize || self.state.csr.svadu() != self.svadu {
            self.state.csr.set_svadu(self.svadu);
        }
        if force_sanitize || self.state.csr.ssstateen() != self.ssstateen {
            self.state.csr.set_ssstateen(self.ssstateen);
        }
        if force_sanitize || self.state.csr.sscofpmf() != self.sscofpmf {
            self.state.csr.set_sscofpmf(self.sscofpmf);
        }
    }

    pub(crate) fn csr_access_context(
        &self,
        is_debug_abstract: bool,
    ) -> crate::ext::CsrAccessContext {
        crate::ext::CsrAccessContext {
            privilege: if is_debug_abstract {
                PrivilegeMode::Machine
            } else {
                self.state.privilege
            },
            is_debug_abstract,
            menvcfg: self.state.csr.menvcfg(),
            senvcfg: self.state.csr.senvcfg(),
            mcounteren: self.state.csr.mcounteren(),
            scounteren: self.state.csr.scounteren(),
        }
    }

    fn check_ext_csr_access(
        csr: &crate::csr::CsrFile,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
        is_custom: bool,
    ) -> Result<(), crate::csr::CsrError> {
        let v = csr.hypervisor() && privilege != PrivilegeMode::Machine && virtualized;
        if v && is_write
            && crate::csr::CsrPermission::from_address(addr) == crate::csr::CsrPermission::ReadOnly
        {
            return Err(crate::csr::CsrError::ReadOnly(addr));
        }
        let required = crate::csr::CsrFile::get_required_privilege(addr);
        // Machine-only CSRs (addr[9:8] == 0b11) are never HS-qualified; any non-M access
        // must raise IllegalInstruction (cause 2) before checking HS-level state-enable bits.
        if required == PrivilegeMode::Machine && privilege != PrivilegeMode::Machine {
            return Err(crate::csr::CsrError::PrivilegeViolation(addr));
        }
        // In VU-mode, an implemented supervisor-level CSR (addr[9:8] == 0b01) is HS-qualified
        // whenever M-mode allows custom state (`mstateen0.C == 1`), regardless of `sstateen0.C`
        // (which does not restrict HS-mode).
        if v && privilege == PrivilegeMode::User && required == PrivilegeMode::Supervisor {
            if is_custom {
                csr.check_custom_state_access(PrivilegeMode::Supervisor, false, addr)?;
            }
            return Err(crate::csr::CsrError::VirtualInstruction(addr));
        }
        if is_custom {
            csr.check_custom_state_access(privilege, virtualized, addr)?;
        }
        csr.check_privilege_at_mode_with_ext(privilege, virtualized, addr, is_write, true)
    }

    pub(crate) fn read_csr_parts(
        state: &CoreState,
        extensions: Option<&Arc<crate::ext::ExtensionRegistry>>,
        ext_states: &[Box<dyn crate::ext::ExtensionState>],
        addr: u16,
        is_debug_abstract: bool,
    ) -> Result<u64, crate::csr::CsrError> {
        let csr = &state.csr;
        let ext_owner = if !(state.fp_state_enabled() && crate::csr::is_fp_csr(addr)) {
            extensions.and_then(|reg| reg.lookup_csr_owner(addr).map(|owner| (reg, owner)))
        } else {
            None
        };
        if !is_debug_abstract {
            if let Some((reg, owner)) = ext_owner {
                let is_custom = matches!(
                    reg.extensions()[owner].descriptor().class,
                    crate::ext::ExtensionClass::Custom
                );
                Self::check_ext_csr_access(
                    csr,
                    state.privilege,
                    state.virtualized,
                    addr,
                    false,
                    is_custom,
                )?;
            } else {
                csr.check_privilege_at_mode(state.privilege, state.virtualized, addr, false)?;
            }
        }
        let effective_v = !is_debug_abstract
            && csr.hypervisor()
            && state.privilege != PrivilegeMode::Machine
            && state.virtualized;
        if state.fp_state_enabled() && crate::csr::is_fp_csr(addr) {
            if !is_debug_abstract && !csr.fp_state_not_off_in_mode(effective_v) {
                return Err(crate::csr::CsrError::FpStateDisabled(addr));
            }
            return state
                .fp_csr_value(addr)
                .ok_or(crate::csr::CsrError::InvalidAddress(addr));
        }
        let raw_csr = if is_debug_abstract {
            csr.read_as_machine(addr)
        } else {
            csr.read_at_unchecked_mode(state.privilege, state.virtualized, addr)
        };
        match raw_csr {
            Ok(mut val) => {
                if addr == machine::MSTATUS
                    || addr == crate::csr::supervisor::SSTATUS
                    || (csr.hypervisor() && addr == crate::csr::virtualization::VSSTATUS)
                {
                    let is_vsstatus = csr.hypervisor()
                        && (addr == crate::csr::virtualization::VSSTATUS
                            || (effective_v && addr == crate::csr::supervisor::SSTATUS));
                    let (live_non_custom, live_custom) =
                        Self::compute_xs_bits_split_from(extensions, ext_states);
                    let live_xs = if is_vsstatus {
                        if csr.guest_custom_xs_visible() {
                            live_non_custom.max(live_custom)
                        } else {
                            live_non_custom
                        }
                    } else {
                        live_non_custom.max(live_custom)
                    };
                    let stored_xs = if is_vsstatus {
                        csr.guest_xs_bits()
                    } else {
                        csr.xs_bits()
                    };
                    if live_xs != stored_xs {
                        val = (val & !crate::csr::mstatus::XS)
                            | (u64::from(live_xs) << crate::csr::mstatus::XS_SHIFT);
                        let fs_dirty =
                            (val & crate::csr::mstatus::FS) == crate::csr::mstatus::FS_DIRTY;
                        let vs_dirty =
                            (val & crate::csr::mstatus::VS) == crate::csr::mstatus::VS_DIRTY;
                        let xs_dirty = live_xs == 0b11;
                        if fs_dirty || vs_dirty || xs_dirty {
                            val |= crate::csr::mstatus::SD;
                        } else {
                            val &= !crate::csr::mstatus::SD;
                        }
                    }
                }
                Ok(val)
            }
            Err(crate::csr::CsrError::InvalidAddress(_)) => {
                if let Some(reg) = extensions {
                    if let Some(owner) = reg.lookup_csr_owner(addr) {
                        let owner_desc = reg.extensions()[owner].descriptor();
                        if !is_debug_abstract
                            && matches!(owner_desc.class, crate::ext::ExtensionClass::Custom)
                        {
                            csr.check_custom_state_access(
                                state.privilege,
                                state.virtualized,
                                addr,
                            )?;
                        }
                        if effective_v
                            && owner_desc.tracks_vs()
                            && !csr.vector_state_enabled_in_mode(true)
                        {
                            return Err(crate::csr::CsrError::PrivilegeViolation(addr));
                        }
                        let ctx = crate::ext::CsrAccessContext {
                            privilege: if is_debug_abstract {
                                PrivilegeMode::Machine
                            } else {
                                state.privilege
                            },
                            is_debug_abstract,
                            menvcfg: csr.menvcfg(),
                            senvcfg: csr.senvcfg(),
                            mcounteren: csr.mcounteren(),
                            scounteren: csr.scounteren(),
                        };
                        return reg.extensions()[owner].inspect_csr(
                            ext_states[owner].as_ref(),
                            addr,
                            ctx,
                        );
                    }
                }
                Err(crate::csr::CsrError::InvalidAddress(addr))
            }
            Err(err) => Err(err),
        }
    }

    /// Reads any architectural or extension CSR with current-privilege checks.
    ///
    /// Enforces privilege/delegation rules, `Smstateen`/`Ssstateen` custom gates,
    /// `FS` gates on FP CSRs, and guest (`V=1`) `VS` gates on vector CSRs.
    /// Non-virtualized (`V=0`) vector CSR inspection remains permitted for host/test
    /// introspection (use `read_csr_as_machine` for unrestricted M-mode abstract reads).
    pub fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_synced(addr, false)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access.
    pub fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_synced(addr, true)
    }

    fn csr_capabilities_match(&self, csr: &crate::csr::CsrFile) -> bool {
        let expected_misa = self.extensions.as_ref().map(|reg| {
            if self.hypervisor {
                reg.composed_misa() | crate::csr::MISA_H_BIT
            } else {
                reg.composed_misa() & !crate::csr::MISA_H_BIT
            }
        });
        let expected_vs = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_vector_vs());
        let expected_custom = self
            .extensions
            .as_ref()
            .is_some_and(|reg| reg.has_custom_extensions());
        csr.hypervisor() == self.hypervisor
            && csr.extension_layout_matches(expected_misa, expected_vs, expected_custom, self.isa)
            && csr.xs_bits_split() == self.compute_xs_bits_split()
            && csr.max_paging_mode() == self.max_paging_mode
            && csr.pmp_entries() == self.pmp_entries
            && csr.pointer_masking() == self.pointer_masking
            && csr.svinval() == self.svinval
            && csr.svnapot() == self.svnapot
            && csr.svade() == self.svade
            && csr.svadu() == self.svadu
            && csr.ssstateen() == self.ssstateen
            && csr.sscofpmf() == self.sscofpmf
    }

    fn read_csr_synced(
        &self,
        addr: u16,
        is_debug_abstract: bool,
    ) -> Result<u64, crate::csr::CsrError> {
        if !self.csr_capabilities_match(&self.state.csr) {
            let mut synced = self.state.clone();
            if synced.csr.hypervisor() != self.hypervisor {
                synced.csr.set_hypervisor(self.hypervisor);
            }
            if !self.hypervisor || synced.privilege == PrivilegeMode::Machine {
                synced.virtualized = false;
                synced.csr.set_virtualized(false);
            }
            let expected_misa = self.extensions.as_ref().map(|reg| {
                if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }
            });
            let expected_vs = self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.has_vector_vs());
            let expected_custom = self
                .extensions
                .as_ref()
                .is_some_and(|reg| reg.has_custom_extensions());
            let expected_xs = self.compute_xs_bits_split();
            if !synced.csr.extension_layout_matches(
                expected_misa,
                expected_vs,
                expected_custom,
                self.isa,
            ) {
                synced.csr.set_extension_layout(
                    expected_misa,
                    expected_vs,
                    expected_custom,
                    expected_xs,
                );
                synced.csr.set_isa_with_capabilities(
                    self.isa,
                    self.max_paging_mode,
                    self.pointer_masking,
                );
            } else if synced.csr.xs_bits_split() != expected_xs {
                synced.csr.set_xs_bits_split(expected_xs.0, expected_xs.1);
            }
            if synced.csr.max_paging_mode() != self.max_paging_mode {
                synced.csr.set_max_paging_mode(self.max_paging_mode);
            }
            if synced.csr.pmp_entries() != self.pmp_entries {
                synced.csr.set_pmp_entries(self.pmp_entries);
            }
            if synced.csr.pointer_masking() != self.pointer_masking {
                synced.csr.set_pointer_masking(self.pointer_masking);
            }
            if synced.csr.svinval() != self.svinval {
                synced.csr.set_svinval(self.svinval);
            }
            if synced.csr.svnapot() != self.svnapot {
                synced.csr.set_svnapot(self.svnapot);
            }
            if synced.csr.svade() != self.svade {
                synced.csr.set_svade(self.svade);
            }
            if synced.csr.svadu() != self.svadu {
                synced.csr.set_svadu(self.svadu);
            }
            if synced.csr.ssstateen() != self.ssstateen {
                synced.csr.set_ssstateen(self.ssstateen);
            }
            if synced.csr.sscofpmf() != self.sscofpmf {
                synced.csr.set_sscofpmf(self.sscofpmf);
            }
            return Self::read_csr_parts(
                &synced,
                self.extensions.as_ref(),
                &self.ext_states,
                addr,
                is_debug_abstract,
            );
        }
        Self::read_csr_parts(
            &self.state,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            is_debug_abstract,
        )
    }

    /// Writes any architectural or extension CSR with current-privilege checks.
    pub fn write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.write_csr_inner(addr, value, false)
    }

    fn begin_ext_state_tx(
        &mut self,
        owner: usize,
    ) -> (bool, Option<Box<dyn crate::ext::ExtensionState>>) {
        let in_place_undo = self.ext_states[owner].supports_in_place_undo();
        let snap = if in_place_undo {
            self.ext_states[owner].begin_undo();
            None
        } else {
            Some(self.ext_states[owner].clone_box())
        };
        (in_place_undo, snap)
    }

    fn finish_ext_state_tx(
        &mut self,
        owner: usize,
        in_place_undo: bool,
        snap: Option<Box<dyn crate::ext::ExtensionState>>,
        commit: bool,
    ) {
        if commit {
            if in_place_undo {
                self.ext_states[owner].commit_undo();
            }
        } else if let Some(prev) = snap {
            self.ext_states[owner] = prev;
        } else if in_place_undo {
            self.ext_states[owner].rollback_undo();
        }
    }

    /// Flushes any extension CSR deltas that occurred so far in the current step
    /// before a host-side CSR mutation (such as `mark_fs_dirty` from `write_fpr` or
    /// `accrue_fflags`) so observation order matches execution order.
    pub(crate) fn checkpoint_observed_ext_csr_deltas(&mut self) {
        if !self.observation_demand {
            return;
        }
        let Some((ext_index, ref before_state)) = self.observed_before_ext else {
            return;
        };
        let Some(after_state) = self.ext_states.get(ext_index) else {
            return;
        };
        let mut ext_csrs = Vec::new();
        let mut ext_vrf = Vec::new();
        after_state.observe_delta(before_state.as_ref(), &mut ext_csrs, &mut ext_vrf);
        if ext_csrs.is_empty() && ext_vrf.is_empty() {
            return;
        }
        if !ext_csrs.is_empty() {
            self.state.csr.ensure_observation(true);
            for access in ext_csrs {
                self.state.csr.record_observed_write(access);
            }
        }
        if !ext_vrf.is_empty() {
            self.observed_ext_vrf
                .get_or_insert_with(Vec::new)
                .extend(ext_vrf);
        }
        self.observed_before_ext = Some((ext_index, self.ext_states[ext_index].clone_box()));
    }

    pub(crate) fn record_observed_ext_csr_deltas(&mut self) {
        self.record_observed_ext_csr_deltas_skipping(None);
    }

    pub(crate) fn record_observed_ext_csr_deltas_skipping(&mut self, skip_addr: Option<u16>) {
        if !self.observation_demand {
            return;
        }
        let Some((ext_index, before_state)) = self.observed_before_ext.take() else {
            return;
        };
        let Some(after_state) = self.ext_states.get(ext_index) else {
            return;
        };
        let mut ext_csrs = Vec::new();
        let mut ext_vrf = Vec::new();
        after_state.observe_delta(before_state.as_ref(), &mut ext_csrs, &mut ext_vrf);
        if !ext_csrs.is_empty() {
            self.state.csr.ensure_observation(true);
            for access in ext_csrs {
                if Some(access.addr) != skip_addr {
                    self.state.csr.record_observed_write(access);
                }
            }
        }
        if let Some(existing) = &mut self.observed_ext_vrf {
            existing.extend(ext_vrf);
        } else {
            self.observed_ext_vrf = Some(ext_vrf);
        }
    }

    /// Writes any architectural or extension CSR as an M-mode abstract access.
    pub fn write_csr_as_machine(
        &mut self,
        addr: u16,
        value: u64,
    ) -> Result<(), crate::csr::CsrError> {
        self.write_csr_inner(addr, value, true)
    }

    fn write_csr_inner(
        &mut self,
        addr: u16,
        value: u64,
        is_debug_abstract: bool,
    ) -> Result<(), crate::csr::CsrError> {
        self.sync_csr_extension_metadata();
        let ext_owner = if !(self.state.fp_state_enabled() && crate::csr::is_fp_csr(addr)) {
            self.extensions
                .as_ref()
                .and_then(|reg| reg.lookup_csr_owner(addr).map(|owner| (reg, owner)))
        } else {
            None
        };
        if !is_debug_abstract {
            if let Some((reg, owner)) = ext_owner {
                let is_custom = matches!(
                    reg.extensions()[owner].descriptor().class,
                    crate::ext::ExtensionClass::Custom
                );
                Self::check_ext_csr_access(
                    &self.state.csr,
                    self.state.privilege,
                    self.state.virtualized,
                    addr,
                    true,
                    is_custom,
                )?;
            } else {
                self.state.csr.check_privilege_at_mode(
                    self.state.privilege,
                    self.state.virtualized,
                    addr,
                    true,
                )?;
            }
        }
        if crate::csr::CsrPermission::from_address(addr) == crate::csr::CsrPermission::ReadOnly {
            return Err(crate::csr::CsrError::ReadOnly(addr));
        }
        let effective_v = !is_debug_abstract
            && self.state.csr.hypervisor()
            && self.state.privilege != PrivilegeMode::Machine
            && self.state.virtualized;
        if self.state.fp_state_enabled() && crate::csr::is_fp_csr(addr) {
            if !is_debug_abstract {
                if !self.state.csr.fp_state_not_off_in_mode(effective_v) {
                    return Err(crate::csr::CsrError::FpStateDisabled(addr));
                }
                self.state.set_fp_csr_value(addr, value);
                self.state.csr.mark_fs_dirty_in_mode(effective_v);
            } else {
                self.state.set_fp_csr_value(addr, value);
            }
            return Ok(());
        }
        let write_result = if is_debug_abstract {
            self.state.csr.write_as_machine(addr, value)
        } else {
            self.state.csr.write(addr, value)
        };
        match write_result {
            Ok(()) => {
                if self.state.csr.take_fast_cache_invalidation() {
                    self.invalidate_fast_cache();
                }
                Ok(())
            }
            Err(crate::csr::CsrError::InvalidAddress(_)) => {
                let Some(reg) = self.extensions.as_ref().cloned() else {
                    return Err(crate::csr::CsrError::InvalidAddress(addr));
                };
                let Some(owner) = reg.lookup_csr_owner(addr) else {
                    return Err(crate::csr::CsrError::InvalidAddress(addr));
                };
                let owner_desc = reg.extensions()[owner].descriptor();
                if !is_debug_abstract {
                    if matches!(owner_desc.class, crate::ext::ExtensionClass::Custom) {
                        self.state.csr.check_custom_state_access(
                            self.state.privilege,
                            self.state.virtualized,
                            addr,
                        )?;
                    }
                    if owner_desc.tracks_vs()
                        && !self.state.csr.vector_state_enabled_in_mode(effective_v)
                    {
                        return Err(crate::csr::CsrError::PrivilegeViolation(addr));
                    }
                }
                let ctx = self.csr_access_context(is_debug_abstract);
                let (in_place_undo, snap) = self.begin_ext_state_tx(owner);
                let outcome = match reg.extensions()[owner].write_csr(
                    self.ext_states[owner].as_mut(),
                    addr,
                    value,
                    ctx,
                ) {
                    Ok(outcome) => {
                        self.finish_ext_state_tx(owner, in_place_undo, snap, true);
                        outcome
                    }
                    Err(err) => {
                        self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                        return Err(err);
                    }
                };
                if !is_debug_abstract && owner_desc.tracks_vs() {
                    self.state.csr.mark_vs_dirty_in_mode(effective_v);
                }
                self.state.csr.apply_side_effects_for_mode(
                    outcome.side_effects,
                    owner_desc.tracks_xs(),
                    owner_desc.tracks_vs(),
                    effective_v,
                );
                if owner_desc.tracks_xs() {
                    self.sync_extension_xs();
                }
                if self.state.csr.take_fast_cache_invalidation() {
                    self.invalidate_fast_cache();
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Atomically switches the Hart's ISA profile while re-validating any installed caller
    /// extensions transactionally (ADR-0005 §2.1.2). On error, returns `Err(...)` and leaves the
    /// previous profile, registry, extension state, `misa`, and caches completely intact.
    pub fn set_isa_profile(
        &mut self,
        isa: crate::isa::IsaProfile,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        let (caller_exts, route) = match &self.extensions {
            Some(reg) => {
                if reg.isa() == isa {
                    self.isa = isa;
                    self.debug.compressed = isa.allows_compressed();
                    self.state.csr.set_isa_with_capabilities(
                        isa,
                        self.max_paging_mode,
                        self.pointer_masking,
                    );
                    self.invalidate_fast_cache();
                    return Ok(());
                }
                (reg.caller_extensions().to_vec(), reg.route())
            }
            None => (Vec::new(), crate::ext::CompositionRoute::Bounded),
        };
        let max_paging = self
            .capability_overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        self.compose_isa_with_resolved_paging(isa, max_paging, caller_exts, route)
    }

    /// Composes and installs pluggable ISA/CSR extensions on this Hart (ADR-0005 §2.1).
    ///
    /// Delegates to [`Self::compose_isa`] with the active [`crate::isa::IsaProfile`];
    /// an empty list retains built-in recipe modules, and validation failure leaves the
    /// previous composition intact.
    pub fn set_extensions(
        &mut self,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
        route: crate::ext::CompositionRoute,
    ) -> Result<(), crate::ext::ExtensionConfigError> {
        self.compose_isa(self.isa, extensions, route)
    }

    pub(crate) fn verbose(&self) -> bool {
        self.verbose
    }

    /// 使用相同存储器创建core（指令+数据共用）
    pub fn new_with_memory(mem_size: usize) -> Self {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(mem_size)));
        Self::new(mem.clone(), mem)
    }

    /// Creates a core with separate validated raw fetch and data ports.
    ///
    /// The legacy instruction/data handles remain independently supplied and
    /// serve operations outside the port set (System, MiscMem); AMO/LR/SC
    /// issue one atomic envelope per instruction through the same data port
    /// the ordinary loads and stores use (dev-plan §7.2).  The two raw ports
    /// are not merged; callers may connect them to distinct targets.
    pub fn new_with_physical_access(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
    ) -> Self {
        Self::new_with_physical_access_and_hart_id(
            instruction_mem,
            data_mem,
            instruction_access,
            data_access,
            0,
        )
    }

    /// Creates a core with separate validated raw fetch and data ports and an
    /// immutable hardware thread ID (`mhartid`) preserved across all resets.
    pub fn new_with_physical_access_and_hart_id(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
        hart_id: u32,
    ) -> Self {
        let mut core = Self::new(instruction_mem, data_mem);
        core.hart_id = hart_id;
        core.state.csr.enforce_hart_id(u64::from(hart_id));
        core.instruction_access = Some(instruction_access);
        core.data_access = Some(data_access);
        core
    }

    /// Generic convenience constructor for concrete validated-port handles.
    ///
    /// The data port must satisfy [`PhysicalDataAccess`] — ordinary accesses
    /// and atomic envelopes through one port object.
    pub fn new_with_physical_ports<I, D>(
        instruction_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        data_mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
        instruction_access: Arc<Mutex<I>>,
        data_access: Arc<Mutex<D>>,
    ) -> Self
    where
        I: PhysicalAccess + Send + 'static,
        D: PhysicalDataAccess + Send + 'static,
    {
        let instruction_access: SharedPhysicalAccess = instruction_access;
        let data_access: SharedDataAccess = data_access;
        Self::new_with_physical_access(instruction_mem, data_mem, instruction_access, data_access)
    }

    /// Installs separate raw fetch/data ports without changing the supplied
    /// legacy typed handles.  This is the minimal migration seam used by the
    /// standard native and flat facades; the data port must also carry the
    /// atomic envelope surface ([`PhysicalDataAccess`]).
    pub fn set_physical_access(
        &mut self,
        instruction_access: SharedPhysicalAccess,
        data_access: SharedDataAccess,
    ) {
        self.instruction_access = Some(instruction_access);
        self.data_access = Some(data_access);
        self.native_ram_tlb = None;
        self.native_ram_handle = None;
        self.software_tlb = None;
    }

    /// Preserve the legacy typed alignment rule for one native RAM mapping.
    ///
    /// The guest continues to submit its physical address unchanged; only
    /// requests wholly inside this configured RAM range are checked against
    /// their storage offset.  This is intentionally separate from the raw
    /// backend contract, which remains free to accept unaligned transfers.
    pub fn set_physical_storage_alignment(&mut self, storage_base: u64, storage_size: usize) {
        self.physical_storage_alignment = Some((storage_base, storage_size));
    }

    /// Records the platform's complete guest-physical RAM window `(ram_base, ram_size)`
    /// for both Native and Flat platforms so `Zicbo*` and `Zicclsm` validate the full
    /// span before issuing any physical write.
    pub fn set_ram_window(&mut self, ram_base: u64, ram_size: usize) {
        self.ram_window = Some((ram_base, ram_size));
    }

    /// Configures the guest-physical base address of the RAM-backed `tohost` 8-byte word
    /// (`[tohost_paddr .. tohost_paddr + 8)`). Resumable vector stores preflight-reject any
    /// overlap with this window before issuing explicit element data accesses.
    pub fn set_ram_tohost_window(&mut self, tohost_paddr: Option<u64>) {
        self.ram_tohost_window = tohost_paddr;
    }

    /// Returns the unresolved physical completion, if this Hart is terminal.
    pub fn unresolved_physical_access(&self) -> Option<&SimulatorFailure> {
        self.unresolved_physical_access.as_ref()
    }

    /// Clears a previously retained unresolved completion after the host has
    /// resolved or reconstructed the affected physical domain.
    pub fn clear_unresolved_physical_access(&mut self) {
        self.unresolved_physical_access = None;
    }

    /// Set verbosity
    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
    }

    pub(crate) fn is_wfi_waiting(&self) -> bool {
        self.wfi_wait
    }

    /// The selected profile admits Zca (IALIGN=16). The DM reads this to
    /// walk the program buffer as a parcel stream (contract D8).
    pub fn allows_compressed(&self) -> bool {
        self.isa.allows_compressed()
    }

    /// Get core state (read-only)
    pub fn state(&self) -> &CoreState {
        &self.state
    }

    /// Get mutable core state
    pub fn state_mut(&mut self) -> &mut CoreState {
        &mut self.state
    }

    /// Level-sensitive halt request sampled at the next instruction boundary.
    ///
    /// Debug 1.0 `dmcontrol.haltreq`. The Hart resumes only through
    /// [`Self::debug_resume`]. A later boundary halts again while the bit
    /// remains set.
    pub fn set_haltreq(&mut self, haltreq: bool) {
        self.debug.haltreq = haltreq;
    }

    pub fn haltreq(&self) -> bool {
        self.debug.haltreq
    }

    pub fn in_debug_mode(&self) -> bool {
        self.debug.halted
    }

    /// Read `dcsr` (`0x7b0`).
    pub fn dcsr(&self) -> u64 {
        self.debug.read_dcsr()
    }

    /// Debugger write of `dcsr`. Returns the value a later read observes.
    pub fn write_dcsr(&mut self, value: u64) -> u64 {
        self.debug.write_dcsr(value);
        self.debug.read_dcsr()
    }

    /// Read `dpc` (`0x7b1`).
    pub fn dpc(&self) -> u64 {
        self.debug.dpc
    }

    /// Debugger write of `dpc`. Bits 1:0 are read-only zero.
    pub fn write_dpc(&mut self, value: u64) -> u64 {
        self.debug.write_dpc(value)
    }

    /// Read `dscratch0` (`0x7b2`).
    pub fn dscratch0(&self) -> u64 {
        self.debug.dscratch0
    }

    pub fn write_dscratch0(&mut self, value: u64) {
        self.debug.dscratch0 = value;
    }

    /// Read `dscratch1` (`0x7b3`).
    pub fn dscratch1(&self) -> u64 {
        self.debug.dscratch1
    }

    pub fn write_dscratch1(&mut self, value: u64) {
        self.debug.dscratch1 = value;
    }

    /// Leave Debug Mode. Returns false when the Hart is not halted.
    ///
    /// PC becomes `dpc`. Privilege becomes `dcsr.prv`. `mstatus.MPRV` is
    /// cleared when the new privilege is below M. `haltreq` is not cleared.
    pub fn debug_resume(&mut self) -> bool {
        if !self.debug.halted {
            return false;
        }
        self.state.pc = self.debug.dpc;
        let privilege = self.debug.prv;
        if privilege != PrivilegeMode::Machine {
            let mstatus = self.state.csr.mstatus() & !crate::csr::mstatus::MPRV;
            self.state.csr.set_mstatus(mstatus);
            self.state.virtualized = self.hypervisor && self.debug.v;
        } else {
            self.state.virtualized = false;
            self.debug.v = false;
        }
        self.state.privilege = privilege;
        self.state.csr.set_privilege(privilege);
        self.state.csr.set_virtualized(self.state.virtualized);
        self.debug.halted = false;
        true
    }

    /// Debugger abstract 64-bit read of `f0`–`f31` (`aarsize` 3).
    ///
    /// `None` when the selected profile has no FP state: the register does
    /// not exist, which the DM reports as `cmderr` 3 (contract D10, Debug
    /// Spec 1.0 §3.7.1.1).
    pub fn debug_read_fpr64(&self, index: u8) -> Option<u64> {
        self.state
            .csr
            .has_fp()
            .then(|| self.state.fpr.read(usize::from(index)).bits())
    }

    /// Debugger abstract 32-bit read of `f0`–`f31` (`aarsize` 2).
    ///
    /// The raw low 32 bits are returned unchanged, as the ISA Manual
    /// specifies for a narrow transfer out of the register (contract D5,
    /// D10).  `None` when the selected profile has no FP state.
    pub fn debug_read_fpr32(&self, index: u8) -> Option<u32> {
        self.state
            .csr
            .has_fp()
            .then(|| self.state.fpr.read_raw_u32(usize::from(index)))
    }

    /// Debugger abstract 64-bit write of `f0`–`f31` (`aarsize` 3).
    ///
    /// Returns whether the register exists. `f0` is an ordinary register
    /// (contract D5).
    pub fn debug_write_fpr64(&mut self, index: u8, value: u64) -> bool {
        if !self.state.csr.has_fp() {
            return false;
        }
        self.state
            .fpr
            .write(usize::from(index), Fpr::from_bits(value));
        true
    }

    /// Debugger abstract 32-bit write of `f0`–`f31` (`aarsize` 2).
    ///
    /// The value is stored NaN-boxed: the upper 32 bits become ones (contract
    /// D5, D10).  Returns whether the register exists.
    pub fn debug_write_fpr32(&mut self, index: u8, value: u32) -> bool {
        if !self.state.csr.has_fp() {
            return false;
        }
        self.state.fpr.write_u32(usize::from(index), value);
        true
    }

    /// Debugger abstract read of a CSR (contract D10).
    ///
    /// Under an FP profile `fflags`, `frm` and `fcsr` are readable whether
    /// `mstatus.FS` is Off or not. Every other address keeps the ordinary
    /// M-mode abstract CSR semantics.
    pub fn debug_read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        self.read_csr_as_machine(addr)
    }

    /// Debugger abstract write of a CSR (contract D10).
    ///
    /// A write to `fflags`, `frm` or `fcsr` takes effect under an FP profile
    /// regardless of `mstatus.FS` and leaves FS unchanged.
    pub fn debug_write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.write_csr_as_machine(addr, value)
    }

    /// Physical load for Abstract Access Memory.
    ///
    /// Debug Spec 1.0 §3.7.1.3. The access uses this hart's data port with
    /// no translation delta, so `mstatus.MPRV` and `satp` do not apply.
    /// A misaligned address returns [`DebugMemFault::Misaligned`] before the
    /// port is locked. A hart with no data port uses its legacy data memory,
    /// which is the M-mode load and store path on that hart (Debug Spec 1.0
    /// §3.7.1.3). Nothing here enters a trap or changes PC, privilege,
    /// or the counters. [`MemoryError::Unknown`] sets the same sticky
    /// [`Self::unresolved_physical_access`] latch as the instruction path.
    /// A later access returns [`DebugMemFault::Other`] without locking the
    /// port, and the next [`Self::step_outcome`] fails before retirement.
    pub fn debug_physical_load(&mut self, addr: u64, size: u32) -> Result<u64, DebugMemFault> {
        self.debug_physical(addr, size, None)
    }

    /// Physical store for Abstract Access Memory. See [`Self::debug_physical_load`].
    pub fn debug_physical_store(
        &mut self,
        addr: u64,
        size: u32,
        value: u64,
    ) -> Result<(), DebugMemFault> {
        self.debug_physical(addr, size, Some(value)).map(|_| ())
    }

    fn debug_physical(
        &mut self,
        addr: u64,
        size: u32,
        store: Option<u64>,
    ) -> Result<u64, DebugMemFault> {
        // The instruction path refuses another turn after Unknown. Do the
        // same here, before the data port is locked.
        if self.unresolved_physical_access.is_some() {
            return Err(DebugMemFault::Other);
        }
        if !matches!(size, 1 | 2 | 4 | 8) {
            return Err(DebugMemFault::AccessFault);
        }
        // The hart rejects a misaligned data access before translation and
        // before the port (this file's execute path). Do the same here.
        if !addr.is_multiple_of(u64::from(size)) {
            return Err(DebugMemFault::Misaligned);
        }
        // The same choice `execute_instruction` makes. A port is the M-mode
        // path, including a PLIC claim. A core with no port uses the legacy
        // data memory, which is the path an M-mode load or store takes.
        // Debug Spec 1.0 §3.7.1.3: the access may fail only if that M-mode
        // access might fail.
        let result = if let Some(port) = self.data_access.clone() {
            let mut guard = port.lock().map_err(|_| DebugMemFault::Other)?;
            let mut adapter = self.physical_adapter(&mut *guard, None);
            Self::debug_sized_access(&mut adapter, addr, size, store)
        } else {
            let mut guard = self.data_mem.lock().map_err(|_| DebugMemFault::Other)?;
            let mut adapter = LegacyTypedMemoryAdapter::new(&mut *guard, self.base_addr);
            Self::debug_sized_access(&mut adapter, addr, size, store)
        };
        match result {
            Ok(value) => {
                if store.is_some() {
                    self.invalidate_tlb();
                }
                Ok(value)
            }
            Err(error) => Err(self.debug_mem_fault(error)),
        }
    }

    /// One aligned load or store through the hart's typed data view.
    fn debug_sized_access(
        adapter: &mut dyn MemoryInterface,
        addr: u64,
        size: u32,
        store: Option<u64>,
    ) -> Result<u64, MemoryError> {
        if let Some(value) = store {
            match size {
                1 => adapter.write_byte(addr, value as u8),
                2 => adapter.write_half(addr, value as u16),
                4 => adapter.write_word(addr, value as u32),
                _ => adapter.write_dword(addr, value),
            }
            .map(|()| 0)
        } else {
            match size {
                1 => adapter.read_byte_zext(addr),
                2 => adapter.read_half_zext(addr),
                4 => adapter.read_word_zext(addr),
                _ => adapter.read_dword(addr),
            }
        }
    }

    /// Map a data-port error onto an abstract-command fault.
    ///
    /// Misaligned and target rejection stay the M-mode exception of Debug
    /// Spec 1.0 §3.7.1.3. Backend, protocol, and a poisoned lock are §3.14
    /// `cmderr` 7 and do not latch. `Unknown` may already have side effects,
    /// so it uses the instruction path's sticky terminal latch and is also
    /// `cmderr` 7.
    fn debug_mem_fault(&mut self, error: MemoryError) -> DebugMemFault {
        match error {
            MemoryError::Misaligned(_, _) => DebugMemFault::Misaligned,
            MemoryError::Unknown(message) => {
                let _ = self.unresolved_physical_failure(self.state.pc, message);
                DebugMemFault::Other
            }
            MemoryError::Backend(_) | MemoryError::Protocol(_) => DebugMemFault::Other,
            _ => DebugMemFault::AccessFault,
        }
    }

    /// Execute one program-buffer opcode through the shared instruction engine.
    ///
    /// The Hart must be in Debug Mode. Execution uses M privilege, masked
    /// interrupts and no automatic counter charge. `pc` and privilege are
    /// restored so `dpc` sequencing is untouched. Explicit CSR, GPR and
    /// memory writes keep their effects.
    pub fn debug_execute(&mut self, word: u32) -> DebugExecOutcome {
        if !self.debug.halted {
            return DebugExecOutcome::Failure(SimulatorFailure {
                pc: self.state.pc,
                kind: SimulatorFailureKind::Invariant,
                message: "debug_execute requires Debug Mode".to_string(),
            });
        }
        if let Some(failure) = &self.unresolved_physical_access {
            return DebugExecOutcome::Failure(failure.clone());
        }
        if let Some(done) = self.debug_csr_instruction(word) {
            return done;
        }
        let saved_pc = self.state.pc;
        let saved_privilege = self.state.privilege;
        let saved_virtualized = self.state.virtualized;
        let saved_wfi = self.wfi_wait;
        let saved_observation = self.observation_demand;
        self.sync_csr_extension_metadata();
        self.observation_demand = false;
        self.memory_journal = None;
        self.state.privilege = PrivilegeMode::Machine;
        self.state.csr.set_privilege(PrivilegeMode::Machine);
        self.state.virtualized = false;
        self.state.csr.set_virtualized(false);
        self.debug_word = Some(word);
        let outcome = self.execute_instruction();
        self.debug_word = None;
        self.state.pc = saved_pc;
        self.state.privilege = saved_privilege;
        self.state.csr.set_privilege(saved_privilege);
        self.state.virtualized = saved_virtualized;
        self.state.csr.set_virtualized(saved_virtualized);
        self.wfi_wait = saved_wfi;
        self.observation_demand = saved_observation;
        self.state.regs[0] = 0;
        match outcome {
            StepOutcome::InstructionRetired(_) => DebugExecOutcome::Completed,
            StepOutcome::InstructionInProgress(_) => DebugExecOutcome::Failure(SimulatorFailure {
                pc: saved_pc,
                kind: SimulatorFailureKind::Invariant,
                message:
                    "InstructionInProgress is forbidden in Debug Mode program-buffer execution"
                        .to_string(),
            }),
            StepOutcome::DebugHalted { .. } => DebugExecOutcome::Ebreak,
            StepOutcome::TrapEntered(_) => DebugExecOutcome::Exception,
            StepOutcome::SimulatorFailure(failure) => DebugExecOutcome::Failure(failure),
            StepOutcome::Waiting => DebugExecOutcome::Completed,
        }
    }

    /// Zicsr access to the Hart-owned Sdext CSRs (`0x7b0`-`0x7b3`). Returns
    /// `None` for any other instruction so the shared engine handles it.
    fn debug_csr_instruction(&mut self, word: u32) -> Option<DebugExecOutcome> {
        if word & 0x7f != 0x73 {
            return None;
        }
        let funct3 = (word >> 12) & 7;
        let csr = (word >> 20) as u16;
        if funct3 == 0 || funct3 == 4 || !(0x7b0..=0x7b3).contains(&csr) {
            return None;
        }
        let rd = ((word >> 7) & 0x1f) as usize;
        let field = ((word >> 15) & 0x1f) as usize;
        let operand = if funct3 >= 5 {
            field as u64
        } else {
            self.state.regs[field]
        };
        let old = match csr {
            0x7b0 => self.debug.read_dcsr(),
            0x7b1 => self.debug.dpc,
            0x7b2 => self.debug.dscratch0,
            _ => self.debug.dscratch1,
        };
        // CSRRW/CSRRWI always write. CSRRS/CSRRC (and immediates) write only
        // when the source field is nonzero.
        let new = match funct3 & 3 {
            1 => Some(operand),
            2 => (field != 0).then_some(old | operand),
            _ => (field != 0).then_some(old & !operand),
        };
        if let Some(value) = new {
            match csr {
                0x7b0 => self.debug.write_dcsr(value),
                0x7b1 => {
                    self.debug.write_dpc(value);
                }
                0x7b2 => self.debug.dscratch0 = value,
                _ => self.debug.dscratch1 = value,
            }
        }
        if rd != 0 {
            self.state.regs[rd] = old;
        }
        Some(DebugExecOutcome::Completed)
    }

    /// D6: control transfers, PC-dependent and privilege-changing opcodes
    /// are rejected in the program buffer.
    fn debug_forbidden(instruction: &DecodedInstruction) -> bool {
        matches!(
            instruction.opcode,
            Opcode::Jal | Opcode::Jalr | Opcode::Branch | Opcode::Auipc
        ) || matches!(
            instruction.raw,
            0x0000_0073 | 0x3020_0073 | 0x1020_0073 | 0x7b20_0073
        )
    }

    /// Execute one Hart turn and return its typed semantic outcome.
    ///
    /// Architectural exceptions are entered here and returned as
    /// [`StepOutcome::TrapEntered`].  Only host/backend or invariant failures
    /// use [`StepOutcome::SimulatorFailure`]; no error-string inspection is
    /// involved in that classification.
    pub fn step_outcome(&mut self) -> StepOutcome {
        self.step_transition(false).outcome
    }

    /// Execute once and optionally materialize authoritative completed Hart
    /// facts. There is no observer callback during this call. Delivery is an
    /// outer operation on the returned immutable observation.
    pub fn step_transition(&mut self, observe: bool) -> HartTransition {
        self.state.csr.begin_observation(false);
        self.sync_csr_extension_metadata();
        if !self.hypervisor || self.state.privilege == PrivilegeMode::Machine {
            self.state.virtualized = false;
            self.state.csr.set_virtualized(false);
        }
        let before = observe.then(|| self.state.clone());
        let before_pc = self.state.pc;
        let before_privilege = self.state.privilege;
        let minstret_before = self.state.csr.minstret_value();
        self.observation_demand = observe;
        self.observed_before_ext = None;
        self.observed_ext_vrf = None;
        self.memory_journal = observe.then(|| RefCell::new(Vec::new()));
        self.gpr_destinations = 0;
        let (outcome, instruction_attempted, stepped) = self.execute_turn();
        // A single-step publishes DebugHalted. The retirement or trap that
        // D9 already counted is still the control fact and the observation.
        let fact = stepped.as_ref().unwrap_or(&outcome);
        let control = ControlFacts {
            before_pc,
            after_pc: self.state.pc,
            before_privilege,
            after_privilege: self.state.privilege,
            instruction_attempted,
            retired: matches!(fact, StepOutcome::InstructionRetired(_)),
            trap_entered: matches!(fact, StepOutcome::TrapEntered(_)),
            minstret_before,
            minstret_after: self.state.csr.minstret_value(),
        };
        let memory = self.memory_journal.take().map(RefCell::into_inner);
        let before_ext = self.observed_before_ext.take();
        let precomputed_vrf = self.observed_ext_vrf.take();
        let observation = before.and_then(|before| {
            let ext_obs = match (precomputed_vrf, before_ext.as_ref()) {
                (Some(vrf), _) => Some(observation::ExtObservation::PrecomputedVrf(vrf)),
                (None, Some((idx, st))) => {
                    Some(observation::ExtObservation::Pending(*idx, st.as_ref()))
                }
                (None, None) => None,
            };
            observation::build(
                &before,
                &mut self.state,
                ext_obs,
                &self.ext_states,
                fact,
                self.gpr_destinations,
                memory.unwrap_or_default(),
            )
        });
        self.state.csr.begin_observation(false);
        self.state.csr.begin_fp_csr_observation(false);
        self.state.fpr.begin_observation(false);
        self.observation_demand = false;
        self.gpr_destinations = 0;
        HartTransition {
            outcome,
            control,
            observation,
        }
    }

    /// Return the outcome, whether an instruction attempt began, and the
    /// instruction or trap a single-step wrapped, when one committed.
    fn execute_turn(&mut self) -> (StepOutcome, bool, Option<StepOutcome>) {
        if let Some(failure) = &self.unresolved_physical_access {
            return (StepOutcome::SimulatorFailure(failure.clone()), false, None);
        }

        // CoreState is the architectural mode authority at this boundary.
        // Keep CSR access checks synchronized even when a debugger/test edits
        // the public state through `state_mut`.
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }
        if self.state.csr.virtualized() != self.state.virtualized {
            self.state.csr.set_virtualized(self.state.virtualized);
        }
        self.sync_csr_extension_metadata();

        // Debug Mode does not retire. A repeated call keeps the recorded cause.
        if self.debug.halted {
            let cause = self
                .debug
                .cause
                .expect("Debug Mode records the cause that entered it");
            return (
                StepOutcome::DebugHalted {
                    cause,
                    completed_turn: false,
                },
                false,
                None,
            );
        }

        // haltreq is higher than a takeable interrupt and higher than step.
        // Debug 1.0 cause-priority table. Contract D6. A waiting WFI has
        // already retired, so dpc is that instruction plus 4.
        if self.debug.haltreq {
            return (
                self.enter_debug(DebugCause::HaltReq, self.state.pc, false),
                false,
                None,
            );
        }

        // Setting `step` while already in a WFI wait returns Waiting.
        if self.wfi_wait {
            let wake = self.state.csr.mip() & self.state.csr.mie() != 0;
            if !wake {
                return (StepOutcome::Waiting, false, None);
            }
            self.wfi_wait = false;
        }

        // stepie is fixed 0, so a takeable interrupt waits until after the step.
        if self.debug.take_interrupt_this_turn() {
            if let Some(cause) = self.accepted_interrupt() {
                // Privileged §3.1.9 evaluates the interrupt before the next
                // instruction. A takeable pending interrupt is taken at this
                // PC, including a WFI. mepc is that address.
                return (
                    self.enter_trap(Trap::Interrupt(cause), self.state.pc, 0, None),
                    false,
                    None,
                );
            }
        }

        let outcome = self.execute_instruction();
        if self.debug.step {
            let stepped = match &outcome {
                StepOutcome::InstructionRetired(_) | StepOutcome::TrapEntered(_) => {
                    Some(outcome.clone())
                }
                _ => None,
            };
            return (self.finish_step(outcome), true, stepped);
        }
        (outcome, true, None)
    }

    fn enter_debug(&mut self, cause: DebugCause, dpc: u64, completed_turn: bool) -> StepOutcome {
        self.debug.halted = true;
        self.debug.cause = Some(cause);
        self.debug.prv = self.state.privilege;
        self.debug.v = self.hypervisor && self.state.virtualized;
        self.debug.dpc = debug_mode::legal_dpc(dpc, self.isa.allows_compressed());
        self.clear_reservation();
        self.wfi_wait = false;
        StepOutcome::DebugHalted {
            cause,
            completed_turn,
        }
    }

    fn finish_step(&mut self, outcome: StepOutcome) -> StepOutcome {
        match outcome {
            StepOutcome::DebugHalted { .. }
            | StepOutcome::SimulatorFailure(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::Waiting => outcome,
            StepOutcome::InstructionRetired(retired) => {
                self.wfi_wait = false;
                self.enter_debug(DebugCause::Step, retired.next_pc, true)
            }
            StepOutcome::TrapEntered(_) => self.enter_debug(DebugCause::Step, self.state.pc, true),
        }
    }

    fn accepted_interrupt(&self) -> Option<InterruptCause> {
        const PRIORITY: [(u64, InterruptCause); 10] = [
            (
                1u64 << (InterruptCause::MachineExternal as u32),
                InterruptCause::MachineExternal,
            ),
            (
                1u64 << (InterruptCause::MachineSoftware as u32),
                InterruptCause::MachineSoftware,
            ),
            (
                1u64 << (InterruptCause::MachineTimer as u32),
                InterruptCause::MachineTimer,
            ),
            (
                1u64 << (InterruptCause::SupervisorExternal as u32),
                InterruptCause::SupervisorExternal,
            ),
            (
                1u64 << (InterruptCause::SupervisorSoftware as u32),
                InterruptCause::SupervisorSoftware,
            ),
            (
                1u64 << (InterruptCause::SupervisorTimer as u32),
                InterruptCause::SupervisorTimer,
            ),
            (
                1u64 << (InterruptCause::VirtualSupervisorExternal as u32),
                InterruptCause::VirtualSupervisorExternal,
            ),
            (
                1u64 << (InterruptCause::VirtualSupervisorSoftware as u32),
                InterruptCause::VirtualSupervisorSoftware,
            ),
            (
                1u64 << (InterruptCause::VirtualSupervisorTimer as u32),
                InterruptCause::VirtualSupervisorTimer,
            ),
            (
                1u64 << (InterruptCause::LocalCounterOverflow as u32),
                InterruptCause::LocalCounterOverflow,
            ),
        ];
        let mip_mie = self.state.csr.mip() & self.state.csr.mie();
        if mip_mie == 0 {
            return None;
        }
        let mideleg = self.state.csr.mideleg();
        let m_enabled = self.state.privilege != PrivilegeMode::Machine
            || (self.state.csr.mstatus() & crate::csr::mstatus::MIE) != 0;
        if m_enabled {
            let m_pending = mip_mie & !mideleg;
            if m_pending != 0 {
                if let Some((_, cause)) = PRIORITY.into_iter().find(|(bit, _)| m_pending & bit != 0)
                {
                    return Some(cause);
                }
            }
        }
        if self.state.privilege == PrivilegeMode::Machine {
            return None;
        }
        let hypervisor = self.state.csr.hypervisor();
        let v = hypervisor && self.state.virtualized;
        let hideleg = if hypervisor {
            self.state.csr.hideleg()
        } else {
            0
        };
        // Per Privileged Spec §18.5.1, select by target privilege first (M -> HS -> VS),
        // then interrupt priority within that target privilege. HS-level interrupts are
        // always globally enabled while V=1, and include non-hideleg virtual interrupts.
        let hs_enabled = v
            || match self.state.privilege {
                PrivilegeMode::Supervisor => {
                    (self.state.csr.mstatus() & crate::csr::mstatus::SIE) != 0
                }
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
        if hs_enabled {
            let hs_pending = mip_mie & mideleg & !hideleg;
            if hs_pending != 0 {
                return PRIORITY
                    .into_iter()
                    .find(|(bit, _)| hs_pending & bit != 0)
                    .map(|(_, cause)| cause);
            }
        }
        if v {
            let vs_enabled = match self.state.privilege {
                PrivilegeMode::Supervisor => {
                    (self.state.csr.vsstatus() & crate::csr::mstatus::SIE) != 0
                }
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
            if vs_enabled {
                let vs_pending = mip_mie & mideleg & hideleg;
                if vs_pending != 0 {
                    return PRIORITY
                        .into_iter()
                        .find(|(bit, _)| vs_pending & bit != 0)
                        .map(|(_, cause)| cause);
                }
            }
        }
        None
    }

    /// One parcel fetch's raw bytes. `va`/`paddr` are the same address
    /// before and after translation; the typed compatibility route converts
    /// `va` by the configured base while the raw port takes `paddr`.
    fn fetch_parcel(
        &mut self,
        va: u64,
        paddr: u64,
        width: PhysicalWidth,
    ) -> Result<u64, MemoryError> {
        if let Some(access) = self.instruction_access.as_ref() {
            let mut port = access
                .lock()
                .map_err(|_| MemoryError::Backend("failed to lock instruction access".into()))?;
            let adapter = self.physical_adapter(&mut *port, None);
            let raw = adapter.read_raw(paddr, width, PhysicalAccessKind::Fetch)?;
            Ok(u64::from_le_bytes(raw))
        } else {
            let offset = va
                .checked_sub(self.base_addr)
                .ok_or(MemoryError::InvalidAddress(va))?;
            let mem = self
                .instruction_mem
                .lock()
                .map_err(|_| MemoryError::Backend("failed to lock instruction memory".into()))?;
            match width {
                PhysicalWidth::Halfword => mem.read_half(offset).map(u64::from),
                PhysicalWidth::Word => mem.read_word(offset).map(u64::from),
                _ => unreachable!("instruction fetch is a halfword or word parcel"),
            }
        }
    }

    /// One complete fetch attempt: the parcels this instruction occupies.
    ///
    /// Contract D4. Under `rv64ima` this is the single aligned 4-byte
    /// transaction. Under `rv64imac` it is the 16-bit parcel at `pc`, plus a
    /// second parcel at `pc + 2` only when the first's low two bits are
    /// `0b11`. Each parcel is translated separately, so a straddling
    /// instruction's second parcel can fault on another page while the
    /// first already arrived.
    ///
    /// On success the returned bits are what the Hart decodes — the
    /// original parcel for a compressed instruction — and the length is 2
    /// or 4. A parcel failure is surfaced as the step's fetch fault with
    /// `tval` set to that parcel's virtual address; the first parcel's
    /// fault is reached before the second fetch is ever issued, so
    /// first-parcel priority is structural.
    fn fetch_parcels(&mut self, pc_before: u64) -> Result<(u32, u8), StepOutcome> {
        let width = if self.isa.allows_compressed() {
            PhysicalWidth::Halfword
        } else {
            PhysicalWidth::Word
        };
        let first = self.translate_address(
            pc_before,
            width.bytes(),
            translation::AccessKind::Fetch,
            pc_before,
            None,
        )?;
        let first_bits = match self.fetch_parcel(pc_before, first, width) {
            Ok(bits) => bits,
            Err(error) => return Err(self.fetch_fault(pc_before, pc_before, error)),
        };
        if !self.isa.allows_compressed() || first_bits & 0b11 != 0b11 {
            // rv64ima: the fetched word is the instruction (D4, unchanged).
            // rv64imac: a compressed instruction occupies only its first
            // parcel.
            return Ok((first_bits as u32, width.bytes() as u8));
        }
        let second_va = pc_before.wrapping_add(2);
        let second = self.translate_address(
            second_va,
            2,
            translation::AccessKind::Fetch,
            pc_before,
            None,
        )?;
        let second_bits = match self.fetch_parcel(second_va, second, PhysicalWidth::Halfword) {
            Ok(bits) => bits,
            // A second-parcel fault reports `tval` as that parcel's
            // virtual address while `xepc` is the instruction's pc (D4).
            Err(error) => return Err(self.fetch_fault(pc_before, second_va, error)),
        };
        Ok(((second_bits << 16 | first_bits) as u32, 4))
    }

    /// Classify a raw fetch transaction failure. Rejection, misalignment and
    /// out-of-bounds are an instruction access fault at `tval_va`; backend
    /// and protocol completions are simulator failures and `Unknown` latches
    /// the sticky quarantine — never a guest trap.
    fn fetch_fault(&mut self, pc_before: u64, tval_va: u64, error: MemoryError) -> StepOutcome {
        match error {
            MemoryError::InvalidAddress(_)
            | MemoryError::Misaligned(_, _)
            | MemoryError::OutOfBounds => self.enter_trap(
                Trap::Exception(ExceptionCause::InstructionAccessFault),
                pc_before,
                tval_va,
                None,
            ),
            MemoryError::Backend(message) | MemoryError::Protocol(message) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, message)
            }
            MemoryError::Unknown(message) => self.unresolved_physical_failure(pc_before, message),
        }
    }

    /// The `mtval` an illegal fetch reports for `instruction` (archived Zca
    /// contract D2; F/D contract D8).
    ///
    /// A fetched word whose low two bits are not `0b11` does not encode a
    /// 32-bit instruction: its low half is a 16-bit encoding. Pinned Spike
    /// reads the first parcel before it knows the length and reports that
    /// parcel zero-extended, and the D8 Zcd controls require the same value
    /// under `rv64imafd`. `rv64imac` fetches parcels directly, so this value
    /// is already the parcel there. The `rv64ima` profile keeps its
    /// pre-milestone full-word value (contract §1: unchanged, bit for bit).
    fn illegal_word_tval(&self, instruction: u32) -> u64 {
        if self.isa.has_fp() && instruction & 0b11 != 0b11 {
            u64::from(instruction & 0xffff)
        } else {
            u64::from(instruction)
        }
    }

    fn decode_instruction_or_extension(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> Result<DecodedInstruction, StepOutcome> {
        if instruction_length == 2 {
            // Contract D8: only the profile that also implements Zcd expands
            // the four FP-compressed parcels. Every other compressed profile
            // keeps them FP-illegal, so they trap with the parcel in `tval`.
            let compressed = if self.isa.has_zcd() {
                crate::isa::rv64c::CompressedDecoder::with_profile(
                    crate::isa::rv64c::ZcaProfile::Zcd,
                )
            } else {
                crate::isa::rv64c::CompressedDecoder::new()
            };
            return match compressed.decode_16bit(instruction as u16) {
                Ok(decoded) => Ok(decoded),
                Err(_) => {
                    if let Some(matched) = self
                        .extensions
                        .as_ref()
                        .and_then(|reg| reg.lookup_instruction(instruction, 2))
                    {
                        return Err(self.execute_extension_instruction(
                            matched,
                            pc_before,
                            instruction,
                            2,
                        ));
                    }
                    Err(self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    ))
                }
            };
        }

        match self
            .decoder
            .decode_with_rva23(instruction, self.isa.has_rva23_scalar())
        {
            Ok(decoded) => Ok(decoded),
            Err(error) => Err(match error {
                DecodeError::InvalidInstruction(_) | DecodeError::ReservedInstruction => {
                    if let Some(matched) = self
                        .extensions
                        .as_ref()
                        .and_then(|reg| reg.lookup_instruction(instruction, 4))
                    {
                        return Err(self.execute_extension_instruction(
                            matched,
                            pc_before,
                            instruction,
                            4,
                        ));
                    }
                    self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    )
                }
                DecodeError::UnimplementedInstruction => self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::UnsupportedLegalInstruction,
                    "decoded legal instruction is not implemented",
                ),
            }),
        }
    }

    /// Data translation (D2, D3, D6, D9). The Sv39 walk runs on the data
    /// port for every load, store, and AMO effective address before the
    /// executor issues its own access, returning `(translation_delta, translated_pa)`.
    fn translate_data_access(
        &mut self,
        decoded: &DecodedInstruction,
        data_access: Option<(bool, u64, u64)>,
        pc_before: u64,
        instruction: u32,
    ) -> Result<(Option<u64>, Option<u64>), StepOutcome> {
        let Some((is_store, address, width)) = data_access else {
            return Ok((None, None));
        };
        let kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };
        let is_rmw_amo = decoded.opcode == Opcode::Amo
            && !Self::is_load_reserved(decoded)
            && ((decoded.raw >> 27) & 0x1f) != 0b00011;
        let check_mode = if is_rmw_amo {
            translation::PhysicalCheckMode::ReadAndWrite
        } else {
            translation::PhysicalCheckMode::Standard
        };
        let paddr = self.translate_address_with_mode(
            address,
            width as usize,
            kind,
            check_mode,
            pc_before,
            Some(instruction),
        )?;
        Ok((Some(paddr.wrapping_sub(address)), Some(paddr)))
    }

    /// True when `decoded` cannot mutate `CoreState` before returning an error,
    /// allowing unobserved non-debug execution directly on `self.state`.
    fn can_execute_in_place(decoded: &DecodedInstruction) -> bool {
        matches!(
            decoded.opcode,
            Opcode::Lui
                | Opcode::Auipc
                | Opcode::Jal
                | Opcode::Jalr
                | Opcode::Branch
                | Opcode::Load
                | Opcode::Store
                | Opcode::OpImm
                | Opcode::Op
                | Opcode::OpImm32
                | Opcode::Op32
                | Opcode::MiscMem
        )
    }

    fn execute_with_optional_journal(
        executor: &mut Executor,
        config: &DispatchMemoryConfig<'_>,
        decoded: &DecodedInstruction,
        target_state: &mut CoreState,
        view: &mut dyn MemoryInterface,
        translation_delta: u64,
    ) -> Result<(Option<crate::csr::CsrAccess>, Option<u8>), DispatchExecError> {
        let result = if config.memory_journal.is_some() {
            let mut memory = ObservedMemory::new(
                view,
                config.memory_journal,
                config.base_addr,
                translation_delta,
            );
            executor.execute_transition(decoded, target_state, &mut memory)
        } else {
            executor.execute_transition(decoded, target_state, view)
        };
        result.map_err(DispatchExecError::Execute)
    }

    fn dispatch_execute_with_memory(
        executor: &mut Executor,
        config: &DispatchMemoryConfig<'_>,
        target_state: &mut CoreState,
        decoded: &DecodedInstruction,
    ) -> Result<ExecutedTransition, DispatchExecError> {
        if let (Opcode::Amo, Some(access)) = (decoded.opcode, config.data_access_port) {
            // The standard A8 route (dev-plan §7.1/§7.2): one admitted AMO/
            // LR/SC issues exactly one atomic envelope through the same
            // validated data port the ordinary accesses use. The port mutex
            // is the outer lock for the complete Hart step, so the backend's
            // conditional section is covered by exactly one lock domain and
            // no Hart state is touched inside it.
            let mut port = access.lock().map_err(|_| {
                DispatchExecError::HostBackend("failed to lock physical data access")
            })?;
            let mut atomic_view = Self::build_physical_atomic_adapter(
                &mut *port,
                config.base_addr,
                config.physical_storage_alignment,
                config.translation_delta,
                config.memory_journal,
            );
            let committed =
                crate::isa::rv64a::execute_amo_port(decoded, target_state, &mut atomic_view)
                    .map_err(DispatchExecError::Execute)?;
            return Ok(ExecutedTransition {
                csr_access: None,
                destination: decoded.rd,
                committed_port_store: committed,
            });
        }

        if !Self::uses_non_atomic_access(decoded) && decoded.opcode != Opcode::Amo {
            let mut no_mem = NoMemory;
            let (csr_access, destination) = executor
                .execute_transition(decoded, target_state, &mut no_mem)
                .map_err(DispatchExecError::Execute)?;
            return Ok(ExecutedTransition {
                csr_access,
                destination,
                committed_port_store: false,
            });
        }

        if let (true, Some(access)) = (
            Self::uses_non_atomic_access(decoded),
            config.data_access_port,
        ) {
            let mut port = access.lock().map_err(|_| {
                DispatchExecError::HostBackend("failed to lock physical data access")
            })?;
            let mut physical_view = Self::build_physical_adapter(
                &mut *port,
                config.base_addr,
                config.physical_storage_alignment,
                config.translation_delta,
            );
            let (csr_access, destination) = Self::execute_with_optional_journal(
                executor,
                config,
                decoded,
                target_state,
                &mut physical_view,
                config.translation_delta.unwrap_or(0),
            )?;
            return Ok(ExecutedTransition {
                csr_access,
                destination,
                committed_port_store: matches!(config.data_access, Some((true, _, _))),
            });
        }

        // Legacy typed view for cores created without physical ports, or legacy
        // AMO when no physical data port is attached. Hold the outer
        // data-memory lock for the complete Executor/helper call.
        let mut mem = config
            .data_mem
            .lock()
            .map_err(|_| DispatchExecError::HostBackend("failed to lock data memory"))?;
        let mut legacy_view = LegacyTypedMemoryAdapter::new(&mut *mem, config.base_addr);
        let (csr_access, destination) = Self::execute_with_optional_journal(
            executor,
            config,
            decoded,
            target_state,
            &mut legacy_view,
            0,
        )?;
        Ok(ExecutedTransition {
            csr_access,
            destination,
            committed_port_store: false,
        })
    }

    fn settle_execute_error(
        &mut self,
        error: DispatchExecError,
        instruction: &DecodedInstruction,
        pc_before: u64,
        raw: u32,
    ) -> StepOutcome {
        match error {
            DispatchExecError::Execute(err) => {
                self.classify_execute_error(err, instruction, pc_before, raw)
            }
            DispatchExecError::HostBackend(msg) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, msg)
            }
        }
    }

    pub(super) fn finalize_single_step_retirement(
        &mut self,
        mut plan: SingleStepRetirePlan,
    ) -> StepOutcome {
        let privilege = self.state.privilege;
        let virtualized = self.state.virtualized;
        let debugging = self.debug_word.is_some();

        let (next_pc, next_privilege, minstret, invalidate_fast_from_csr) = {
            let target_state = plan.staged.as_mut().unwrap_or(&mut self.state);
            target_state.instruction_length = plan.instruction_length;
            // Executor-owned taken branches/jumps/returns leave PC in place;
            // ordinary instructions receive their `pc + length` fall-through
            // (contract D5).
            if !target_state.branch_taken {
                target_state.pc = target_state
                    .pc
                    .wrapping_add(u64::from(plan.instruction_length));
            }
            target_state.regs[0] = 0;

            let minstret = if plan.explicit_minstret_write || debugging {
                target_state.csr.minstret_value()
            } else {
                target_state
                    .csr
                    .increment_minstret_with_inhibit(plan.pre_mcountinhibit)
            };
            if !plan.explicit_mcycle_write && !debugging {
                target_state
                    .csr
                    .increment_mcycle_with_inhibit(plan.pre_mcountinhibit);
            }
            if !debugging
                && plan.instruction_length == 4
                && (plan.instruction & 0x0000_707F) == 0x0000_000F
                && plan.instruction != 0x8330_000F
                && !(self.isa.has_rva23_scalar() && plan.instruction == 0x0100_000F)
            {
                target_state.csr.record_hpm_event_in_mode(
                    crate::csr::mhpmevent::EVENT_FENCE,
                    privilege,
                    virtualized,
                );
            }
            let invalidate_fast_from_csr = target_state.csr.take_fast_cache_invalidation();
            (
                target_state.pc,
                target_state.privilege,
                minstret,
                invalidate_fast_from_csr,
            )
        };

        self.gpr_destinations = plan.gpr_destinations & !1u32;

        if let Some(staged) = plan.staged {
            if self.state.reservation.is_some() && (plan.is_lr || staged.reservation.is_none()) {
                if let Some(discarded) = self.state.reservation.take() {
                    self.release_ram_reservation(&discarded);
                }
            }
            self.state = staged;
        }

        if invalidate_fast_from_csr || plan.invalidate_fast_cache {
            self.invalidate_fast_cache();
        }

        match plan.tlb_invalidation {
            SingleStepTlbInvalidation::None => {}
            SingleStepTlbInvalidation::All => self.invalidate_tlb(),
            SingleStepTlbInvalidation::Fence => {
                let raw = plan.instruction;
                let rs1 = ((raw >> 15) & 0x1F) as usize;
                let rs2 = ((raw >> 20) & 0x1F) as usize;
                let is_sfence_or_sinval =
                    Self::is_sfence_vma(raw) || (self.svinval && Self::is_sinval_vma(raw));
                let is_hfence_vvma = self.state.csr.hypervisor()
                    && (Self::is_hfence_vvma(raw) || (self.svinval && Self::is_hinval_vvma(raw)));
                let is_hfence_gvma = self.state.csr.hypervisor()
                    && (Self::is_hfence_gvma(raw) || (self.svinval && Self::is_hinval_gvma(raw)));
                if is_sfence_or_sinval {
                    let vaddr = self.state.regs[rs1];
                    let asid =
                        (self.state.regs[rs2] & crate::csr::SATP_ASID_IMPLEMENTED_MASK) as u16;
                    if self.state.csr.hypervisor() && self.state.virtualized {
                        let vmid = self.state.csr.hgatp_vmid();
                        match (rs1 != 0, rs2 != 0) {
                            (false, false) => self.invalidate_tlb_vmid(vmid),
                            (false, true) => self.invalidate_tlb_vmid_asid(vmid, asid),
                            (true, false) => self.invalidate_tlb_vmid_va(vmid, vaddr),
                            (true, true) => self.invalidate_tlb_vmid_va_asid(vmid, vaddr, asid),
                        }
                    } else {
                        match (rs1 != 0, rs2 != 0) {
                            (false, false) => self.invalidate_tlb_host(),
                            (false, true) => self.invalidate_tlb_asid(asid),
                            (true, false) => self.invalidate_tlb_va(vaddr),
                            (true, true) => self.invalidate_tlb_va_asid(vaddr, asid),
                        }
                    }
                } else if is_hfence_vvma {
                    let vaddr = self.state.regs[rs1];
                    let asid =
                        (self.state.regs[rs2] & crate::csr::SATP_ASID_IMPLEMENTED_MASK) as u16;
                    let vmid = self.state.csr.hgatp_vmid();
                    match (rs1 != 0, rs2 != 0) {
                        (false, false) => self.invalidate_tlb_vmid(vmid),
                        (false, true) => self.invalidate_tlb_vmid_asid(vmid, asid),
                        (true, false) => self.invalidate_tlb_vmid_va(vmid, vaddr),
                        (true, true) => self.invalidate_tlb_vmid_va_asid(vmid, vaddr, asid),
                    }
                } else if is_hfence_gvma {
                    let gpa = self.state.regs[rs1].wrapping_shl(2);
                    let vmid = (self.state.regs[rs2] & (crate::csr::HGATP_VMID_MASK >> 44)) as u16;
                    match (rs1 != 0, rs2 != 0) {
                        (false, false) => self.invalidate_tlb_all_virtualized(),
                        (false, true) => self.invalidate_tlb_vmid(vmid),
                        (true, false) => self.invalidate_tlb_gpa(gpa),
                        (true, true) => self.invalidate_tlb_gpa_vmid(gpa, vmid),
                    }
                }
            }
        }

        self.emit_verbose_step_log(plan.pc_before, next_pc, plan.instruction);

        if plan.allow_wfi_wait && plan.instruction == 0x1050_0073 && !debugging {
            let wake = self.state.csr.mip() & self.state.csr.mie() != 0;
            self.wfi_wait = !wake;
        }

        StepOutcome::InstructionRetired(InstructionRetired {
            pc: plan.pc_before,
            next_pc,
            instruction: plan.instruction,
            instruction_length: plan.instruction_length,
            privilege,
            next_privilege,
            minstret,
            explicit_minstret_write: plan.explicit_minstret_write,
        })
    }

    fn emit_verbose_step_log(&self, pc_before: u64, next_pc: u64, instruction: u32) {
        if !self.verbose {
            return;
        }
        eprintln!(
            "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
            pc_before, next_pc, self.state.branch_taken, instruction
        );
        eprintln!(
            "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
            self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
        );
        #[cfg(test)]
        VERBOSE_STEP_LOG_CAPTURE.with(|capture| {
            if let Some(lines) = capture.borrow_mut().as_mut() {
                lines.push(format!(
                    "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
                    pc_before, next_pc, self.state.branch_taken, instruction
                ));
                lines.push(format!(
                    "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
                    self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
                ));
            }
        });
    }

    fn commit_retire(
        &mut self,
        ctx: RetireContext<'_>,
        transition: ExecutedTransition,
        staged: Option<CoreState>,
    ) -> StepOutcome {
        self.finish_hart_store_tlb_tracking(
            ctx.pre_store_gen,
            ctx.translated_data_pa,
            ctx.data_access,
            transition.committed_port_store,
        );

        if ctx.decoded.opcode == Opcode::Amo && self.data_access.is_none() {
            if let Some(journal) = &self.memory_journal {
                observation::typed_atomic(ctx.decoded, &self.state, journal);
            }
        }

        let explicit_minstret_write = transition
            .csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MINSTRET && access.wrote);
        let explicit_mcycle_write = transition
            .csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MCYCLE && access.wrote);
        let is_fence_i = ctx.decoded.opcode == Opcode::MiscMem
            && ctx.decoded.funct3 == Some(crate::decode::Funct3::Sll);
        let is_sinval_or_hinval = self.svinval
            && (Self::is_sinval_vma(ctx.instruction)
                || (self.state.csr.hypervisor()
                    && (Self::is_hinval_vvma(ctx.instruction)
                        || Self::is_hinval_gvma(ctx.instruction))));

        self.finalize_single_step_retirement(SingleStepRetirePlan {
            pc_before: ctx.pc_before,
            instruction: ctx.instruction,
            instruction_length: ctx.instruction_length,
            gpr_destinations: Self::gpr_destination_mask(transition.destination),
            explicit_minstret_write,
            explicit_mcycle_write,
            pre_mcountinhibit: ctx.pre_mcountinhibit,
            invalidate_fast_cache: is_fence_i || is_sinval_or_hinval,
            tlb_invalidation: SingleStepTlbInvalidation::Fence,
            is_lr: Self::is_load_reserved(ctx.decoded),
            allow_wfi_wait: true,
            staged,
        })
    }

    #[inline]
    pub(super) fn gpr_destination_mask(destination: Option<u8>) -> u32 {
        destination.filter(|&d| d != 0).map_or(0, |d| 1u32 << d)
    }

    fn execute_instruction(&mut self) -> StepOutcome {
        let pc_before = self.state.pc;
        let pre_mcountinhibit = self.state.csr.mcountinhibit();
        self.state.branch_taken = false;
        self.current_instruction_length = 4;

        // The misaligned fetch check uses bit 0 under IALIGN=16 and bits
        // 1:0 under IALIGN=32 (contract D5), before any fetch transaction.
        if self.debug_word.is_none() && pc_before & (self.isa.ialign_bytes() - 1) != 0 {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::InstructionAddressMisaligned),
                pc_before,
                pc_before,
                None,
            );
        }

        // Instruction fetch. Under `rv64imac` the Hart fetches per 16-bit
        // parcel (contract D4, ADR-0002 2026-11-03); under `rv64ima` the
        // one aligned 4-byte transaction is unchanged. A fault in either
        // parcel retires nothing and leaves no partial effect.
        let (instruction, instruction_length) = if let Some(word) = self.debug_word {
            // Contract D8: under IALIGN=16 a program-buffer grant is the
            // 16-bit parcel the DM sliced from the buffer stream whenever
            // its low two bits are not `0b11`; otherwise it is a whole
            // word. IALIGN=32 grants stay whole words.
            if self.isa.allows_compressed() && word & 0b11 != 0b11 {
                (word & 0xffff, 2u8)
            } else {
                (word, 4u8)
            }
        } else {
            match self.fetch_parcels(pc_before) {
                Ok(fetched) => {
                    // The fetch has completed and the instruction has not
                    // retired. `haltreq` is not sampled again until the
                    // next Hart boundary.
                    #[cfg(test)]
                    if self.inject_haltreq_after_fetch {
                        self.debug.haltreq = true;
                    }
                    fetched
                }
                Err(outcome) => return outcome,
            }
        };
        self.current_instruction_length = instruction_length;

        let decoded = match self.decode_instruction_or_extension(
            pc_before,
            instruction,
            instruction_length,
        ) {
            Ok(decoded) => decoded,
            Err(outcome) => return outcome,
        };

        if self.is_illegal_encoding(&decoded) {
            // If the raw bits are NOT an enabled base-profile instruction (e.g., an unclaimed
            // sub-encoding inside a shared standard major opcode like OP or LOAD-FP), consult
            // the registered extension decode overlay (ADR-0005 §2.2.1). Enabled base FP
            // instructions trapping solely because `mstatus.FS == Off` remain base-owned.
            if !self.is_base_profile_fp_encoding(&decoded) {
                if let Some(matched) = self
                    .extensions
                    .as_ref()
                    .and_then(|reg| reg.lookup_instruction(instruction, instruction_length))
                {
                    return self.execute_extension_instruction(
                        matched,
                        pc_before,
                        instruction,
                        instruction_length,
                    );
                }
            }
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        if self
            .debug_word
            .is_some_and(|_| Self::debug_forbidden(&decoded))
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        // Architectural alignment is a Hart check on the virtual effective
        // address.  It runs before translation and before the memory adapter
        // is called (D6), so a misaligned load/store/AMO produces no physical
        // transaction, no walk, and no leaked destination or store side
        // effect.  Under `Rva23Scalar` (`Zicclsm`), ordinary scalar integer
        // and FP loads/stores decompose across regular RAM (never atomics or
        // MMIO); all other profiles keep the architectural misaligned trap.
        let data_access = Self::data_access(&decoded, &self.state);
        if let Some((is_store, address, width)) = data_access {
            if address % width != 0 {
                let allow_misaligned = self.isa.has_rva23_scalar()
                    && matches!(
                        decoded.opcode,
                        Opcode::Load | Opcode::Store | Opcode::LoadFp | Opcode::StoreFp
                    );
                if allow_misaligned {
                    return self.execute_misaligned_scalar(
                        &decoded,
                        is_store,
                        address,
                        width as usize,
                        pc_before,
                        instruction,
                        instruction_length,
                    );
                }
                return self.enter_trap(
                    Trap::Exception(if is_store {
                        ExceptionCause::StoreAddressMisaligned
                    } else {
                        ExceptionCause::LoadAddressMisaligned
                    }),
                    pc_before,
                    address,
                    Some(instruction),
                );
            }
        }

        let (translation_delta, translated_data_pa) =
            match self.translate_data_access(&decoded, data_access, pc_before, instruction) {
                Ok(translated) => translated,
                Err(outcome) => return outcome,
            };

        // Taken control-flow targets are checked before the executor can
        // write a link register or mutate PC. JALR clears only bit 0; the
        // profile's IALIGN mask decides which remaining bits must be zero
        // (contract D5).
        if let Some(target) = Self::control_target(&decoded, &self.state) {
            if target & (self.isa.ialign_bytes() - 1) != 0 {
                return self.enter_trap(
                    Trap::Exception(ExceptionCause::InstructionAddressMisaligned),
                    pc_before,
                    target,
                    Some(instruction),
                );
            }
        }

        if decoded.opcode == Opcode::System {
            let funct3 = ((decoded.raw >> 12) & 0b111) as u8;
            if funct3 == 0b100 && self.state.csr.hypervisor() {
                return self.execute_hypervisor_mem(pc_before, instruction, instruction_length);
            }
            if matches!(funct3, 0b001..=0b011 | 0b101..=0b111) {
                if let Some(imm) = decoded.imm {
                    let csr_addr = (imm & 0xFFF) as u16;
                    if !(self.state.csr.has_fp() && crate::csr::is_fp_csr(csr_addr))
                        && self
                            .extensions
                            .as_ref()
                            .and_then(|reg| reg.lookup_csr_owner(csr_addr))
                            .is_some()
                    {
                        return self.execute_extension_csr_instruction(
                            &decoded,
                            pc_before,
                            instruction,
                            instruction_length,
                        );
                    }
                }
            }
        }

        // Execute in-place when observation is off and the opcode cannot
        // mutate `CoreState` before failing; otherwise clone into `staged` so
        // traps discard partial state. The memory backend is never cloned:
        // successful MMIO is a committed physical transaction, while faulting
        // data operations return before any architectural effect.
        let in_place_safe = !self.observation_demand
            && self.debug_word.is_none()
            && Self::can_execute_in_place(&decoded);
        let pre_store_gen = self.begin_hart_store_tlb_tracking(data_access);
        let prev_len = self.state.instruction_length;
        let mut staged = if in_place_safe {
            self.state.instruction_length = instruction_length;
            None
        } else {
            let mut s = self.state.clone();
            s.instruction_length = instruction_length;
            if self.observation_demand {
                s.csr.begin_observation(true);
                s.csr.begin_fp_csr_observation(true);
                s.fpr.begin_observation(true);
            }
            Some(s)
        };

        let result = {
            let target_state = staged.as_mut().unwrap_or(&mut self.state);
            let dispatch_cfg = DispatchMemoryConfig {
                data_access_port: self.data_access.as_ref(),
                data_mem: &self.data_mem,
                base_addr: self.base_addr,
                physical_storage_alignment: self.physical_storage_alignment,
                memory_journal: self.memory_journal.as_ref(),
                data_access,
                translation_delta,
            };
            Self::dispatch_execute_with_memory(
                &mut self.executor,
                &dispatch_cfg,
                target_state,
                &decoded,
            )
        };

        let transition = match result {
            Ok(transition) => transition,
            Err(error) => {
                if staged.is_none() {
                    self.state.instruction_length = prev_len;
                }
                return self.settle_execute_error(error, &decoded, pc_before, instruction);
            }
        };

        let retire_ctx = RetireContext {
            decoded: &decoded,
            pc_before,
            instruction,
            instruction_length,
            pre_store_gen,
            translated_data_pa,
            data_access,
            pre_mcountinhibit,
        };
        self.commit_retire(retire_ctx, transition, staged)
    }

    fn execute_extension_csr_instruction(
        &mut self,
        decoded: &DecodedInstruction,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let Some(imm) = decoded.imm else {
            return self.simulator_failure(
                pc_before,
                SimulatorFailureKind::Invariant,
                "CSR instruction missing immediate",
            );
        };
        let (Some(rs1_raw), Some(rd_raw)) = (decoded.rs1, decoded.rd) else {
            return self.simulator_failure(
                pc_before,
                SimulatorFailureKind::Invariant,
                "CSR instruction missing rs1 or rd",
            );
        };
        let funct3 = ((decoded.raw >> 12) & 0b111) as u8;
        let csr_addr = (imm & 0xFFF) as u16;
        let rs1 = rs1_raw as usize;
        let rd = rd_raw as usize;
        let source = if funct3 >= 0b101 {
            rs1 as u64
        } else {
            self.state.regs[rs1]
        };
        let (perform_read, perform_write) = match funct3 {
            0b001 | 0b101 => (rd != 0, true),
            0b010 | 0b110 | 0b011 | 0b111 => (true, rs1 != 0),
            _ => {
                return self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::Invariant,
                    "non-CSR funct3 routed to extension CSR handler",
                );
            }
        };

        let Some(registry) = self.extensions.as_ref().cloned() else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        };
        let Some(owner) = registry.lookup_csr_owner(csr_addr) else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        };
        let owner_desc = registry.extensions()[owner].descriptor();
        let is_custom = self.debug_word.is_none()
            && matches!(owner_desc.class, crate::ext::ExtensionClass::Custom);
        if let Err(err) = Self::check_ext_csr_access(
            &self.state.csr,
            self.state.privilege,
            self.state.virtualized,
            csr_addr,
            perform_write,
            is_custom,
        ) {
            let cause = match err {
                crate::csr::CsrError::VirtualInstruction(_) => ExceptionCause::VirtualInstruction,
                _ => ExceptionCause::IllegalInstruction,
            };
            return self.enter_trap(
                Trap::Exception(cause),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }
        if perform_write
            && crate::csr::CsrPermission::from_address(csr_addr)
                == crate::csr::CsrPermission::ReadOnly
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }
        if (self.debug_word.is_some() && !owner_desc.program_buffer_eligible)
            || (owner_desc.tracks_vs() && !self.state.csr.vector_state_enabled())
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }

        let ctx = self.csr_access_context(false);
        if self.observation_demand {
            self.observed_before_ext = Some((owner, self.ext_states[owner].clone_box()));
        }
        let (in_place_undo, snap) = self.begin_ext_state_tx(owner);

        let old_val = if perform_read {
            match registry.extensions()[owner].read_csr(
                self.ext_states[owner].as_mut(),
                csr_addr,
                ctx,
            ) {
                Ok(val) => Some(val),
                Err(_) => {
                    self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                    self.observed_before_ext = None;
                    self.observed_ext_vrf = None;
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    );
                }
            }
        } else {
            None
        };

        let mut read_phase_csrs = Vec::new();
        let mut read_phase_vrf = Vec::new();
        if self.observation_demand && perform_read && perform_write {
            if let Some((_, ref before_state)) = self.observed_before_ext {
                self.ext_states[owner].observe_delta(
                    before_state.as_ref(),
                    &mut read_phase_csrs,
                    &mut read_phase_vrf,
                );
                self.observed_before_ext = Some((owner, self.ext_states[owner].clone_box()));
            }
        }

        let outcome = if perform_write {
            let candidate = match funct3 {
                0b001 | 0b101 => source,
                0b010 | 0b110 => old_val.unwrap() | source,
                0b011 | 0b111 => old_val.unwrap() & !source,
                _ => unreachable!(),
            };
            match registry.extensions()[owner].write_csr(
                self.ext_states[owner].as_mut(),
                csr_addr,
                candidate,
                ctx,
            ) {
                Ok(outcome) => Some(outcome),
                Err(_) => {
                    self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                    self.observed_before_ext = None;
                    self.observed_ext_vrf = None;
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    );
                }
            }
        } else {
            None
        };

        self.finish_ext_state_tx(owner, in_place_undo, snap, true);

        if self.observation_demand {
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }

        if let Some(old) = old_val {
            if rd != 0 {
                self.state.regs[rd] = old;
            }
        }
        if let Some(outcome) = outcome {
            if self.observation_demand {
                for access in read_phase_csrs {
                    self.state.csr.record_observed_write(access);
                }
                self.state.csr.record_observed_write(crate::csr::CsrAccess {
                    addr: csr_addr,
                    old_value: old_val,
                    new_value: outcome.new_value,
                    wrote: true,
                });
                self.record_observed_ext_csr_deltas_skipping(Some(csr_addr));
                if !read_phase_vrf.is_empty() {
                    let mut combined = read_phase_vrf;
                    if let Some(write_vrf) = self.observed_ext_vrf.take() {
                        combined.extend(write_vrf);
                    }
                    self.observed_ext_vrf = Some(combined);
                }
            }
            if owner_desc.tracks_vs() {
                self.state.csr.mark_vs_dirty();
            }
            self.state.csr.apply_side_effects_for(
                outcome.side_effects,
                owner_desc.tracks_xs(),
                owner_desc.tracks_vs(),
            );
        } else if self.observation_demand {
            self.record_observed_ext_csr_deltas();
        }
        if owner_desc.tracks_xs() {
            self.sync_extension_xs();
        }

        self.finalize_single_step_retirement(SingleStepRetirePlan {
            pc_before,
            instruction,
            instruction_length,
            gpr_destinations: if perform_read {
                Self::gpr_destination_mask(Some(rd as u8))
            } else {
                0
            },
            explicit_minstret_write: false,
            explicit_mcycle_write: false,
            pre_mcountinhibit: self.state.csr.mcountinhibit(),
            invalidate_fast_cache: false,
            tlb_invalidation: SingleStepTlbInvalidation::None,
            is_lr: false,
            allow_wfi_wait: false,
            staged: None,
        })
    }

    /// Compatibility wrapper retained for existing callers.  Trap entry is a
    /// successful Hart transition; only a typed simulator failure is surfaced
    /// through the legacy `anyhow::Result` API.
    pub fn step(&mut self) -> Result<()> {
        match self.step_outcome() {
            StepOutcome::InstructionRetired(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting
            | StepOutcome::DebugHalted { .. } => Ok(()),
            StepOutcome::SimulatorFailure(failure) => {
                Err(anyhow::anyhow!("{:?}: {}", failure.kind, failure.message))
            }
        }
    }

    fn simulator_failure(
        &self,
        pc: u64,
        kind: SimulatorFailureKind,
        message: impl Into<String>,
    ) -> StepOutcome {
        StepOutcome::SimulatorFailure(SimulatorFailure {
            pc,
            kind,
            message: message.into(),
        })
    }

    fn unresolved_physical_failure(&mut self, pc: u64, message: impl Into<String>) -> StepOutcome {
        let failure = SimulatorFailure {
            pc,
            kind: SimulatorFailureKind::HostBackend,
            message: format!("unresolved physical completion: {}", message.into()),
        };
        self.unresolved_physical_access = Some(failure.clone());
        StepOutcome::SimulatorFailure(failure)
    }

    fn enter_trap(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        instruction: Option<u32>,
    ) -> StepOutcome {
        if self.debug_word.is_some() {
            // Program-buffer exception: no guest trap CSRs, PC or counters change.
            return StepOutcome::TrapEntered(TrapEntered {
                cause: trap,
                faulting_pc,
                mtval: 0,
                vector_pc: faulting_pc,
                source_privilege: self.state.privilege,
                handler_privilege: self.state.privilege,
                continuation: TrapContinuationPolicy::ContinueToGuestHandler,
                instruction,
                instruction_length: instruction.map(|_| self.current_instruction_length),
            });
        }
        self.enter_trap_commit(trap, faulting_pc, tval, TrapExtra::default(), instruction)
    }

    pub(super) fn enter_trap_with_extra(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: Option<u32>,
    ) -> StepOutcome {
        if self.debug_word.is_some() {
            return self.enter_trap(trap, faulting_pc, tval, instruction);
        }
        self.enter_trap_commit(trap, faulting_pc, tval, extra, instruction)
    }

    fn enter_trap_commit(
        &mut self,
        trap: Trap,
        faulting_pc: u64,
        tval: u64,
        extra: TrapExtra,
        instruction: Option<u32>,
    ) -> StepOutcome {
        let source_privilege = self.state.privilege;
        let mut staged = self.state.clone();
        staged.csr.ensure_observation(self.observation_demand);
        staged.csr.begin_fp_csr_observation(self.observation_demand);
        staged.fpr.begin_observation(self.observation_demand);
        staged.branch_taken = false;
        let mtval = match trap {
            Trap::Exception(cause) => cause.mtval(tval),
            Trap::Interrupt(_) => 0,
        };
        let vector_pc = match self.trap_handler.handle_trap_checked_with_extra(
            trap,
            faulting_pc,
            mtval,
            extra,
            &mut staged,
        ) {
            Ok(vector_pc) => vector_pc,
            Err(error) => {
                return self.simulator_failure(
                    faulting_pc,
                    SimulatorFailureKind::Invariant,
                    error.to_string(),
                )
            }
        };
        staged.csr.increment_mcycle();
        let handler_privilege = staged.privilege;
        let invalidate_fast_from_csr = staged.csr.take_fast_cache_invalidation();
        self.state = staged;
        if invalidate_fast_from_csr {
            self.invalidate_fast_cache();
        }
        StepOutcome::TrapEntered(TrapEntered {
            cause: trap,
            faulting_pc,
            mtval,
            vector_pc,
            source_privilege,
            handler_privilege,
            continuation: TrapContinuationPolicy::ContinueToGuestHandler,
            instruction,
            instruction_length: instruction.map(|_| self.current_instruction_length),
        })
    }

    fn classify_execute_error(
        &mut self,
        error: ExecuteError,
        instruction: &DecodedInstruction,
        pc: u64,
        raw: u32,
    ) -> StepOutcome {
        match error {
            ExecuteError::Ecall => self.enter_trap(
                Trap::Exception(match self.state.privilege {
                    PrivilegeMode::User => ExceptionCause::EcallU,
                    PrivilegeMode::Supervisor if self.state.virtualized => ExceptionCause::EcallVs,
                    PrivilegeMode::Supervisor => ExceptionCause::EcallS,
                    PrivilegeMode::Machine => ExceptionCause::EcallM,
                }),
                pc,
                0,
                Some(raw),
            ),
            ExecuteError::Ebreak if self.debug_word.is_some() => StepOutcome::DebugHalted {
                cause: DebugCause::Ebreak,
                completed_turn: false,
            },
            ExecuteError::Ebreak => {
                if self
                    .debug
                    .ebreak_redirects(self.state.privilege, self.state.virtualized)
                {
                    self.enter_debug(DebugCause::Ebreak, pc, false)
                } else {
                    self.enter_trap(
                        Trap::Exception(ExceptionCause::Breakpoint),
                        pc,
                        0,
                        Some(raw),
                    )
                }
            }
            ExecuteError::VirtualInstruction
            | ExecuteError::CsrError(crate::csr::CsrError::VirtualInstruction(_)) => self
                .enter_trap(
                    Trap::Exception(ExceptionCause::VirtualInstruction),
                    pc,
                    raw as u64,
                    Some(raw),
                ),
            ExecuteError::IllegalInstruction | ExecuteError::CsrError(_) => self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc,
                raw as u64,
                Some(raw),
            ),
            ExecuteError::MisalignedAccess(address, _) => {
                let cause = if matches!(
                    instruction.opcode,
                    Opcode::Jal | Opcode::Jalr | Opcode::Branch
                ) {
                    ExceptionCause::InstructionAddressMisaligned
                } else if Self::data_access(instruction, &self.state)
                    .is_some_and(|(is_store, _, _)| is_store)
                {
                    ExceptionCause::StoreAddressMisaligned
                } else {
                    ExceptionCause::LoadAddressMisaligned
                };
                self.enter_trap(Trap::Exception(cause), pc, address, Some(raw))
            }
            ExecuteError::MemoryError(error) => {
                match error {
                    MemoryError::Backend(message) | MemoryError::Protocol(message) => {
                        self.simulator_failure(pc, SimulatorFailureKind::HostBackend, message)
                    }
                    MemoryError::Unknown(message) => self.unresolved_physical_failure(pc, message),
                    MemoryError::InvalidAddress(_)
                    | MemoryError::OutOfBounds
                    | MemoryError::Misaligned(_, _) => {
                        let Some((is_store, effective_address, _)) =
                            Self::data_access(instruction, &self.state)
                        else {
                            return self.simulator_failure(
                                pc,
                                SimulatorFailureKind::Invariant,
                                "memory error without a data-access instruction",
                            );
                        };
                        // Use the Hart's original address for mtval; the
                        // backend address remains diagnostic-only.
                        self.enter_trap(
                            Trap::Exception(if is_store {
                                ExceptionCause::StoreAccessFault
                            } else {
                                ExceptionCause::LoadAccessFault
                            }),
                            pc,
                            effective_address,
                            Some(raw),
                        )
                    }
                }
            }
            // Every encoding the Hart admits is implemented, so an executor
            // rejection is an internal invariant failure, never a guest
            // result.
            ExecuteError::InvalidOperation => self.simulator_failure(
                pc,
                SimulatorFailureKind::Invariant,
                "executor rejected an encoding validated by the Hart",
            ),
            ExecuteError::InvalidRegister(register) => self.simulator_failure(
                pc,
                SimulatorFailureKind::Invariant,
                format!("invalid register x{register}"),
            ),
        }
    }

    fn sign_extend_12(imm: u32) -> u64 {
        ((imm as i32) << 20 >> 20) as i64 as u64
    }

    fn is_load_reserved(instruction: &DecodedInstruction) -> bool {
        instruction.opcode == Opcode::Amo
            && ((instruction.raw >> 27) & 0x1f) == 0b00010
            && instruction.rs2 == Some(0)
    }

    fn physical_adapter<'a>(
        &self,
        port: &'a mut dyn PhysicalAccess,
        translation_delta: Option<u64>,
    ) -> PhysicalMemoryAdapter<'a> {
        Self::build_physical_adapter(
            port,
            self.base_addr,
            self.physical_storage_alignment,
            translation_delta,
        )
    }

    fn build_physical_adapter<'a>(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        physical_storage_alignment: Option<(u64, usize)>,
        translation_delta: Option<u64>,
    ) -> PhysicalMemoryAdapter<'a> {
        match (physical_storage_alignment, translation_delta) {
            (Some((base, size)), Some(delta)) => {
                PhysicalMemoryAdapter::new_translated(port, base_addr, Some((base, size)), delta)
            }
            (Some((base, size)), None) => {
                PhysicalMemoryAdapter::new_with_storage_alignment(port, base_addr, base, size)
            }
            (None, Some(delta)) => {
                PhysicalMemoryAdapter::new_translated(port, base_addr, None, delta)
            }
            (None, None) => PhysicalMemoryAdapter::new(port, base_addr),
        }
    }

    /// Builds the Hart atomic view over the already-locked data port.
    ///
    /// The view shares the same base conversion, storage-offset rejection,
    /// and translation delta as [`Self::physical_adapter`]; it exists only
    /// inside the data port's mutex lifetime, so the complete AMO/LR/SC
    /// operation runs inside the backend's single critical section.
    fn build_physical_atomic_adapter<'a>(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        physical_storage_alignment: Option<(u64, usize)>,
        translation_delta: Option<u64>,
        memory_journal: Option<&'a MemoryJournal>,
    ) -> PhysicalAtomicAdapter<'a> {
        let mut adapter = match translation_delta {
            Some(delta) => PhysicalAtomicAdapter::new_translated(
                port,
                base_addr,
                physical_storage_alignment,
                delta,
            ),
            None => PhysicalAtomicAdapter::new(port, base_addr, physical_storage_alignment),
        };
        adapter.journal = memory_journal;
        adapter
    }

    /// Ordinary integer/FP memory operations use the raw physical port.
    /// AMO/LR/SC use the atomic envelope route above whenever a physical data
    /// port is installed; the typed branch below is only for the explicitly
    /// non-conforming `RiscvCore::new` compatibility adapter. Other
    /// non-memory instructions stay on their existing execution path.
    fn uses_non_atomic_access(instruction: &DecodedInstruction) -> bool {
        matches!(
            instruction.opcode,
            Opcode::Load | Opcode::Store | Opcode::LoadFp | Opcode::StoreFp
        )
    }

    fn data_access(
        instruction: &DecodedInstruction,
        state: &CoreState,
    ) -> Option<(bool, u64, u64)> {
        let rs1 = instruction.rs1? as usize;
        let address = if instruction.opcode == Opcode::Amo {
            // AMOs use an R-type encoding: rs1 is the complete effective
            // address and the immediate field is intentionally absent.
            state.regs[rs1]
        } else {
            let imm = Self::sign_extend_12(instruction.imm?);
            state.regs[rs1].wrapping_add(imm)
        };
        let address = state.mask_data_address(address);
        let width = match instruction.opcode {
            Opcode::Load => match instruction.funct3? as u8 {
                0 | 4 => 1,
                1 | 5 => 2,
                2 | 6 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::Store => match instruction.funct3? as u8 {
                0 => 1,
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::LoadFp => match instruction.funct3? as u8 {
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::StoreFp => match instruction.funct3? as u8 {
                1 => 2,
                2 => 4,
                3 => 8,
                _ => return None,
            },
            Opcode::Amo => match instruction.funct3? as u8 {
                2 => 4,
                3 => 8,
                _ => return None,
            },
            _ => return None,
        };
        let is_store = match instruction.opcode {
            Opcode::Store | Opcode::StoreFp => true,
            // LR.W/LR.D are load-class accesses even though they share the
            // AMO major opcode. SC and read-modify-write AMOs are store-class
            // accesses for architectural cause selection.
            Opcode::Amo => !Self::is_load_reserved(instruction),
            _ => false,
        };
        Some((is_store, address, width))
    }

    fn control_target(instruction: &DecodedInstruction, state: &CoreState) -> Option<u64> {
        match instruction.opcode {
            Opcode::Jal => {
                let imm = instruction.imm?;
                let offset = ((imm as i32) << 11 >> 11) as i64 as u64;
                Some(state.pc.wrapping_add(offset))
            }
            Opcode::Jalr => {
                let rs1 = instruction.rs1? as usize;
                let imm = Self::sign_extend_12(instruction.imm?);
                Some(state.regs[rs1].wrapping_add(imm) & !1)
            }
            Opcode::Branch => {
                let rs1 = instruction.rs1? as usize;
                let rs2 = instruction.rs2? as usize;
                let taken = match instruction.funct3? as u8 {
                    0 => state.regs[rs1] == state.regs[rs2],
                    1 => state.regs[rs1] != state.regs[rs2],
                    4 => (state.regs[rs1] as i64) < (state.regs[rs2] as i64),
                    5 => (state.regs[rs1] as i64) >= (state.regs[rs2] as i64),
                    6 => state.regs[rs1] < state.regs[rs2],
                    7 => state.regs[rs1] >= state.regs[rs2],
                    _ => return None,
                };
                if taken {
                    let imm = instruction.imm?;
                    let offset = ((imm as i32) << 19 >> 19) as i64 as u64;
                    Some(state.pc.wrapping_add(offset))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// SFENCE.VMA: SYSTEM, funct3 = 0, funct7 = 0b0001001, rd = 0.  Every
    /// rs1 and rs2 value is legal.  SFENCE.VMA with rd != 0 and HFENCE.*
    /// without H are reserved encodings, whose behavior the specification
    /// leaves unspecified; they fall through to the illegal-instruction trap
    /// for consistency with Spike and Sail, not because the spec requires it.
    fn is_sfence_vma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x1200_0073
    }

    /// SINVAL.VMA (`Svinval` 1.0): SYSTEM, funct3 = 0, funct7 = 0b0001011, rd = 0.
    fn is_sinval_vma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x1600_0073
    }

    /// SFENCE.W.INVAL (`0x1800_0073`) and SFENCE.INVAL.IR (`0x1810_0073`) (`Svinval` 1.0).
    fn is_svinval_fence(raw: u32) -> bool {
        matches!(raw, 0x1800_0073 | 0x1810_0073)
    }

    /// HFENCE.VVMA (`0x2200_0073`, mask `0xFE00_7FFF`, H extension).
    fn is_hfence_vvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x2200_0073
    }

    /// HFENCE.GVMA (`0x6200_0073`, mask `0xFE00_7FFF`, H extension).
    fn is_hfence_gvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x6200_0073
    }

    /// HINVAL.VVMA (`0x2600_0073`, mask `0xFE00_7FFF`, H + Svinval).
    fn is_hinval_vvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x2600_0073
    }

    /// HINVAL.GVMA (`0x6600_0073`, mask `0xFE00_7FFF`, H + Svinval).
    fn is_hinval_gvma(raw: u32) -> bool {
        raw & 0xFE00_7FFF == 0x6600_0073
    }

    /// Decodes one of the 13 RV64 hypervisor virtual-machine load/store encodings.
    fn decode_hypervisor_mem(raw: u32) -> Option<HypervisorMemOp> {
        if raw & 0x0000_707F != 0x0000_4073 {
            return None;
        }
        let funct7 = (raw >> 25) & 0x7F;
        let rs2 = ((raw >> 20) & 0x1F) as u8;
        let rs1 = ((raw >> 15) & 0x1F) as u8;
        let rd = ((raw >> 7) & 0x1F) as u8;
        match funct7 {
            0x30 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 1,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 1,
                    signed: false,
                    is_hlvx: false,
                }),
                _ => None,
            },
            0x32 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: false,
                    is_hlvx: false,
                }),
                3 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 2,
                    signed: false,
                    is_hlvx: true,
                }),
                _ => None,
            },
            0x34 => match rs2 {
                0 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: true,
                    is_hlvx: false,
                }),
                1 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: false,
                    is_hlvx: false,
                }),
                3 => Some(HypervisorMemOp::Load {
                    rs1,
                    rd,
                    width: 4,
                    signed: false,
                    is_hlvx: true,
                }),
                _ => None,
            },
            0x36 if rs2 == 0 => Some(HypervisorMemOp::Load {
                rs1,
                rd,
                width: 8,
                signed: false,
                is_hlvx: false,
            }),
            0x31 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 1 }),
            0x33 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 2 }),
            0x35 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 4 }),
            0x37 if rd == 0 => Some(HypervisorMemOp::Store { rs1, rs2, width: 8 }),
            _ => None,
        }
    }

    fn execute_hypervisor_mem(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let Some(op) = Self::decode_hypervisor_mem(instruction) else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        };
        if self.state.privilege != PrivilegeMode::Machine && self.state.virtualized {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::VirtualInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }
        if self.state.privilege == PrivilegeMode::User
            && (self.state.csr.hstatus() & hstatus::HU) == 0
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        let (rs1, is_store, width, is_hlvx) = match op {
            HypervisorMemOp::Load {
                rs1,
                width,
                is_hlvx,
                ..
            } => (rs1, false, width, is_hlvx),
            HypervisorMemOp::Store { rs1, width, .. } => (rs1, true, width, false),
        };
        let raw_va = self.state.regs[rs1 as usize];
        // HLVX is explicitly exempt from pointer masking (Privileged ISA Zpm / H §18.4.2).
        let va = if is_hlvx {
            raw_va
        } else {
            self.state.mask_hypervisor_data_address(raw_va)
        };
        let spvp_priv = if (self.state.csr.hstatus() & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        let ctx = translation::TranslationContext {
            effective_v: true,
            privilege: spvp_priv,
            is_hlvx,
            force_gva: true,
        };
        let extra = TrapExtra {
            tval2: 0,
            tinst: 0,
            force_gva: true,
        };
        let access_fault = if is_store {
            ExceptionCause::StoreAccessFault
        } else {
            ExceptionCause::LoadAccessFault
        };

        if !va.is_multiple_of(width as u64) {
            if self.isa.has_rva23_scalar() {
                let target = match op {
                    HypervisorMemOp::Load {
                        rd, width, signed, ..
                    } => rva23_mem::MisalignedTarget::IntLoad { rd, width, signed },
                    HypervisorMemOp::Store { rs2, .. } => {
                        rva23_mem::MisalignedTarget::IntStore { rs2 }
                    }
                };
                return self.execute_misaligned_with_context(
                    ctx,
                    true,
                    target,
                    va,
                    width,
                    pc_before,
                    instruction,
                    instruction_length,
                );
            }
            return self.enter_trap_with_extra(
                Trap::Exception(if is_store {
                    ExceptionCause::StoreAddressMisaligned
                } else {
                    ExceptionCause::LoadAddressMisaligned
                }),
                pc_before,
                va,
                extra,
                Some(instruction),
            );
        }

        let access_kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };
        let phys_check = if is_hlvx {
            translation::PhysicalCheckMode::ReadAndExecute
        } else {
            translation::PhysicalCheckMode::Standard
        };
        let pa = match self.translate_address_with_context(
            ctx,
            va,
            width,
            access_kind,
            phys_check,
            pc_before,
            Some(instruction),
        ) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };

        if is_hlvx {
            if let Some(window) = self.ram_window {
                if let Err(outcome) = self.check_ram_span_with_extra(
                    window,
                    (va, pa, width),
                    access_fault,
                    pc_before,
                    extra,
                    instruction,
                ) {
                    return outcome;
                }
            }
        }

        let phys_w = match width {
            1 => PhysicalWidth::Byte,
            2 => PhysicalWidth::Halfword,
            4 => PhysicalWidth::Word,
            8 => PhysicalWidth::Doubleword,
            _ => unreachable!(),
        };
        let issued = match adapters::hart_issued_paddr(
            pa,
            self.base_addr,
            self.physical_storage_alignment,
            phys_w,
        ) {
            Ok(issued) => issued,
            Err(_) => {
                return self.enter_trap_with_extra(
                    Trap::Exception(access_fault),
                    pc_before,
                    va,
                    extra,
                    Some(instruction),
                );
            }
        };

        match op {
            HypervisorMemOp::Store { rs2, width, .. } => {
                let val_bytes = self.state.regs[rs2 as usize].to_le_bytes();
                let slice = &val_bytes[..width];
                let pre_store_gen =
                    self.begin_hart_store_tlb_tracking(Some((true, va, width as u64)));
                let mut committed_port_store = false;

                if let Some(access) = self.data_access.clone() {
                    let Ok(mut port) = access.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    };
                    let request = match PhysicalRequest::data_write(issued, phys_w, slice) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed hsv write request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            committed_port_store = true;
                        }
                        Ok(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "hsv store returned non-acknowledgement response",
                            );
                        }
                        Err(err) => {
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                va,
                                extra,
                                instruction,
                            );
                        }
                    }
                } else {
                    let data_mem = self.data_mem.clone();
                    let Ok(mut mem) = data_mem.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock data memory",
                        );
                    };
                    let res = match width {
                        1 => mem.write_byte(issued, slice[0]),
                        2 => mem.write_half(issued, u16::from_le_bytes([slice[0], slice[1]])),
                        4 => mem.write_word(
                            issued,
                            u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]),
                        ),
                        8 => mem.write_dword(issued, u64::from_le_bytes(val_bytes)),
                        _ => unreachable!(),
                    };
                    if let Err(err) = res {
                        drop(mem);
                        return self.map_memory_error_with_extra(
                            err,
                            access_fault,
                            pc_before,
                            va,
                            extra,
                            instruction,
                        );
                    }
                }

                if let Some(journal) = &self.memory_journal {
                    let mut wbuf = [0u8; 8];
                    wbuf[..width].copy_from_slice(slice);
                    journal.borrow_mut().push(MemoryEffect {
                        guest_address: va,
                        issued_address: Some(issued),
                        width: phys_w,
                        read: None,
                        write: Some(wbuf),
                        atomic: None,
                        implicit: false,
                    });
                }

                self.finish_hart_store_tlb_tracking(
                    pre_store_gen,
                    Some(pa),
                    Some((true, va, width as u64)),
                    committed_port_store,
                );
                self.begin_rva23_observation();
                self.finish_rva23_retire(pc_before, instruction, instruction_length, None)
            }
            HypervisorMemOp::Load {
                rd, width, signed, ..
            } => {
                let mut buf = [0u8; 8];
                if let Some(access) = self.data_access.clone() {
                    let Ok(mut port) = access.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    };
                    let request = match PhysicalRequest::data_read(issued, phys_w) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed hlv read request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) => {
                            let Some(bytes) = resp.read_bytes() else {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    "hlv read returned no read completion",
                                );
                            };
                            if bytes.len() != width {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    format!(
                                        "hlv read returned {} bytes, expected {width}",
                                        bytes.len()
                                    ),
                                );
                            }
                            buf[..width].copy_from_slice(bytes);
                        }
                        Err(err) => {
                            return self.map_physical_error_with_extra(
                                err,
                                access_fault,
                                pc_before,
                                va,
                                extra,
                                instruction,
                            );
                        }
                    }
                } else {
                    let data_mem = self.data_mem.clone();
                    let Ok(mem) = data_mem.lock() else {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock data memory",
                        );
                    };
                    let res: Result<(), MemoryError> = match width {
                        1 => mem.read_byte(issued).map(|v| buf[0] = v),
                        2 => mem
                            .read_half(issued)
                            .map(|v| buf[..2].copy_from_slice(&v.to_le_bytes())),
                        4 => mem
                            .read_word(issued)
                            .map(|v| buf[..4].copy_from_slice(&v.to_le_bytes())),
                        8 => mem
                            .read_dword(issued)
                            .map(|v| buf.copy_from_slice(&v.to_le_bytes())),
                        _ => unreachable!(),
                    };
                    if let Err(err) = res {
                        drop(mem);
                        return self.map_memory_error_with_extra(
                            err,
                            access_fault,
                            pc_before,
                            va,
                            extra,
                            instruction,
                        );
                    }
                }

                if let Some(journal) = &self.memory_journal {
                    let mut rbuf = [0u8; 8];
                    rbuf[..width].copy_from_slice(&buf[..width]);
                    journal.borrow_mut().push(MemoryEffect {
                        guest_address: va,
                        issued_address: Some(issued),
                        width: phys_w,
                        read: Some(rbuf),
                        write: None,
                        atomic: None,
                        implicit: false,
                    });
                }

                let value = match (width, signed) {
                    (1, true) => buf[0] as i8 as i64 as u64,
                    (1, false) => buf[0] as u64,
                    (2, true) => i16::from_le_bytes([buf[0], buf[1]]) as i64 as u64,
                    (2, false) => u16::from_le_bytes([buf[0], buf[1]]) as u64,
                    (4, true) => i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64 as u64,
                    (4, false) => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
                    (8, _) => u64::from_le_bytes(buf),
                    _ => unreachable!(),
                };
                self.begin_rva23_observation();
                if rd != 0 {
                    self.state.regs[rd as usize] = value;
                }
                self.finish_rva23_retire(pc_before, instruction, instruction_length, Some(rd))
            }
        }
    }

    fn is_illegal_encoding(&self, instruction: &DecodedInstruction) -> bool {
        let funct3 = instruction.funct3.map(|value| value as u8);
        let funct7 = instruction.funct7;
        match instruction.opcode {
            Opcode::Load => !matches!(funct3, Some(0..=6)),
            Opcode::Store => !matches!(funct3, Some(0..=3)),
            Opcode::Branch => !matches!(funct3, Some(0 | 1 | 4 | 5 | 6 | 7)),
            Opcode::Jalr => funct3 != Some(0),
            Opcode::OpImm => match funct3 {
                // RV64I SLLI/SRLI/SRAI use a six-bit shamt.  Decoder
                // funct7 bit 0 is shamt[5]; only the remaining funct7 bits
                // carry the operation's fixed encoding.
                Some(1) => !funct7.is_some_and(|value| value & 0x7e == 0),
                Some(5) => !funct7.is_some_and(|value| matches!(value & 0x7e, 0 | 0x20)),
                Some(0 | 2 | 3 | 4 | 6 | 7) => false,
                _ => true,
            },
            Opcode::OpImm32 => match funct3 {
                Some(1) => funct7 != Some(0),
                Some(5) => !matches!(funct7, Some(0) | Some(0x20)),
                Some(0) => false,
                _ => true,
            },
            Opcode::Op => {
                let Some(funct3) = funct3 else { return true };
                let Some(funct7) = funct7 else { return true };
                if funct7 == 1 {
                    return false;
                }
                match funct3 {
                    0 => !matches!(funct7, 0 | 0x20),
                    1 | 2 | 3 | 4 | 6 | 7 => funct7 != 0,
                    5 => !matches!(funct7, 0 | 0x20),
                    _ => true,
                }
            }
            Opcode::Op32 => {
                let Some(funct3) = funct3 else { return true };
                let Some(funct7) = funct7 else { return true };
                match (funct3, funct7) {
                    // RV64I ADDW/SUBW: funct7 selects add/sub.
                    (0, 0 | 0x20) => false,
                    // RV64I SLLW only permits funct7 = 0.
                    (1, 0) => false,
                    // RV64I SRLW/SRAW: funct7 selects logical/arithmetic.
                    (5, 0 | 0x20) => false,
                    // RV64M MULW/DIVW/DIVUW/REMW/REMUW.
                    (0 | 4 | 5 | 6 | 7, 1) => false,
                    _ => true,
                }
            }
            Opcode::System => match funct3 {
                Some(0) => {
                    !(matches!(
                        instruction.raw,
                        0x0000_0073 // ECALL
                        | 0x0010_0073 // EBREAK
                        | 0x1020_0073 // SRET
                        | 0x3020_0073 // MRET
                        | 0x1050_0073 // WFI
                    ) || Self::is_sfence_vma(instruction.raw)
                        || (self.svinval
                            && (Self::is_sinval_vma(instruction.raw)
                                || Self::is_svinval_fence(instruction.raw)))
                        || (self.state.csr.hypervisor()
                            && (Self::is_hfence_vvma(instruction.raw)
                                || Self::is_hfence_gvma(instruction.raw)
                                || (self.svinval
                                    && (Self::is_hinval_vvma(instruction.raw)
                                        || Self::is_hinval_gvma(instruction.raw))))))
                }
                Some(4) => {
                    !(self.state.csr.hypervisor()
                        && Self::decode_hypervisor_mem(instruction.raw).is_some())
                }
                Some(1 | 2 | 3 | 5 | 6 | 7) => false,
                _ => true,
            },
            // F and D instruction execution is on the public path under an
            // FP profile (contract U3a). The profile, `mstatus.FS` and the
            // format are checked here, before alignment, translation and
            // staging. The FP engine validates the rounding mode before it
            // writes any state, so a trapping FP instruction leaves no FPR,
            // `fcsr`, FS or memory effect.
            Opcode::LoadFp
            | Opcode::StoreFp
            | Opcode::OpFp
            | Opcode::Madd
            | Opcode::Msub
            | Opcode::Nmsub
            | Opcode::Nmadd => !self.fp_encoding_is_legal(instruction),
            // Base FENCE and Zifencei FENCE.I (funct3 0 and 1).
            // Zicbom/Zicboz (`funct3 == 2`) is routed to the built-in `ZicbomExtension` module.
            Opcode::MiscMem => !matches!(funct3, Some(0 | 1)),
            // AMO/LR/SC legality is the approved §2 table: `funct5` selects
            // the operation (AMOSWAP included), `funct3` selects W or D, and
            // every reserved `funct5` value plus LR with `rs2 != 0` is an
            // illegal-instruction trap — checked here, before any alignment
            // or access precheck issues a request (dev-plan §5.3, C6).
            Opcode::Amo => !crate::isa::rv64a::amo_encoding_is_legal(instruction),
            _ => false,
        }
    }

    /// The U3a legality rule for one F/D encoding (contract D3, D6).
    ///
    /// An FP instruction exists only under an FP profile, only while
    /// `mstatus.FS` is not Off, and only in an implemented format. The
    /// rounding-mode rule (D5) is enforced by the FP engine before it writes
    /// any architectural state, so a reserved `rm` still traps without an
    /// FPR, `fcsr` or FS effect.
    fn fp_encoding_is_legal(&self, instruction: &DecodedInstruction) -> bool {
        let Some(fp) = instruction.fp.as_ref() else {
            return false;
        };
        if !self.state.csr.has_fp() || self.state.csr.mstatus() & mstatus::FS == mstatus::FS_OFF {
            return false;
        }
        match fp.fmt {
            crate::decode::FpFormat::Single if self.isa.has_f() => {}
            crate::decode::FpFormat::Double if self.isa.has_d() => {}
            _ => return false,
        }
        !fp.op.requires_rva23_scalar() && self.state.csr.vs_fp_state_not_off()
    }

    /// True when `instruction` is an FP encoding owned by the active base profile,
    /// independent of dynamic `mstatus.FS == Off` gating (ADR-0005 §2.2.1).
    fn is_base_profile_fp_encoding(&self, instruction: &DecodedInstruction) -> bool {
        if !matches!(
            instruction.opcode,
            Opcode::LoadFp
                | Opcode::StoreFp
                | Opcode::OpFp
                | Opcode::Madd
                | Opcode::Msub
                | Opcode::Nmsub
                | Opcode::Nmadd
        ) {
            return false;
        }
        let Some(fp) = instruction.fp.as_ref() else {
            return false;
        };
        if !self.state.csr.has_fp() {
            return false;
        }
        let fmt_ok = match fp.fmt {
            crate::decode::FpFormat::Half => false,
            crate::decode::FpFormat::Single => self.isa.has_f(),
            crate::decode::FpFormat::Double => self.isa.has_d(),
        };
        fmt_ok && !fp.op.requires_rva23_scalar()
    }

    /// Reset core. Clears the `haltreq` latch.
    /// entry_point: virtual address of entry point
    /// base_addr: base address of loaded ELF (used for VA -> PA translation)
    pub fn reset(&mut self, entry_point: u64, base_addr: u64) {
        self.clear_reservation();
        self.state = CoreState::default();
        self.state.csr.enforce_hart_id(u64::from(self.hart_id));
        self.state.pc = entry_point;
        // The selected ISA profile and composed extensions are fixed for the
        // Hart's lifetime, so a fresh architectural state reinstates `misa`,
        // IALIGN, and fresh per-Hart extension state atomically (ADR-0005 §2.2.3).
        self.ext_states = self
            .extensions
            .as_ref()
            .map_or_else(Vec::new, |reg| reg.init_states());
        let (composed_misa, has_vector_vs, has_custom, xs_bits) = match &self.extensions {
            Some(reg) => (
                Some(if self.hypervisor {
                    reg.composed_misa() | crate::csr::MISA_H_BIT
                } else {
                    reg.composed_misa() & !crate::csr::MISA_H_BIT
                }),
                reg.has_vector_vs(),
                reg.has_custom_extensions(),
                self.compute_xs_bits_split(),
            ),
            None => (None, false, false, (0, 0)),
        };
        self.state
            .csr
            .set_extension_layout(composed_misa, has_vector_vs, has_custom, xs_bits);
        self.state.csr.set_isa_with_capabilities(
            self.isa,
            self.max_paging_mode,
            self.pointer_masking,
        );
        self.state.csr.set_pmp_entries(self.pmp_entries);
        self.state.csr.set_svinval(self.svinval);
        self.state.csr.set_svnapot(self.svnapot);
        self.state.csr.set_ssstateen(self.ssstateen);
        self.state.csr.set_sscofpmf(self.sscofpmf);
        self.state.csr.set_hypervisor(self.hypervisor);
        self.state.csr.set_svade(self.svade);
        self.state.csr.set_svadu(self.svadu);
        self.observed_before_ext = None;
        self.observed_ext_vrf = None;
        self.base_addr = base_addr;
        self.wfi_wait = false;
        self.debug = debug_mode::HartDebug {
            compressed: self.isa.allows_compressed(),
            hypervisor: self.hypervisor,
            ..debug_mode::HartDebug::default()
        };
        self.trap_handler = TrapHandler::new();
        self.invalidate_fast_cache();
        self.invalidate_tlb();
    }

    /// Snapshots `SimpleMemory::write_generation` before a Hart-originated
    /// store on the unobserved native RAM route so non-page-table data stores
    /// preserve cached TLB entries while page-table stores invalidate them.
    #[inline]
    fn begin_hart_store_tlb_tracking(
        &mut self,
        data_access: Option<(bool, u64, u64)>,
    ) -> Option<u64> {
        if !self.software_tlb_enabled() {
            return None;
        }
        if !matches!(data_access, Some((true, _, _))) {
            return None;
        }
        self.sync_software_tlb();
        self.native_ram_tlb
            .as_ref()
            .map(|binding| binding.write_gen.load(std::sync::atomic::Ordering::Acquire))
    }

    #[inline]
    fn finish_hart_store_tlb_tracking(
        &mut self,
        pre_gen: Option<u64>,
        translated_pa: Option<u64>,
        data_access: Option<(bool, u64, u64)>,
        committed_port_store: bool,
    ) {
        if !committed_port_store {
            return;
        }
        let (Some(pre_gen), Some(paddr), Some((true, _, width))) =
            (pre_gen, translated_pa, data_access)
        else {
            return;
        };
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        // Only a store whose span lies wholly inside native RAM actually
        // committed a native-RAM write; MMIO/device stores never bump
        // `SimpleMemory::write_generation` and must never mask a concurrent
        // host PTE write.
        if !binding.contains_span(paddr, width as usize) {
            return;
        }
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.note_hart_ram_write(paddr, width, pre_gen, post_gen);
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            if let Some(reason) = cache.note_hart_ram_write(paddr, width, pre_gen, post_gen) {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
    }

    fn finish_hart_multi_store_tlb_tracking(
        &mut self,
        pre_gen: Option<u64>,
        first_pa: u64,
        first_len: usize,
        second_span: Option<(u64, usize)>,
        writes: u64,
    ) {
        let Some(pre_gen) = pre_gen else {
            return;
        };
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return;
        };
        if !binding.contains_span(first_pa, first_len) {
            return;
        }
        if let Some((pa1, len1)) = second_span {
            if !binding.contains_span(pa1, len1) {
                return;
            }
        }
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.note_hart_multi_ram_write(
                first_pa >> 12,
                second_span.map(|(pa1, _)| pa1 >> 12),
                writes,
                pre_gen,
                post_gen,
            );
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            if let Some(reason) = cache.note_hart_multi_ram_write(
                first_pa,
                first_len,
                second_span,
                writes,
                pre_gen,
                post_gen,
            ) {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
    }

    /// Snapshots `SimpleMemory::write_generation` after synchronizing the
    /// software TLB on the unobserved native RAM route before committing
    /// extension RAM writes.
    #[inline]
    pub(super) fn begin_hart_ext_store_tracking(&mut self) -> Option<u64> {
        if !self.software_tlb_enabled() {
            return None;
        }
        let ram_gen = self
            .native_ram_tlb
            .as_ref()?
            .write_gen
            .load(std::sync::atomic::Ordering::Acquire);
        self.sync_software_tlb_with_ram_gen(ram_gen);
        Some(ram_gen)
    }

    /// Completes precise TLB and `FastBlockCache` tracking for a committed
    /// extension write batch `(paddr, len)` spans.
    #[inline]
    pub(super) fn finish_hart_ext_store_tracking(
        &mut self,
        pre_gen: Option<u64>,
        spans: &[(u64, usize)],
    ) -> ExtStoreTracking {
        let Some(binding) = self.native_ram_tlb.as_ref() else {
            return ExtStoreTracking::Untracked;
        };
        if spans.is_empty()
            || !spans
                .iter()
                .all(|&(paddr, len)| binding.contains_span(paddr, len))
        {
            if spans
                .iter()
                .any(|&(paddr, len)| binding.contains_span(paddr, len))
            {
                return ExtStoreTracking::Untracked;
            }
            return ExtStoreTracking::NonRam;
        }
        let Some(pre_gen) = pre_gen else {
            return ExtStoreTracking::Untracked;
        };
        if self.smp_mode {
            self.sync_caches_with_dirty_log();
            return ExtStoreTracking::TrackedNativeRam;
        }
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            if spans.len() == 1 {
                let (paddr, len) = spans[0];
                tlb.note_hart_ram_write(paddr, len as u64, pre_gen, post_gen);
            } else {
                tlb.note_hart_ram_write_spans(spans, pre_gen, post_gen);
            }
        }
        if let Some(cache) = self.fast_cache.as_deref_mut() {
            let reason = if spans.len() == 1 {
                let (paddr, len) = spans[0];
                cache.note_hart_ram_write(paddr, len as u64, pre_gen, post_gen)
            } else {
                cache.note_hart_ram_write_spans(spans, pre_gen, post_gen)
            };
            if let Some(reason) = reason {
                if let Some(stats) = self.fast_stats.as_deref_mut() {
                    stats.record_cache_invalidation(reason);
                }
            }
        }
        ExtStoreTracking::TrackedNativeRam
    }

    /// Run until the core budget is exhausted.  This compatibility method
    /// counts completed Hart turns; the public executor applies platform stop
    /// and host-slot policy around [`Self::step_outcome`].
    pub fn run(&mut self, max_cycles: u64) -> Result<u64> {
        let mut cycles = 0;
        while cycles < max_cycles {
            match self.step_outcome() {
                StepOutcome::InstructionRetired(_)
                | StepOutcome::InstructionInProgress(_)
                | StepOutcome::TrapEntered(_) => {
                    cycles += 1;
                }
                StepOutcome::Waiting => return Ok(cycles),
                StepOutcome::DebugHalted { completed_turn, .. } => {
                    if completed_turn {
                        cycles += 1;
                    }
                    return Ok(cycles);
                }
                StepOutcome::SimulatorFailure(failure) => {
                    return Err(anyhow::anyhow!("{:?}: {}", failure.kind, failure.message));
                }
            }
        }
        Ok(cycles)
    }
}

mod fast_fp;
mod rva23_mem;

struct ExecutedTransition {
    csr_access: Option<crate::csr::CsrAccess>,
    destination: Option<u8>,
    committed_port_store: bool,
}

enum DispatchExecError {
    Execute(ExecuteError),
    HostBackend(&'static str),
}

struct DispatchMemoryConfig<'a> {
    data_access_port: Option<&'a SharedDataAccess>,
    data_mem: &'a Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    base_addr: u64,
    physical_storage_alignment: Option<(u64, usize)>,
    memory_journal: Option<&'a MemoryJournal>,
    data_access: Option<(bool, u64, u64)>,
    translation_delta: Option<u64>,
}

struct RetireContext<'a> {
    decoded: &'a DecodedInstruction,
    pc_before: u64,
    instruction: u32,
    instruction_length: u8,
    pre_store_gen: Option<u64>,
    translated_data_pa: Option<u64>,
    data_access: Option<(bool, u64, u64)>,
    pre_mcountinhibit: u64,
}

#[derive(Clone, Copy)]
enum HypervisorMemOp {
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

pub(super) enum SingleStepTlbInvalidation {
    None,
    All,
    Fence,
}

pub(super) struct SingleStepRetirePlan {
    pub(super) pc_before: u64,
    pub(super) instruction: u32,
    pub(super) instruction_length: u8,
    pub(super) gpr_destinations: u32,
    pub(super) explicit_minstret_write: bool,
    pub(super) explicit_mcycle_write: bool,
    pub(super) pre_mcountinhibit: u64,
    pub(super) invalidate_fast_cache: bool,
    pub(super) tlb_invalidation: SingleStepTlbInvalidation,
    pub(super) is_lr: bool,
    pub(super) allow_wfi_wait: bool,
    pub(super) staged: Option<CoreState>,
}

#[cfg(test)]
thread_local! {
    static VERBOSE_STEP_LOG_CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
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

pub(super) enum ExtStoreTracking {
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
