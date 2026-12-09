//! RISC-V RV64I core module
//!
//! Implements RISC-V processor core fetch-decode-execute cycle

pub mod commits;
mod debug_mode;
pub(crate) mod fast;
pub mod observation;
mod observed_memory;
mod translation;
#[cfg(test)]
pub(crate) use translation::SoftwareTlbStats;
pub mod trap;
use crate::csr::{machine, mstatus, CsrFile};
use crate::decode::{DecodeError, DecodedInstruction, InstructionDecoder, Opcode};
use crate::execute::{ExecuteError, Executor};
use crate::fpu::{Fcsr, Fpr, FpuRegisterFile};
use crate::isa::rv64a::ReservationSet;
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
use crate::physical::{
    AtomicAccessError, AtomicRequest, AtomicResponse, PhysicalAccess, PhysicalAccessError,
    PhysicalAccessKind, PhysicalDataAccess, PhysicalRequest, PhysicalWidth,
};
use crate::tlm::TlmInterface;
use anyhow::Result;
pub use debug_mode::DebugCause;
use observation::{
    AtomicEffect, ControlFacts, FpCsrAlias, HartTransition, MemoryEffect, MemoryJournal,
};
use observed_memory::ObservedMemory;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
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

/// Zero-cost sentinel memory view for instructions that never access memory.
struct NoMemory;

impl MemoryInterface for NoMemory {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_dword(&mut self, addr: u64, _value: u64) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_word(&mut self, addr: u64, _value: u32) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_half(&mut self, addr: u64, _value: u16) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_byte(&mut self, addr: u64, _value: u8) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn size(&self) -> usize {
        0
    }
}

/// RISC-V core state (RV64I)
#[derive(Debug, Clone)]
pub struct CoreState {
    /// 程序计数器 (64-bit for RV64)
    pub pc: u64,
    /// General purpose registers x0-x31 (64-bit for RV64)
    pub regs: [u64; 32],
    /// privilege mode
    pub privilege: PrivilegeMode,
    /// CSR file
    pub csr: CsrFile,
    /// FPU register file (f0-f31)
    pub fpr: FpuRegisterFile,
    /// FCSR (Floating-Point Control and Status Register)
    pub fcsr: Fcsr,
    /// 机器状态寄存器 (简化版) - deprecated, use csr field
    pub mstatus: u64,
    /// 异常程序计数器 - deprecated, use csr field
    pub mepc: u64,
    /// 异常原因 - deprecated, use csr field
    pub mcause: u64,
    /// 异常值 - deprecated, use csr field
    pub mtval: u64,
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
            csr: CsrFile::default(),
            fpr: FpuRegisterFile::new(),
            fcsr: Fcsr::new(),
            mstatus: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            branch_taken: false,
            instruction_length: 4,
            reservation: None,
        }
    }
}

impl CoreState {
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
        if self.csr.mstatus() & crate::csr::mstatus::FS == crate::csr::mstatus::FS_OFF {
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

    /// Abstract-register read of a CSR for the Debug Module (contract D10,
    /// Debug Spec 1.0 §3.7.1.1).
    ///
    /// `fflags`, `frm` and `fcsr` exist under an FP profile regardless of
    /// `mstatus.FS`, and this path leaves FS unchanged.  Every other address
    /// has the ordinary M-mode abstract CSR semantics.
    pub(crate) fn debug_read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        use crate::csr::CsrError;
        if crate::csr::is_fp_csr(addr) {
            if !self.fp_state_enabled() {
                return Err(CsrError::InvalidAddress(addr));
            }
            return self
                .fp_csr_value(addr)
                .ok_or(CsrError::InvalidAddress(addr));
        }
        self.csr.read_as_machine(addr)
    }

    /// Abstract-register write of a CSR for the Debug Module (contract D10,
    /// Debug Spec 1.0 §3.7.1.1).
    ///
    /// A write to `fflags`, `frm` or `fcsr` takes effect under an FP profile
    /// regardless of `mstatus.FS` and, following pinned Spike, leaves FS
    /// unchanged: it does not run the D6 FS-Dirty transition that the same
    /// write as a guest CSR instruction performs.
    pub(crate) fn debug_write_csr(
        &mut self,
        addr: u16,
        value: u64,
    ) -> Result<(), crate::csr::CsrError> {
        use crate::csr::CsrError;
        if crate::csr::is_fp_csr(addr) {
            if !self.fp_state_enabled() {
                return Err(CsrError::InvalidAddress(addr));
            }
            self.set_fp_csr_value(addr, value);
            return Ok(());
        }
        self.csr.write_as_machine(addr, value)
    }

    /// Set `mstatus.FS` to Dirty as a Hart-owned transition (contract D6).
    pub(crate) fn mark_fs_dirty(&mut self) {
        let mstatus = self.csr.mstatus();
        if mstatus & crate::csr::mstatus::FS != crate::csr::mstatus::FS_DIRTY {
            self.csr
                .set_mstatus(mstatus | crate::csr::mstatus::FS_DIRTY);
        }
    }
}

/// RISC-V core
pub struct RiscvCore {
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
    /// A completion whose effect cannot be established is terminal for this
    /// Hart until the host explicitly resolves/reconstructs the physical
    /// domain.  Keeping the fact here prevents an accidental retry.
    unresolved_physical_access: Option<SimulatorFailure>,
    /// Internal per-call demand/journals, never an external observer callback.
    observation_demand: bool,
    memory_journal: Option<MemoryJournal>,
    gpr_destination: Option<u8>,
    /// Machine-mode synchronous trap handler.
    trap_handler: TrapHandler,
    /// TLM interface（可选）
    tlm_interface: Option<Arc<Mutex<dyn TlmInterface>>>,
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
    isa: crate::machine::IsaProfile,
    /// Length of the instruction executing this step, in bytes: 2 for a
    /// compressed instruction, otherwise 4. Links and fall-through add it.
    current_instruction_length: u8,
    /// Lazy direct-mapped cache of pre-decoded basic blocks for the fast path.
    fast_cache: Option<Box<fast::FastBlockCache>>,
    /// Native RAM committed-write generation and physical window binding,
    /// present only when the Hart is connected to the native `SimpleMemory`
    /// route (dev-plan D2). Absent on TLM and custom physical-port routes so
    /// those never bypass walks.
    native_ram_tlb: Option<translation::NativeRamTlbBinding>,
    /// Hart-owned software TLB for unobserved native RAM execution (dev-plan D2).
    software_tlb: Option<Box<translation::SoftwareTlb>>,
}

/// Memory adapter for virtual to physical address translation
///
/// This adapter wraps a MemoryInterface and translates virtual addresses
/// to physical addresses before performing memory operations.
pub struct MemoryAdapter<'a> {
    /// Inner memory interface (mutable reference)
    mem: &'a mut dyn MemoryInterface,
    /// Base address for VA -> PA translation
    base_addr: u64,
}

impl<'a> MemoryAdapter<'a> {
    /// Create new memory adapter
    pub fn new(mem: &'a mut dyn MemoryInterface, base_addr: u64) -> Self {
        Self { mem, base_addr }
    }

    /// Convert virtual address to physical address
    #[inline]
    fn va_to_pa(&self, va: u64) -> Result<u64, MemoryError> {
        va.checked_sub(self.base_addr)
            .ok_or(MemoryError::InvalidAddress(va))
    }
}

impl MemoryInterface for MemoryAdapter<'_> {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_dword(self.va_to_pa(addr)?)
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        self.mem.read_word(self.va_to_pa(addr)?)
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        self.mem.read_half(self.va_to_pa(addr)?)
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        self.mem.read_byte(self.va_to_pa(addr)?)
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_word_zext(self.va_to_pa(addr)?)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_half_zext(self.va_to_pa(addr)?)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_byte_zext(self.va_to_pa(addr)?)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_word_sext(self.va_to_pa(addr)?)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_half_sext(self.va_to_pa(addr)?)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_byte_sext(self.va_to_pa(addr)?)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.mem.write_dword(self.va_to_pa(addr)?, value)
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.mem.write_word(self.va_to_pa(addr)?, value)
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.mem.write_half(self.va_to_pa(addr)?, value)
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.mem.write_byte(self.va_to_pa(addr)?, value)
    }

    fn size(&self) -> usize {
        self.mem.size()
    }
}

/// The compatibility typed view used by the unchanged legacy executor path.
///
/// In particular, AMO/LR/SC helpers receive this view while the core holds the
/// complete outer `data_mem` mutex guard.  It performs the historical checked
/// base subtraction and typed calls; it must not be replaced with a raw-port
/// call in the middle of a legacy helper.
pub type LegacyTypedMemoryAdapter<'a> = MemoryAdapter<'a>;

/// Shared ownership form used to connect a Hart to a validated physical port.
/// The port mutex is the outer lock for raw transactions; legacy typed helpers
/// continue to use their independent `MemoryInterface` mutex.
pub type SharedPhysicalAccess = Arc<Mutex<dyn PhysicalAccess + Send>>;

/// Shared ownership form for the Hart's one validated data port.
///
/// The data port serves ordinary loads/stores and AMO/LR/SC atomic envelopes
/// through a single port object, so the raw/atomic path locks exactly one
/// port handle for the complete operation (dev-plan §7.2): there is no
/// second port, RAM, or lock domain for atomics.
pub type SharedDataAccess = Arc<Mutex<dyn PhysicalDataAccess + Send>>;

/// Hart-side typed interpretation of the raw non-atomic physical port.
///
/// This view owns only address conversion, little-endian integer decoding,
/// load extension, and FP bit transport.  The target receives raw bytes and
/// never performs ISA interpretation.  The caller must hold the port's mutex
/// for the complete view lifetime; no target lock is reacquired by this type.
pub struct PhysicalMemoryAdapter<'a> {
    // `MemoryInterface` intentionally exposes reads as `&self`, while a
    // physical port uses `&mut self` to serialize a transaction.  RefCell is
    // only an adapter-local reborrow: the caller already owns the port mutex,
    // so no second mutex is acquired here.
    port: RefCell<&'a mut dyn PhysicalAccess>,
    base_addr: u64,
    /// Optional target range whose physical address is a legacy storage
    /// offset.  Outside this range, the generic physical address alignment
    /// rule remains in force without imposing RAM semantics on devices.
    storage_alignment: Option<(u64, usize)>,
    /// Page delta (translated - virtual) applied to the guest base before
    /// the guest-to-issued conversion while Sv39 translation is active.
    /// The register file stays architectural; only the address path moves.
    translation_delta: Option<u64>,
}

impl<'a> PhysicalMemoryAdapter<'a> {
    /// Creates a Hart typed view over one already-selected physical port.
    pub fn new(port: &'a mut dyn PhysicalAccess, base_addr: u64) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment: None,
            translation_delta: None,
        }
    }

    /// Creates a translated view: every guest address is shifted by
    /// `translation_delta` before the usual base conversion, so the helper's
    /// architectural effective address issues at the translated
    /// guest-physical address.
    pub fn new_translated(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
        translation_delta: u64,
    ) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment,
            translation_delta: Some(translation_delta),
        }
    }

    /// Creates a Hart view that also preserves typed alignment for one
    /// target/storage range.  The range is an opt-in compatibility policy;
    /// direct raw backends remain allowed to transfer unaligned spans.
    pub fn new_with_storage_alignment(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        storage_base: u64,
        storage_size: usize,
    ) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment: Some((storage_base, storage_size)),
            translation_delta: None,
        }
    }

    /// Preserve the flat backend's historical typed-offset alignment rule
    /// after the one guest-to-storage conversion.  This is a target/storage
    /// rejection, not a new Hart alignment check; the Hart has already checked
    /// the guest address before this adapter is entered.  The conversion is
    /// shared with the atomic view through [`hart_issued_paddr`]; a staged
    /// Sv39 translation delta shifts the guest base first.
    fn checked_paddr(&self, va: u64, width: PhysicalWidth) -> Result<u64, MemoryError> {
        let guest = self
            .translation_delta
            .map_or(va, |delta| va.wrapping_add(delta));
        hart_issued_paddr(guest, self.base_addr, self.storage_alignment, width)
    }

    fn map_error(error: PhysicalAccessError) -> MemoryError {
        match error {
            PhysicalAccessError::TargetRejected(rejection) => {
                MemoryError::InvalidAddress(rejection.request.paddr)
            }
            PhysicalAccessError::BackendFailure(failure) => MemoryError::Backend(failure.context),
            PhysicalAccessError::Protocol(error) => MemoryError::Protocol(error.to_string()),
            PhysicalAccessError::UnknownCompletion(unknown) => {
                MemoryError::Unknown(unknown.context)
            }
        }
    }

    fn read_raw(
        &self,
        addr: u64,
        width: PhysicalWidth,
        category: PhysicalAccessKind,
    ) -> Result<[u8; 8], MemoryError> {
        let paddr = self.checked_paddr(addr, width)?;
        let request = PhysicalRequest::new(category, paddr, width, None)
            .map_err(|error| MemoryError::Protocol(error.to_string()))?;
        let response = self
            .port
            .borrow_mut()
            .access(request)
            .map_err(Self::map_error)?;
        let bytes = response.read_bytes().ok_or_else(|| {
            MemoryError::Protocol("physical read returned no raw-byte completion".into())
        })?;
        if bytes.len() != width.bytes() {
            return Err(MemoryError::Protocol(format!(
                "physical read returned {} bytes, expected {}",
                bytes.len(),
                width.bytes()
            )));
        }
        let mut raw = [0; 8];
        raw[..width.bytes()].copy_from_slice(bytes);
        Ok(raw)
    }

    fn write_raw(
        &mut self,
        addr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(), MemoryError> {
        let paddr = self.checked_paddr(addr, width)?;
        let request = PhysicalRequest::data_write(paddr, width, bytes)
            .map_err(|error| MemoryError::Protocol(error.to_string()))?;
        let response = self
            .port
            .get_mut()
            .access(request)
            .map_err(Self::map_error)?;
        if !response.is_write_acknowledgement() {
            return Err(MemoryError::Protocol(
                "physical write returned a read completion".into(),
            ));
        }
        Ok(())
    }

    /// Fetches one instruction word with the distinct Fetch category.
    pub fn fetch_word(&self, addr: u64) -> Result<u32, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Word, PhysicalAccessKind::Fetch)?;
        Ok(u32::from_le_bytes(
            raw[..4].try_into().expect("word width is four bytes"),
        ))
    }
}

/// Converts one guest effective address to the physical address issued at
/// the port, preserving the configured storage-offset alignment rule.
///
/// This is the single conversion both Hart views share: the typed
/// [`PhysicalMemoryAdapter`] subtracts the configured base once, and the
/// optional storage range keeps the legacy typed-offset alignment rejection
/// for requests wholly inside it.  The error carries the rejected
/// (storage-aligned) address for diagnostics; callers map it to the guest
/// address when raising `mtval`.
fn hart_issued_paddr(
    ea: u64,
    base_addr: u64,
    storage_alignment: Option<(u64, usize)>,
    width: PhysicalWidth,
) -> Result<u64, MemoryError> {
    let paddr = ea
        .checked_sub(base_addr)
        .ok_or(MemoryError::InvalidAddress(ea))?;
    let alignment_address = storage_alignment
        .filter(|(base, size)| crate::memory::contains_range(*base, *size, paddr, width.bytes()))
        .and_then(|(base, _)| paddr.checked_sub(base))
        .unwrap_or(paddr);
    if !alignment_address.is_multiple_of(width.bytes() as u64) {
        return Err(MemoryError::InvalidAddress(alignment_address));
    }
    Ok(paddr)
}

/// Hart-side typed interpretation of the atomic envelope data port.
///
/// This view owns only the guest-to-issued address conversion and error
/// mapping; the envelope vocabulary ([`AtomicRequest`]/[`AtomicResponse`])
/// and the Hart reservation record carry the atomic semantics.  The caller
/// holds the data port's mutex for the complete adapter lifetime, so the
/// conditional store-conditional check and its write remain inside the
/// backend's single critical section.  Like [`PhysicalMemoryAdapter`], this
/// view performs no ISA interpretation of its own.
pub struct PhysicalAtomicAdapter<'a> {
    port: &'a mut (dyn PhysicalDataAccess + Send),
    journal: Option<&'a MemoryJournal>,
    base_addr: u64,
    /// The same optional storage-offset alignment range the ordinary raw
    /// view preserves, so an atomic envelope hits the identical target
    /// rejection an ordinary wide access would at a misaligned flat offset.
    storage_alignment: Option<(u64, usize)>,
    /// Page delta (translated - virtual) applied to the guest base before
    /// the guest-to-issued conversion while Sv39 translation is active.
    translation_delta: Option<u64>,
}

impl<'a> PhysicalAtomicAdapter<'a> {
    /// Creates a Hart atomic view over the already-selected data port.
    pub fn new(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
    ) -> Self {
        Self {
            port,
            journal: None,
            base_addr,
            storage_alignment,
            translation_delta: None,
        }
    }

    /// Creates a translated atomic view: every guest effective address is
    /// shifted by `translation_delta` before the base conversion, so the
    /// envelope is issued at the translated guest-physical address while
    /// the register file stays architectural.
    pub fn new_translated(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
        translation_delta: u64,
    ) -> Self {
        Self {
            port,
            journal: None,
            base_addr,
            storage_alignment,
            translation_delta: Some(translation_delta),
        }
    }

    /// Converts one guest effective address into the port-issued physical
    /// address, applying the configured storage-offset rejection.
    ///
    /// A failure is a [`MemoryError::InvalidAddress`] target rejection; the
    /// Hart maps it to the access-class fault with the original guest
    /// address. SC performs this conversion regardless of reservation state,
    /// before its one envelope lets the target validate store access and
    /// atomic capability. A rejected address faults and any live reservation
    /// is retained by staged-state discard (C15). A staged Sv39 translation
    /// delta shifts the guest base first.
    pub fn issued_addr(&self, ea: u64, width: PhysicalWidth) -> Result<u64, MemoryError> {
        let guest = self
            .translation_delta
            .map_or(ea, |delta| ea.wrapping_add(delta));
        hart_issued_paddr(guest, self.base_addr, self.storage_alignment, width)
    }

    /// Submits one atomic envelope and maps the typed error taxonomy onto
    /// the memory-error surface the Hart already classifies.
    ///
    /// Target rejections become [`MemoryError::InvalidAddress`] (guest-visible
    /// access faults); host/backend and protocol failures and unknown
    /// completions keep their simulator-side categories.
    pub fn access_atomic(
        &mut self,
        request: AtomicRequest<'_>,
    ) -> Result<AtomicResponse, MemoryError> {
        let response = self.port.access_atomic(request).map_err(Self::map_error)?;
        // Keep malformed completion handling independent of subscription.
        // Normally the validated port has already enforced this width.
        if response
            .old_bytes()
            .is_some_and(|bytes| bytes.len() != request.width().bytes())
        {
            return Err(MemoryError::Protocol(
                "atomic completion has incorrect old-byte width".into(),
            ));
        }
        if let Some(journal) = self.journal {
            let mut old = [0; 8];
            let read = response.old_bytes().map(|bytes| {
                old[..bytes.len()].copy_from_slice(bytes);
                old
            });
            let write = match request.kind() {
                crate::physical::AtomicAccessKind::Rmw => request
                    .transform()
                    .zip(response.old_bytes())
                    .zip(request.operand_bytes())
                    .map(|((transform, old), operand)| transform.apply(old, operand)),
                crate::physical::AtomicAccessKind::StoreConditional
                    if response.conditional_status()
                        == Some(crate::physical::ConditionalStatus::Success) =>
                {
                    let mut bytes = [0; 8];
                    bytes[..request.width().bytes()]
                        .copy_from_slice(request.store_payload().expect("validated SC payload"));
                    Some(bytes)
                }
                _ => None,
            };
            journal.borrow_mut().push(MemoryEffect {
                guest_address: request
                    .paddr()
                    .wrapping_add(self.base_addr)
                    .wrapping_sub(self.translation_delta.unwrap_or(0)),
                issued_address: Some(request.paddr()),
                width: request.width(),
                read,
                write,
                atomic: Some(AtomicEffect {
                    kind: request.kind(),
                    ordering: request.ordering(),
                    conditional: response.conditional_status(),
                    indivisible: true,
                }),
                implicit: false,
            });
        }
        Ok(response)
    }

    fn map_error(error: AtomicAccessError) -> MemoryError {
        match error {
            AtomicAccessError::TargetRejected(rejection) => {
                MemoryError::InvalidAddress(rejection.request.paddr)
            }
            AtomicAccessError::BackendFailure(failure) => MemoryError::Backend(failure.context),
            AtomicAccessError::Protocol(error) => MemoryError::Protocol(error.to_string()),
            AtomicAccessError::UnknownCompletion(unknown) => MemoryError::Unknown(unknown.context),
        }
    }
}

impl MemoryInterface for PhysicalMemoryAdapter<'_> {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(u64::from_le_bytes(self.read_raw(
            addr,
            PhysicalWidth::Doubleword,
            PhysicalAccessKind::DataRead,
        )?))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Word, PhysicalAccessKind::DataRead)?;
        Ok(u32::from_le_bytes(
            raw[..4].try_into().expect("word width is four bytes"),
        ))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Halfword, PhysicalAccessKind::DataRead)?;
        Ok(u16::from_le_bytes(
            raw[..2].try_into().expect("halfword width is two bytes"),
        ))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        Ok(self.read_raw(addr, PhysicalWidth::Byte, PhysicalAccessKind::DataRead)?[0])
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_word(addr)? as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_half(addr)? as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_byte(addr)? as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Doubleword, &value.to_le_bytes())
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Word, &value.to_le_bytes())
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Halfword, &value.to_le_bytes())
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Byte, &[value])
    }

    fn size(&self) -> usize {
        0
    }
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
            state: CoreState::default(),
            instruction_mem,
            data_mem,
            decoder: InstructionDecoder::new(),
            executor: Executor::new(),
            instruction_access: None,
            data_access: None,
            physical_storage_alignment: None,
            ram_window: None,
            unresolved_physical_access: None,
            observation_demand: false,
            memory_journal: None,
            gpr_destination: None,
            trap_handler: TrapHandler::new(),
            tlm_interface: None,
            base_addr: 0,
            verbose: false,
            wfi_wait: false,
            debug: debug_mode::HartDebug::default(),
            debug_word: None,
            #[cfg(test)]
            inject_haltreq_after_fetch: false,
            // The compatibility default before set_isa_profile below runs;
            // the explicit assignment is what makes the selection explicit.
            isa: crate::machine::IsaProfile::Rv64ima,
            current_instruction_length: 4,
            fast_cache: None,
            native_ram_tlb: None,
            software_tlb: None,
        };
        core.set_isa_profile(crate::machine::IsaProfile::Rv64ima);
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
        )));
    }

    #[cfg(test)]
    pub(crate) fn software_tlb_stats(&self) -> Option<translation::SoftwareTlbStats> {
        self.software_tlb.as_deref().map(|tlb| tlb.stats())
    }

    /// Install the Machine-selected ISA profile (contract D3).
    ///
    /// The Machine calls this at Hart construction, before any reset or
    /// step. It selects `misa`, the `xepc`/`dpc` legality mask, parcel fetch,
    /// and compressed decode for the Hart's lifetime; `reset` preserves it.
    pub fn set_isa_profile(&mut self, isa: crate::machine::IsaProfile) {
        self.isa = isa;
        self.debug.compressed = isa.allows_compressed();
        self.state.csr.set_isa(isa);
        self.invalidate_fast_cache();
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
        let mut core = Self::new(instruction_mem, data_mem);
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

    /// Set TLM interface
    pub fn set_tlm_interface(&mut self, tlm: Arc<Mutex<dyn TlmInterface>>) {
        self.tlm_interface = Some(tlm);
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
        }
        self.state.privilege = privilege;
        self.state.csr.set_privilege(privilege);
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
        self.state.debug_read_csr(addr)
    }

    /// Debugger abstract write of a CSR (contract D10).
    ///
    /// A write to `fflags`, `frm` or `fcsr` takes effect under an FP profile
    /// regardless of `mstatus.FS` and leaves FS unchanged.
    pub fn debug_write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.state.debug_write_csr(addr, value)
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
        let saved_wfi = self.wfi_wait;
        let saved_observation = self.observation_demand;
        self.observation_demand = false;
        self.memory_journal = None;
        self.state.privilege = PrivilegeMode::Machine;
        self.state.csr.set_privilege(PrivilegeMode::Machine);
        self.debug_word = Some(word);
        let outcome = self.execute_instruction();
        self.debug_word = None;
        self.state.pc = saved_pc;
        self.state.privilege = saved_privilege;
        self.state.csr.set_privilege(saved_privilege);
        self.wfi_wait = saved_wfi;
        self.observation_demand = saved_observation;
        self.state.regs[0] = 0;
        match outcome {
            StepOutcome::InstructionRetired(_) => DebugExecOutcome::Completed,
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
        let before = observe.then(|| self.state.clone());
        let before_pc = self.state.pc;
        let before_privilege = self.state.privilege;
        let minstret_before = self.state.csr.minstret_value();
        self.observation_demand = observe;
        self.memory_journal = observe.then(|| RefCell::new(Vec::new()));
        self.gpr_destination = None;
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
        let observation = before.and_then(|before| {
            observation::build(
                &before,
                &mut self.state,
                fact,
                self.gpr_destination,
                memory.unwrap_or_default(),
            )
        });
        self.state.csr.begin_observation(false);
        self.state.csr.begin_fp_csr_observation(false);
        self.state.fpr.begin_observation(false);
        self.observation_demand = false;
        self.gpr_destination = None;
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
        self.debug.dpc = debug_mode::legal_dpc(dpc, self.isa.allows_compressed());
        self.state.reservation = None;
        self.wfi_wait = false;
        StepOutcome::DebugHalted {
            cause,
            completed_turn,
        }
    }

    fn finish_step(&mut self, outcome: StepOutcome) -> StepOutcome {
        match outcome {
            StepOutcome::DebugHalted { .. } | StepOutcome::SimulatorFailure(_) => outcome,
            StepOutcome::InstructionRetired(retired) => {
                self.wfi_wait = false;
                self.enter_debug(DebugCause::Step, retired.next_pc, true)
            }
            StepOutcome::TrapEntered(_) => self.enter_debug(DebugCause::Step, self.state.pc, true),
            StepOutcome::Waiting => outcome,
        }
    }

    fn accepted_interrupt(&self) -> Option<InterruptCause> {
        const M_PRIORITY: [(u64, InterruptCause); 6] = [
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
        ];
        const S_PRIORITY: [(u64, InterruptCause); 3] = [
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
                if let Some((_, cause)) =
                    M_PRIORITY.into_iter().find(|(bit, _)| m_pending & bit != 0)
                {
                    return Some(cause);
                }
            }
        }
        let s_enabled = match self.state.privilege {
            PrivilegeMode::Machine => false,
            PrivilegeMode::Supervisor => (self.state.csr.mstatus() & crate::csr::mstatus::SIE) != 0,
            PrivilegeMode::User => true,
        };
        if s_enabled {
            let s_pending = mip_mie & mideleg;
            if s_pending != 0 {
                return S_PRIORITY
                    .into_iter()
                    .find(|(bit, _)| s_pending & bit != 0)
                    .map(|(_, cause)| cause);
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
        let first =
            self.translate_address(pc_before, translation::AccessKind::Fetch, pc_before, None)?;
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
        let second =
            self.translate_address(second_va, translation::AccessKind::Fetch, pc_before, None)?;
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

    fn execute_instruction(&mut self) -> StepOutcome {
        let pc_before = self.state.pc;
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

        let decoded = if instruction_length == 2 {
            // Contract D8: only the profile that also implements Zcd expands
            // the four FP-compressed parcels. Every other compressed profile
            // keeps them FP-illegal, so they trap with the parcel in `tval`.
            let compressed = if self.isa.has_zcd() {
                crate::isa::rv64c::CompressedDecoder::with_profile(
                    crate::isa::rv64c::ZcaProfile::Zcd,
                )
                .with_rva23_scalar(self.isa.has_rva23_scalar())
            } else {
                crate::isa::rv64c::CompressedDecoder::new()
            };
            match compressed.decode_16bit(instruction as u16) {
                Ok(decoded) => decoded,
                Err(_) => {
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    )
                }
            }
        } else {
            match self
                .decoder
                .decode_with_rva23(instruction, self.isa.has_rva23_scalar())
            {
                Ok(decoded) => decoded,
                Err(error) => {
                    return match error {
                        DecodeError::InvalidInstruction(_) | DecodeError::ReservedInstruction => {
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
                    }
                }
            }
        };

        if self.is_illegal_encoding(&decoded)
            || self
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

        // Zicbom / Zicboz cache-block operations (`cbo.clean`, `cbo.flush`,
        // `cbo.inval`, `cbo.zero`) under `Rva23Scalar`.
        if self.isa.has_rva23_scalar()
            && decoded.opcode == Opcode::MiscMem
            && decoded.funct3 == Some(crate::decode::Funct3::Slt)
        {
            return self.execute_cbo(&decoded, pc_before, instruction, instruction_length);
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

        // Data translation (D2, D3, D6, D9). The Sv39 walk runs on the data
        // port for every load, store, and AMO effective address before the
        // executor issues its own access. A translated access keeps the
        // same page offset (the alignment check above keeps the access
        // within one page), so shifting the guest-to-issued base conversion
        // by the page delta between virtual and guest-physical base makes
        // every executor helper issue at the translated address while the
        // register file stays purely architectural: rs1 keeps the virtual
        // base, and rs2 keeps the architectural store/AMO operand even when
        // rs2 == rs1.
        let mut translation_delta: Option<u64> = None;
        let mut translated_data_pa: Option<u64> = None;
        if let Some((is_store, address, _)) = data_access {
            let kind = if is_store {
                translation::AccessKind::Store
            } else {
                translation::AccessKind::Load
            };
            match self.translate_address(address, kind, pc_before, Some(instruction)) {
                Err(outcome) => return outcome,
                Ok(paddr) => {
                    // A data access exists only for a decoded instruction
                    // with an rs1 field; `Self::data_access` already read it.
                    translated_data_pa = Some(paddr);
                    translation_delta = Some(paddr.wrapping_sub(address));
                }
            }
        }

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

        // Fast in-place execution for integer/branch/jump/load/store/fence
        // instructions when observation is off: none of these opcodes can
        // mutate `CoreState` before returning an error, so cloning `CoreState`
        // is unnecessary.
        let in_place_safe = !self.observation_demand
            && self.debug_word.is_none()
            && matches!(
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
            );

        if in_place_safe {
            let pre_store_gen = self.begin_hart_store_tlb_tracking(data_access);
            let prev_len = self.state.instruction_length;
            self.state.instruction_length = instruction_length;
            let execution_result = if Self::uses_non_atomic_access(&decoded) {
                if let Some(access) = self.data_access.clone() {
                    let mut port = match access.lock() {
                        Ok(port) => port,
                        Err(_) => {
                            self.state.instruction_length = prev_len;
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "failed to lock physical data access",
                            );
                        }
                    };
                    let mut physical_view = self.physical_adapter(&mut *port, translation_delta);
                    self.executor
                        .execute_transition(&decoded, &mut self.state, &mut physical_view)
                } else {
                    let mut mem = match self.data_mem.lock() {
                        Ok(mem) => mem,
                        Err(_) => {
                            self.state.instruction_length = prev_len;
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "failed to lock data memory",
                            );
                        }
                    };
                    let mut legacy_view = LegacyTypedMemoryAdapter::new(&mut *mem, self.base_addr);
                    self.executor
                        .execute_transition(&decoded, &mut self.state, &mut legacy_view)
                }
            } else {
                let mut no_mem = NoMemory;
                self.executor
                    .execute_transition(&decoded, &mut self.state, &mut no_mem)
            };

            let (_, destination) = match execution_result {
                Ok(access) => access,
                Err(error) => {
                    self.state.instruction_length = prev_len;
                    return self.classify_execute_error(error, &decoded, pc_before, instruction);
                }
            };
            let committed_port_store =
                self.data_access.is_some() && matches!(data_access, Some((true, _, _)));
            self.finish_hart_store_tlb_tracking(
                pre_store_gen,
                translated_data_pa,
                data_access,
                committed_port_store,
            );

            if decoded.opcode == Opcode::MiscMem
                && decoded.funct3 == Some(crate::decode::Funct3::Sll)
            {
                self.invalidate_fast_cache();
            }

            if !self.state.branch_taken {
                self.state.pc = self.state.pc.wrapping_add(u64::from(instruction_length));
            }
            self.state.regs[0] = 0;

            let minstret = self.state.csr.increment_minstret();
            self.state.csr.increment_mcycle();
            self.gpr_destination = destination;
            let privilege = self.state.privilege;
            let next_pc = self.state.pc;

            if self.verbose {
                eprintln!(
                    "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
                    pc_before, next_pc, self.state.branch_taken, instruction
                );
                eprintln!(
                    "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
                    self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
                );
            }

            return StepOutcome::InstructionRetired(InstructionRetired {
                pc: pc_before,
                next_pc,
                instruction,
                instruction_length,
                privilege,
                next_privilege: privilege,
                minstret,
                explicit_minstret_write: false,
            });
        }

        // Execute against a staged architectural state.  The memory backend is
        // deliberately not cloned: successful MMIO is a committed physical
        // transaction, while all current faulting data operations return before
        // any architectural destination/store effect.  This prevents partial
        // GPR/CSR/PC/privilege effects without pretending that external MMIO is
        // rollback-able.
        let pre_store_gen = self.begin_hart_store_tlb_tracking(data_access);
        let mut staged = self.state.clone();
        staged.instruction_length = instruction_length;
        if self.observation_demand {
            staged.csr.begin_observation(true);
            staged.csr.begin_fp_csr_observation(true);
            staged.fpr.begin_observation(true);
        }
        let physical_access = self.data_access.clone();
        let mut committed_port_store = false;
        let execution_result = if let (Opcode::Amo, Some(access)) =
            (decoded.opcode, &physical_access)
        {
            // The standard A8 route (dev-plan §7.1/§7.2): one admitted AMO/
            // LR/SC issues exactly one atomic envelope through the same
            // validated data port the ordinary accesses use.  The port mutex
            // is the outer lock for the complete Hart step, so the backend's
            // conditional section is covered by exactly one lock domain and
            // no Hart state is touched inside it.
            let mut port = match access.lock() {
                Ok(port) => port,
                Err(_) => {
                    return self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock physical data access",
                    )
                }
            };
            let mut atomic_view = self.physical_atomic_adapter(&mut *port, translation_delta);
            crate::isa::rv64a::execute_amo_port(&decoded, &mut staged, &mut atomic_view).map(
                |committed| {
                    committed_port_store = committed;
                    (None, decoded.rd)
                },
            )
        } else if !Self::uses_non_atomic_access(&decoded) && decoded.opcode != Opcode::Amo {
            let mut no_mem = NoMemory;
            self.executor
                .execute_transition(&decoded, &mut staged, &mut no_mem)
        } else {
            match (Self::uses_non_atomic_access(&decoded), physical_access) {
                (true, Some(access)) => {
                    let mut port = match access.lock() {
                        Ok(port) => port,
                        Err(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "failed to lock physical data access",
                            )
                        }
                    };
                    let mut physical_view = self.physical_adapter(&mut *port, translation_delta);
                    let mut memory = ObservedMemory::new(
                        &mut physical_view,
                        self.memory_journal.as_ref(),
                        self.base_addr,
                        translation_delta.unwrap_or(0),
                    );
                    committed_port_store = matches!(data_access, Some((true, _, _)));
                    self.executor
                        .execute_transition(&decoded, &mut staged, &mut memory)
                }
                _ => {
                    // Legacy typed view for cores created without physical
                    // ports: hold the outer data-memory lock for the complete
                    // Executor/helper call. This is the labeled non-conforming
                    // compatibility adapter, not a standard-facade route.
                    // Translation never activates here (the Sv39 walk requires
                    // the data port), so no translation delta applies.
                    let mut mem = match self.data_mem.lock() {
                        Ok(mem) => mem,
                        Err(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "failed to lock data memory",
                            )
                        }
                    };
                    let mut legacy_view = LegacyTypedMemoryAdapter::new(&mut *mem, self.base_addr);
                    let mut memory = ObservedMemory::new(
                        &mut legacy_view,
                        self.memory_journal.as_ref(),
                        self.base_addr,
                        0,
                    );
                    self.executor
                        .execute_transition(&decoded, &mut staged, &mut memory)
                }
            }
        };
        let (csr_access, destination) = match execution_result {
            Ok(access) => access,
            Err(error) => {
                // The staged state is discarded on a failed execution; the
                // trap is classified from the untranslated architectural
                // state and mtval already holds the virtual address.
                return self.classify_execute_error(error, &decoded, pc_before, instruction);
            }
        };
        self.finish_hart_store_tlb_tracking(
            pre_store_gen,
            translated_data_pa,
            data_access,
            committed_port_store,
        );

        if decoded.opcode == Opcode::Amo && self.data_access.is_none() {
            if let Some(journal) = &self.memory_journal {
                observation::typed_atomic(&decoded, &self.state, journal);
            }
        }

        // Executor-owned taken branches/jumps/returns leave PC in place;
        // ordinary instructions receive their `pc + length` fall-through
        // (contract D5).
        if !staged.branch_taken {
            staged.pc = staged.pc.wrapping_add(u64::from(instruction_length));
        }
        staged.regs[0] = 0;

        let explicit_minstret_write = csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MINSTRET && access.wrote);
        let explicit_mcycle_write = csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MCYCLE && access.wrote);
        let debugging = self.debug_word.is_some();
        let minstret = if explicit_minstret_write || debugging {
            staged.csr.minstret_value()
        } else {
            staged.csr.increment_minstret()
        };
        if !explicit_mcycle_write && !debugging {
            staged.csr.increment_mcycle();
        }
        self.gpr_destination = destination;
        let privilege = self.state.privilege;
        let next_privilege = staged.privilege;
        let next_pc = staged.pc;
        self.state = staged;

        if Self::is_sfence_vma(instruction) {
            let rs1 = ((instruction >> 15) & 0x1F) as usize;
            let rs2 = ((instruction >> 20) & 0x1F) as usize;
            let vaddr = self.state.regs[rs1];
            let asid = (self.state.regs[rs2] & crate::csr::SATP_ASID_IMPLEMENTED_MASK) as u16;
            match (rs1 != 0, rs2 != 0) {
                (false, false) => self.invalidate_tlb(),
                (false, true) => self.invalidate_tlb_asid(asid),
                (true, false) => self.invalidate_tlb_va(vaddr),
                (true, true) => self.invalidate_tlb_va_asid(vaddr, asid),
            }
        }

        if self.verbose {
            eprintln!(
                "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
                pc_before, next_pc, self.state.branch_taken, instruction
            );
            eprintln!(
                "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
                self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
            );
        }

        if instruction == 0x1050_0073 && !debugging {
            let wake = self.state.csr.mip() & self.state.csr.mie() != 0;
            self.wfi_wait = !wake;
        }

        StepOutcome::InstructionRetired(InstructionRetired {
            pc: pc_before,
            next_pc,
            instruction,
            instruction_length,
            privilege,
            next_privilege,
            minstret,
            explicit_minstret_write,
        })
    }

    /// Compatibility wrapper retained for existing callers.  Trap entry is a
    /// successful Hart transition; only a typed simulator failure is surfaced
    /// through the legacy `anyhow::Result` API.
    pub fn step(&mut self) -> Result<()> {
        match self.step_outcome() {
            StepOutcome::InstructionRetired(_)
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
        let source_privilege = self.state.privilege;
        let mut staged = self.state.clone();
        staged.csr.begin_observation(self.observation_demand);
        staged.csr.begin_fp_csr_observation(self.observation_demand);
        staged.fpr.begin_observation(self.observation_demand);
        staged.branch_taken = false;
        let mtval = match trap {
            Trap::Exception(cause) => cause.mtval(tval),
            Trap::Interrupt(_) => 0,
        };
        let vector_pc =
            match self
                .trap_handler
                .handle_trap_checked(trap, faulting_pc, mtval, &mut staged)
            {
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
        self.state = staged;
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
                if self.debug.ebreak_redirects(self.state.privilege) {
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
        match (self.physical_storage_alignment, translation_delta) {
            (Some((base, size)), Some(delta)) => PhysicalMemoryAdapter::new_translated(
                port,
                self.base_addr,
                Some((base, size)),
                delta,
            ),
            (Some((base, size)), None) => {
                PhysicalMemoryAdapter::new_with_storage_alignment(port, self.base_addr, base, size)
            }
            (None, Some(delta)) => {
                PhysicalMemoryAdapter::new_translated(port, self.base_addr, None, delta)
            }
            (None, None) => PhysicalMemoryAdapter::new(port, self.base_addr),
        }
    }

    /// Builds the Hart atomic view over the already-locked data port.
    ///
    /// The view shares the same base conversion, storage-offset rejection,
    /// and translation delta as [`Self::physical_adapter`]; it exists only
    /// inside the data port's mutex lifetime, so the complete AMO/LR/SC
    /// operation runs inside the backend's single critical section.
    fn physical_atomic_adapter<'a>(
        &'a self,
        port: &'a mut (dyn PhysicalDataAccess + Send),
        translation_delta: Option<u64>,
    ) -> PhysicalAtomicAdapter<'a> {
        let mut adapter = match translation_delta {
            Some(delta) => PhysicalAtomicAdapter::new_translated(
                port,
                self.base_addr,
                self.physical_storage_alignment,
                delta,
            ),
            None => {
                PhysicalAtomicAdapter::new(port, self.base_addr, self.physical_storage_alignment)
            }
        };
        adapter.journal = self.memory_journal.as_ref();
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

    fn is_illegal_encoding(&self, instruction: &DecodedInstruction) -> bool {
        if self.isa.has_rva23_scalar() && crate::isa::rva23::decode_rva23_int(instruction).is_some()
        {
            return false;
        }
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
                    ) || Self::is_sfence_vma(instruction.raw))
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
            // Base FENCE and Zifencei FENCE.I (funct3 0 and 1), plus Zicbom/Zicboz
            // (`funct3 == 2`) when `Rva23Scalar` is selected.
            Opcode::MiscMem => match funct3 {
                Some(0 | 1) => false,
                Some(2) if self.isa.has_rva23_scalar() => {
                    crate::isa::rva23::decode_cbo(instruction.raw).is_none()
                }
                _ => true,
            },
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
            crate::decode::FpFormat::Half if self.isa.has_rva23_scalar() => {}
            crate::decode::FpFormat::Single if self.isa.has_f() => {}
            crate::decode::FpFormat::Double if self.isa.has_d() => {}
            _ => return false,
        }
        !fp.op.requires_rva23_scalar() || self.isa.has_rva23_scalar()
    }

    /// Reset core. Clears the `haltreq` latch.
    /// entry_point: virtual address of entry point
    /// base_addr: base address of loaded ELF (used for VA -> PA translation)
    pub fn reset(&mut self, entry_point: u64, base_addr: u64) {
        self.state = CoreState::default();
        self.state.pc = entry_point;
        // The selected ISA profile is fixed for the Hart's lifetime, so a
        // fresh architectural state reinstates its `misa` and IALIGN mask.
        self.state.csr.set_isa(self.isa);
        self.base_addr = base_addr;
        self.wfi_wait = false;
        self.debug = debug_mode::HartDebug {
            compressed: self.isa.allows_compressed(),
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
        let post_gen = binding.write_gen.load(std::sync::atomic::Ordering::Acquire);
        if let Some(tlb) = self.software_tlb.as_deref_mut() {
            tlb.note_hart_ram_write(paddr, width, pre_gen, post_gen);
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
    }

    /// Selects the largest naturally aligned physical bus transaction width
    /// for `issued` with `rem` bytes remaining.
    fn largest_aligned_width(issued: u64, rem: usize) -> PhysicalWidth {
        if rem >= 8 && issued.is_multiple_of(8) {
            PhysicalWidth::Doubleword
        } else if rem >= 4 && issued.is_multiple_of(4) {
            PhysicalWidth::Word
        } else if rem >= 2 && issued.is_multiple_of(2) {
            PhysicalWidth::Halfword
        } else {
            PhysicalWidth::Byte
        }
    }

    /// Executes one `Zicbom` / `Zicboz` cache-block operation (`cbo.clean`,
    /// `cbo.flush`, `cbo.inval`, `cbo.zero`) over a 64-byte (`Zic64b`) block.
    fn execute_cbo(
        &mut self,
        decoded: &DecodedInstruction,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        use crate::isa::rva23::{decode_cbo, CboOp};

        let Some(cbo_op) = decode_cbo(decoded.raw) else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        };

        // Per ratified RISC-V CMO 1.0 §2.5.1:
        // - `cbo.zero` (`Zicboz`) requires write permission and sets PTE A & D.
        // - `cbo.clean`, `cbo.flush`, and `cbo.inval` (`Zicbom`, regardless of
        //   CBIE = 0b01 vs 0b11) require read OR write permission, never require
        //   write permission, and leave PTE D unchanged.
        let require_write = match cbo_op {
            CboOp::Zero => {
                if !self.state.csr.cbo_zero_allowed() {
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    );
                }
                true
            }
            CboOp::Clean | CboOp::Flush => {
                if !self.state.csr.cbo_clean_flush_allowed() {
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    );
                }
                false
            }
            CboOp::Inval => {
                if self.state.csr.cbo_inval_mode().is_none() {
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    );
                }
                false
            }
        };

        let rs1 = decoded.rs1.unwrap_or(0) as usize;
        let va = self.state.regs[rs1];
        let block_va = va & !63u64;
        let block_pa = match self.translate_cbo_address(
            va,
            block_va,
            require_write,
            pc_before,
            Some(instruction),
        ) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };

        // On platforms with a declared RAM window (both Native/TLM and Flat
        // platforms), cache-block operations target regular RAM only; MMIO and
        // unmapped/partial-block addresses raise Store/AMO access fault with
        // `tval = rs1`.
        let ram_window = self.ram_window.or(self.physical_storage_alignment);
        if let Some((ram_base, ram_size)) = ram_window {
            if !crate::memory::contains_range(ram_base, ram_size, block_pa, 64) {
                return self.enter_trap(
                    Trap::Exception(ExceptionCause::StoreAccessFault),
                    pc_before,
                    va,
                    Some(instruction),
                );
            }
        }

        if cbo_op == CboOp::Zero {
            let pre_store_gen = self.begin_hart_store_tlb_tracking(Some((true, block_va, 64)));
            let mut writes_issued: u64 = 0;
            if let Some(access) = self.data_access.clone() {
                let mut port = match access.lock() {
                    Ok(port) => port,
                    Err(_) => {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    }
                };
                // ADR-0002 / ADR-0004: `cbo.zero` ALWAYS issues exactly eight
                // 8-byte zero writes across the 64-byte aligned block,
                // independent of `ram_base` storage offset alignment.
                let zeros = [0u8; 8];
                for off in (0..64usize).step_by(8) {
                    let cur_pa = block_pa.wrapping_add(off as u64);
                    let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        );
                    };
                    let request = match PhysicalRequest::data_write(
                        issued,
                        PhysicalWidth::Doubleword,
                        &zeros,
                    ) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed cbo.zero write request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            writes_issued += 1;
                            if let Some(journal) = &self.memory_journal {
                                journal.borrow_mut().push(MemoryEffect {
                                    guest_address: block_va.wrapping_add(off as u64),
                                    issued_address: Some(issued),
                                    width: PhysicalWidth::Doubleword,
                                    read: None,
                                    write: Some([0u8; 8]),
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Ok(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "cbo.zero write returned non-acknowledgement response",
                            );
                        }
                        Err(PhysicalAccessError::TargetRejected(_)) => {
                            return self.enter_trap(
                                Trap::Exception(ExceptionCause::StoreAccessFault),
                                pc_before,
                                va,
                                Some(instruction),
                            );
                        }
                        Err(PhysicalAccessError::BackendFailure(failure)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                failure.context,
                            );
                        }
                        Err(PhysicalAccessError::Protocol(err)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                err.to_string(),
                            );
                        }
                        Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                            return self.unresolved_physical_failure(pc_before, unknown.context);
                        }
                    }
                }
            } else {
                let data_mem = self.data_mem.clone();
                let mut mem = match data_mem.lock() {
                    Ok(mem) => mem,
                    Err(_) => {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock data memory",
                        );
                    }
                };
                for off in (0..64u64).step_by(8) {
                    let cur_pa = block_pa.wrapping_add(off);
                    let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                        drop(mem);
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        );
                    };
                    if let Err(err) = mem.write_dword(issued, 0) {
                        drop(mem);
                        return match err {
                            MemoryError::Backend(msg) | MemoryError::Protocol(msg) => self
                                .simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    msg,
                                ),
                            MemoryError::Unknown(msg) => {
                                self.unresolved_physical_failure(pc_before, msg)
                            }
                            _ => self.enter_trap(
                                Trap::Exception(ExceptionCause::StoreAccessFault),
                                pc_before,
                                va,
                                Some(instruction),
                            ),
                        };
                    }
                }
            }
            self.finish_hart_multi_store_tlb_tracking(
                pre_store_gen,
                block_pa,
                64,
                None,
                writes_issued,
            );
            self.invalidate_fast_cache();
        } else if ram_window.is_none() {
            // Custom-port addressability check for cbo.clean/flush/inval when
            // no RAM window was declared: probe both block endpoints (0 and 63).
            if let Some(access) = self.data_access.clone() {
                let mut port = match access.lock() {
                    Ok(port) => port,
                    Err(_) => {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    }
                };
                for probe_off in [0u64, 63u64] {
                    let Some(issued) = block_pa.wrapping_add(probe_off).checked_sub(self.base_addr)
                    else {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::StoreAccessFault),
                            pc_before,
                            va,
                            Some(instruction),
                        );
                    };
                    let request = match PhysicalRequest::data_read(issued, PhysicalWidth::Byte) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed cbo probe request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(_) => {}
                        Err(PhysicalAccessError::TargetRejected(_)) => {
                            return self.enter_trap(
                                Trap::Exception(ExceptionCause::StoreAccessFault),
                                pc_before,
                                va,
                                Some(instruction),
                            );
                        }
                        Err(PhysicalAccessError::BackendFailure(failure)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                failure.context,
                            );
                        }
                        Err(PhysicalAccessError::Protocol(err)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                err.to_string(),
                            );
                        }
                        Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                            return self.unresolved_physical_failure(pc_before, unknown.context);
                        }
                    }
                }
            }
        }

        let debugging = self.debug_word.is_some();
        if self.observation_demand {
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }
        self.state.instruction_length = instruction_length;
        self.state.pc = self.state.pc.wrapping_add(u64::from(instruction_length));
        self.state.regs[0] = 0;
        let minstret = if debugging {
            self.state.csr.minstret_value()
        } else {
            self.state.csr.increment_minstret()
        };
        if !debugging {
            self.state.csr.increment_mcycle();
        }
        self.gpr_destination = None;
        let privilege = self.state.privilege;
        let next_pc = self.state.pc;
        StepOutcome::InstructionRetired(InstructionRetired {
            pc: pc_before,
            next_pc,
            instruction,
            instruction_length,
            privilege,
            next_privilege: privilege,
            minstret,
            explicit_minstret_write: false,
        })
    }

    /// Executes one `Zicclsm` misaligned scalar integer or FP load/store.
    ///
    /// Translates all spanned 4 KiB pages and validates RAM-window membership
    /// (plus TLM target write-acceptance on multi-chunk stores) before
    /// committing any new byte so faulting stores leave zero partial
    /// architectural or memory side effects and report the exact faulting VA
    /// in `mtval`/`stval`.
    #[allow(clippy::too_many_arguments)]
    fn execute_misaligned_scalar(
        &mut self,
        decoded: &DecodedInstruction,
        is_store: bool,
        va: u64,
        width: usize,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let access_fault = if is_store {
            ExceptionCause::StoreAccessFault
        } else {
            ExceptionCause::LoadAccessFault
        };
        let kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };

        let page0_off = (va & 0xFFF) as usize;
        let first_len = width.min(4096 - page0_off);
        let second_len = width - first_len;
        let va1 = va.wrapping_add(first_len as u64);

        let pa0 = match self.translate_address(va, kind, pc_before, Some(instruction)) {
            Ok(pa) => pa,
            Err(outcome) => return outcome,
        };
        let pa1 = if second_len > 0 {
            match self.translate_address(va1, kind, pc_before, Some(instruction)) {
                Ok(pa) => Some(pa),
                Err(outcome) => return outcome,
            }
        } else {
            None
        };

        // Pre-check regular RAM membership for all spanned bytes across BOTH
        // Native/TLM and Flat platforms before any physical write: MMIO
        // misaligned accesses and out-of-range tails trap cleanly with zero
        // partial writes and the exact first out-of-range VA in `mtval`.
        if let Some((ram_base, ram_size)) = self.ram_window.or(self.physical_storage_alignment) {
            if !crate::memory::contains_range(ram_base, ram_size, pa0, first_len) {
                let bad_off = (0..first_len)
                    .find(|&o| {
                        !crate::memory::contains_range(
                            ram_base,
                            ram_size,
                            pa0.wrapping_add(o as u64),
                            1,
                        )
                    })
                    .unwrap_or(0);
                return self.enter_trap(
                    Trap::Exception(access_fault),
                    pc_before,
                    va.wrapping_add(bad_off as u64),
                    Some(instruction),
                );
            }
            if let Some(pa1) = pa1 {
                if !crate::memory::contains_range(ram_base, ram_size, pa1, second_len) {
                    let bad_off = (0..second_len)
                        .find(|&o| {
                            !crate::memory::contains_range(
                                ram_base,
                                ram_size,
                                pa1.wrapping_add(o as u64),
                                1,
                            )
                        })
                        .unwrap_or(0);
                    return self.enter_trap(
                        Trap::Exception(access_fault),
                        pc_before,
                        va1.wrapping_add(bad_off as u64),
                        Some(instruction),
                    );
                }
            }
        }

        let spans: [(u64, u64, usize); 2] =
            [(va, pa0, first_len), (va1, pa1.unwrap_or(0), second_len)];

        let mut buf = [0u8; 8];
        if is_store {
            let rs2 = decoded.rs2.unwrap_or(0) as usize;
            let funct3 = decoded.funct3.map(|f| f as u8).unwrap_or(0);
            match decoded.opcode {
                Opcode::Store => {
                    buf.copy_from_slice(&self.state.regs[rs2].to_le_bytes());
                }
                Opcode::StoreFp => match funct3 {
                    1 => buf[..2].copy_from_slice(&self.state.fpr.read_raw_u16(rs2).to_le_bytes()),
                    2 => buf[..4].copy_from_slice(&self.state.fpr.read_raw_u32(rs2).to_le_bytes()),
                    3 => buf.copy_from_slice(&self.state.fpr.read(rs2).bits().to_le_bytes()),
                    _ => {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                },
                _ => unreachable!("misaligned scalar checked above"),
            }

            let pre_store_gen = self.begin_hart_store_tlb_tracking(Some((true, va, width as u64)));
            let mut writes_issued: u64 = 0;

            if let Some(access) = self.data_access.clone() {
                // Plan naturally aligned bus chunks (at most 4 for width <= 8).
                let mut chunks: [(u64, u64, PhysicalWidth, usize); 8] =
                    [(0, 0, PhysicalWidth::Byte, 0); 8];
                let mut chunk_count = 0usize;
                let mut buf_pos = 0usize;
                for &(span_va, span_pa, span_len) in &spans {
                    let mut off = 0usize;
                    while off < span_len {
                        let chunk_va = span_va.wrapping_add(off as u64);
                        let cur_pa = span_pa.wrapping_add(off as u64);
                        let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        };
                        let chunk_w = Self::largest_aligned_width(issued, span_len - off);
                        let wbytes = chunk_w.bytes();
                        chunks[chunk_count] = (chunk_va, issued, chunk_w, buf_pos);
                        chunk_count += 1;
                        off += wbytes;
                        buf_pos += wbytes;
                    }
                }

                let mut port = match access.lock() {
                    Ok(port) => port,
                    Err(_) => {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock physical data access",
                        );
                    }
                };

                // On non-native (TLM / custom) ports, a target inside the RAM
                // window can still dynamically reject a later chunk. Snapshot
                // original bytes and pre-probe write acceptance on chunks
                // `1..chunk_count` before mutating chunk 0, and roll back any
                // earlier writes if a stateful target still rejects a later
                // real write.
                let mut orig = [[0u8; 8]; 8];
                let tlm_multi_chunk = self.native_ram_tlb.is_none() && chunk_count > 1;
                if tlm_multi_chunk {
                    for (idx, &(chunk_va, issued, chunk_w, _)) in
                        chunks[..chunk_count].iter().enumerate()
                    {
                        let wbytes = chunk_w.bytes();
                        let read_req = match PhysicalRequest::data_read(issued, chunk_w) {
                            Ok(req) => req,
                            Err(err) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::Invariant,
                                    format!("malformed misaligned store snapshot request: {err}"),
                                );
                            }
                        };
                        match port.access(read_req) {
                            Ok(resp) => {
                                let Some(bytes) = resp.read_bytes() else {
                                    return self.simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        "misaligned store snapshot returned no read completion",
                                    );
                                };
                                if bytes.len() != wbytes {
                                    return self.simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        format!(
                                            "misaligned store snapshot returned {} bytes, expected {wbytes}",
                                            bytes.len()
                                        ),
                                    );
                                }
                                orig[idx][..wbytes].copy_from_slice(bytes);
                            }
                            Err(PhysicalAccessError::TargetRejected(_)) => {
                                return self.enter_trap(
                                    Trap::Exception(access_fault),
                                    pc_before,
                                    chunk_va,
                                    Some(instruction),
                                );
                            }
                            Err(PhysicalAccessError::BackendFailure(failure)) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    failure.context,
                                );
                            }
                            Err(PhysicalAccessError::Protocol(err)) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    err.to_string(),
                                );
                            }
                            Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                                return self
                                    .unresolved_physical_failure(pc_before, unknown.context);
                            }
                        }
                    }

                    for idx in 1..chunk_count {
                        let (chunk_va, issued, chunk_w, _) = chunks[idx];
                        let wbytes = chunk_w.bytes();
                        let probe_req = match PhysicalRequest::data_write(
                            issued,
                            chunk_w,
                            &orig[idx][..wbytes],
                        ) {
                            Ok(req) => req,
                            Err(err) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::Invariant,
                                    format!("malformed misaligned store probe request: {err}"),
                                );
                            }
                        };
                        match port.access(probe_req) {
                            Ok(resp) if resp.is_write_acknowledgement() => {}
                            Ok(_) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    "misaligned store probe returned non-acknowledgement response",
                                );
                            }
                            Err(PhysicalAccessError::TargetRejected(_)) => {
                                return self.enter_trap(
                                    Trap::Exception(access_fault),
                                    pc_before,
                                    chunk_va,
                                    Some(instruction),
                                );
                            }
                            Err(PhysicalAccessError::BackendFailure(failure)) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    failure.context,
                                );
                            }
                            Err(PhysicalAccessError::Protocol(err)) => {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    err.to_string(),
                                );
                            }
                            Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                                return self
                                    .unresolved_physical_failure(pc_before, unknown.context);
                            }
                        }
                    }
                }

                for idx in 0..chunk_count {
                    let (chunk_va, issued, chunk_w, bpos) = chunks[idx];
                    let wbytes = chunk_w.bytes();
                    let slice = &buf[bpos..bpos + wbytes];
                    let request = match PhysicalRequest::data_write(issued, chunk_w, slice) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed misaligned store request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) if resp.is_write_acknowledgement() => {
                            writes_issued += 1;
                            if let Some(journal) = &self.memory_journal {
                                let mut wbuf = [0u8; 8];
                                wbuf[..wbytes].copy_from_slice(slice);
                                journal.borrow_mut().push(MemoryEffect {
                                    guest_address: chunk_va,
                                    issued_address: Some(issued),
                                    width: chunk_w,
                                    read: None,
                                    write: Some(wbuf),
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Ok(_) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                "misaligned store returned non-acknowledgement response",
                            );
                        }
                        Err(PhysicalAccessError::TargetRejected(_)) => {
                            if tlm_multi_chunk {
                                for prev in (0..idx).rev() {
                                    let (_, prev_issued, prev_w, _) = chunks[prev];
                                    let prev_bytes = prev_w.bytes();
                                    let Ok(rb_req) = PhysicalRequest::data_write(
                                        prev_issued,
                                        prev_w,
                                        &orig[prev][..prev_bytes],
                                    ) else {
                                        continue;
                                    };
                                    match port.access(rb_req) {
                                        Ok(resp) if resp.is_write_acknowledgement() => {}
                                        Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                                            return self.unresolved_physical_failure(
                                                pc_before,
                                                unknown.context,
                                            );
                                        }
                                        Err(PhysicalAccessError::BackendFailure(failure)) => {
                                            return self.simulator_failure(
                                                pc_before,
                                                SimulatorFailureKind::HostBackend,
                                                failure.context,
                                            );
                                        }
                                        Err(PhysicalAccessError::Protocol(err)) => {
                                            return self.simulator_failure(
                                                pc_before,
                                                SimulatorFailureKind::HostBackend,
                                                err.to_string(),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        }
                        Err(PhysicalAccessError::BackendFailure(failure)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                failure.context,
                            );
                        }
                        Err(PhysicalAccessError::Protocol(err)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                err.to_string(),
                            );
                        }
                        Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                            return self.unresolved_physical_failure(pc_before, unknown.context);
                        }
                    }
                }
            } else {
                let data_mem = self.data_mem.clone();
                let mut mem = match data_mem.lock() {
                    Ok(mem) => mem,
                    Err(_) => {
                        return self.simulator_failure(
                            pc_before,
                            SimulatorFailureKind::HostBackend,
                            "failed to lock data memory",
                        );
                    }
                };
                let mut buf_pos = 0usize;
                for &(span_va, span_pa, span_len) in &spans {
                    for off in 0..span_len {
                        let chunk_va = span_va.wrapping_add(off as u64);
                        let cur_pa = span_pa.wrapping_add(off as u64);
                        let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                            drop(mem);
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        };
                        if let Err(err) = mem.write_byte(issued, buf[buf_pos]) {
                            drop(mem);
                            return match err {
                                MemoryError::Backend(msg) | MemoryError::Protocol(msg) => self
                                    .simulator_failure(
                                        pc_before,
                                        SimulatorFailureKind::HostBackend,
                                        msg,
                                    ),
                                MemoryError::Unknown(msg) => {
                                    self.unresolved_physical_failure(pc_before, msg)
                                }
                                _ => self.enter_trap(
                                    Trap::Exception(access_fault),
                                    pc_before,
                                    chunk_va,
                                    Some(instruction),
                                ),
                            };
                        }
                        buf_pos += 1;
                    }
                }
            }

            self.finish_hart_multi_store_tlb_tracking(
                pre_store_gen,
                pa0,
                first_len,
                pa1.map(|p| (p, second_len)),
                writes_issued,
            );
            let debugging = self.debug_word.is_some();
            if self.observation_demand {
                self.state.csr.begin_observation(true);
                self.state.csr.begin_fp_csr_observation(true);
                self.state.fpr.begin_observation(true);
            }
            self.state.instruction_length = instruction_length;
            self.state.pc = self.state.pc.wrapping_add(u64::from(instruction_length));
            self.state.regs[0] = 0;
            let minstret = if debugging {
                self.state.csr.minstret_value()
            } else {
                self.state.csr.increment_minstret()
            };
            if !debugging {
                self.state.csr.increment_mcycle();
            }
            self.gpr_destination = None;
            let privilege = self.state.privilege;
            let next_pc = self.state.pc;
            return StepOutcome::InstructionRetired(InstructionRetired {
                pc: pc_before,
                next_pc,
                instruction,
                instruction_length,
                privilege,
                next_privilege: privilege,
                minstret,
                explicit_minstret_write: false,
            });
        }

        // Misaligned scalar load path.
        if let Some(access) = self.data_access.clone() {
            let mut port = match access.lock() {
                Ok(port) => port,
                Err(_) => {
                    return self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock physical data access",
                    );
                }
            };
            let mut buf_pos = 0usize;
            for &(span_va, span_pa, span_len) in &spans {
                let mut off = 0usize;
                while off < span_len {
                    let chunk_va = span_va.wrapping_add(off as u64);
                    let cur_pa = span_pa.wrapping_add(off as u64);
                    let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                        return self.enter_trap(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            Some(instruction),
                        );
                    };
                    let chunk_w = Self::largest_aligned_width(issued, span_len - off);
                    let wbytes = chunk_w.bytes();
                    let request = match PhysicalRequest::data_read(issued, chunk_w) {
                        Ok(req) => req,
                        Err(err) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::Invariant,
                                format!("malformed misaligned load request: {err}"),
                            );
                        }
                    };
                    match port.access(request) {
                        Ok(resp) => {
                            let Some(bytes) = resp.read_bytes() else {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    "misaligned load returned no read completion",
                                );
                            };
                            if bytes.len() != wbytes {
                                return self.simulator_failure(
                                    pc_before,
                                    SimulatorFailureKind::HostBackend,
                                    format!(
                                        "misaligned load returned {} bytes, expected {wbytes}",
                                        bytes.len()
                                    ),
                                );
                            }
                            buf[buf_pos..buf_pos + wbytes].copy_from_slice(bytes);
                            if let Some(journal) = &self.memory_journal {
                                let mut rbuf = [0u8; 8];
                                rbuf[..wbytes].copy_from_slice(bytes);
                                journal.borrow_mut().push(MemoryEffect {
                                    guest_address: chunk_va,
                                    issued_address: Some(issued),
                                    width: chunk_w,
                                    read: Some(rbuf),
                                    write: None,
                                    atomic: None,
                                    implicit: false,
                                });
                            }
                        }
                        Err(PhysicalAccessError::TargetRejected(_)) => {
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        }
                        Err(PhysicalAccessError::BackendFailure(failure)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                failure.context,
                            );
                        }
                        Err(PhysicalAccessError::Protocol(err)) => {
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                err.to_string(),
                            );
                        }
                        Err(PhysicalAccessError::UnknownCompletion(unknown)) => {
                            return self.unresolved_physical_failure(pc_before, unknown.context);
                        }
                    }
                    off += wbytes;
                    buf_pos += wbytes;
                }
            }
        } else {
            let data_mem = self.data_mem.clone();
            let mem = match data_mem.lock() {
                Ok(mem) => mem,
                Err(_) => {
                    return self.simulator_failure(
                        pc_before,
                        SimulatorFailureKind::HostBackend,
                        "failed to lock data memory",
                    );
                }
            };
            let mut buf_pos = 0usize;
            for &(span_va, span_pa, span_len) in &spans {
                for off in 0..span_len {
                    let chunk_va = span_va.wrapping_add(off as u64);
                    let cur_pa = span_pa.wrapping_add(off as u64);
                    let Some(issued) = cur_pa.checked_sub(self.base_addr) else {
                        drop(mem);
                        return self.enter_trap(
                            Trap::Exception(access_fault),
                            pc_before,
                            chunk_va,
                            Some(instruction),
                        );
                    };
                    match mem.read_byte(issued) {
                        Ok(byte) => buf[buf_pos] = byte,
                        Err(MemoryError::Backend(msg) | MemoryError::Protocol(msg)) => {
                            drop(mem);
                            return self.simulator_failure(
                                pc_before,
                                SimulatorFailureKind::HostBackend,
                                msg,
                            );
                        }
                        Err(MemoryError::Unknown(msg)) => {
                            drop(mem);
                            return self.unresolved_physical_failure(pc_before, msg);
                        }
                        Err(_) => {
                            drop(mem);
                            return self.enter_trap(
                                Trap::Exception(access_fault),
                                pc_before,
                                chunk_va,
                                Some(instruction),
                            );
                        }
                    }
                    buf_pos += 1;
                }
            }
        }

        let mut staged = self.state.clone();
        staged.instruction_length = instruction_length;
        if self.observation_demand {
            staged.csr.begin_observation(true);
            staged.csr.begin_fp_csr_observation(true);
            staged.fpr.begin_observation(true);
        }
        let rd = decoded.rd.unwrap_or(0);
        let funct3 = decoded.funct3.map(|f| f as u8).unwrap_or(0);
        let destination = match decoded.opcode {
            Opcode::Load => {
                let value = match funct3 {
                    1 => i16::from_le_bytes([buf[0], buf[1]]) as i64 as u64,
                    5 => u16::from_le_bytes([buf[0], buf[1]]) as u64,
                    2 => i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64 as u64,
                    6 => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
                    3 => u64::from_le_bytes(buf),
                    _ => {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                };
                staged.regs[rd as usize] = value;
                Some(rd)
            }
            Opcode::LoadFp => {
                match funct3 {
                    1 => {
                        staged
                            .fpr
                            .write_u16(rd as usize, u16::from_le_bytes([buf[0], buf[1]]));
                        staged.mark_fs_dirty();
                    }
                    2 => {
                        staged.fpr.write_u32(
                            rd as usize,
                            u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                        );
                        staged.mark_fs_dirty();
                    }
                    3 => {
                        staged.fpr.write(
                            rd as usize,
                            crate::fpu::Fpr::from_bits(u64::from_le_bytes(buf)),
                        );
                        staged.mark_fs_dirty();
                    }
                    _ => {
                        return self.enter_trap(
                            Trap::Exception(ExceptionCause::IllegalInstruction),
                            pc_before,
                            self.illegal_word_tval(instruction),
                            Some(instruction),
                        );
                    }
                }
                None
            }
            _ => unreachable!("misaligned scalar checked above"),
        };

        let debugging = self.debug_word.is_some();
        staged.pc = staged.pc.wrapping_add(u64::from(instruction_length));
        staged.regs[0] = 0;
        let minstret = if debugging {
            staged.csr.minstret_value()
        } else {
            staged.csr.increment_minstret()
        };
        if !debugging {
            staged.csr.increment_mcycle();
        }
        self.gpr_destination = destination;
        let privilege = self.state.privilege;
        let next_pc = staged.pc;
        self.state = staged;
        StepOutcome::InstructionRetired(InstructionRetired {
            pc: pc_before,
            next_pc,
            instruction,
            instruction_length,
            privilege,
            next_privilege: privilege,
            minstret,
            explicit_minstret_write: false,
        })
    }

    /// Run until the core budget is exhausted.  This compatibility method
    /// counts completed Hart turns; the public executor applies platform stop
    /// and host-slot policy around [`Self::step_outcome`].
    pub fn run(&mut self, max_cycles: u64) -> Result<u64> {
        let mut cycles = 0;
        while cycles < max_cycles {
            match self.step_outcome() {
                StepOutcome::InstructionRetired(_) | StepOutcome::TrapEntered(_) => {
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
}
