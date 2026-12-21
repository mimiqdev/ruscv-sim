//! Pluggable ISA extension, decode overlay, and routed CSR bank architecture (ADR-0005).
//!
//! Extensions attach to a Machine or Hart at composition time through [`ExtensionRegistry`].
//! Composition validates space ownership, instruction-length prefixes, exact-encoding and CSR
//! disjointness against the selected [`IsaProfile`] base oracle and all peer extensions, and
//! per-turn physical transaction budgets before execution begins.

pub mod oracle;
pub mod rvv;
pub mod testing;
pub mod zawrs;
pub mod zba;
pub mod zbb;
pub mod zbs;
pub mod zcb;
pub mod zcmop;
pub mod zfa;
pub mod zfhmin;
pub mod zicbom;
pub mod zicond;
pub mod zimop;

pub use rvv::{
    rvv_extension, rvv_extension_128, rvv_extension_with_features, rvv_rva23_extension,
    RvvExtension, RvvFeatures, RvvState,
};
pub use zawrs::{zawrs_extension, ZawrsExtension};
pub use zba::{zba_extension, ZbaExtension};
pub use zbb::{zbb_extension, ZbbExtension};
pub use zbs::{zbs_extension, ZbsExtension};
pub use zcb::{zcb_extension, ZcbExtension};
pub use zcmop::{zcmop_extension, ZcmopExtension};
pub use zfa::{zfa_extension, ZfaExtension};
pub use zfhmin::{zfhmin_extension, ZfhminExtension};
pub use zicbom::{zicbom_extension, ZicbomExtension};
pub use zicond::{zicond_extension, ZicondExtension};
pub use zimop::{zimop_extension, ZimopExtension};

use crate::core::trap::ExceptionCause;
use crate::core::PrivilegeMode;
use crate::csr::CsrError;
use crate::isa::IsaProfile;
use crate::physical::PhysicalWidth;
use std::any::Any;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use thiserror::Error;

/// Unique identifier for a registered extension.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExtensionId {
    /// Extension name (for example, `"vendor_crypto"` or `"p_draft"`).
    pub name: String,
    /// Version or draft tag (for example, `"1.0"` or `"0.9.11"`).
    pub version: String,
}

impl ExtensionId {
    /// Constructs a new [`ExtensionId`].
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

impl fmt::Display for ExtensionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

/// Architectural classification of a pluggable extension (ADR-0005 §2.1.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionClass {
    /// Non-standard / vendor custom extension.
    ///
    /// Sets `misa.X` (bit 23). Instruction claims must stay wholly within RV64 32-bit
    /// `custom-0..3` major opcodes and CSR claims within Privileged Spec §2.1 custom CSR ranges.
    Custom,
    /// Named ratified standard or draft standard extension.
    ///
    /// Draft extensions (`ratified: false`) must leave `misa_bit: None` (so `misa.X` and all
    /// standard `misa` letter bits remain unaffected). Ratified optional standard extensions
    /// (`ratified: true`) may declare their authorized standard `misa` letter bit (`0..26`,
    /// excluding `X`). Standard/draft extensions must not claim `custom-0..3` opcodes or
    /// Privileged Spec §2.1 custom CSR ranges.
    StandardOrDraft {
        spec_name: String,
        spec_version: String,
        ratified: bool,
        misa_bit: Option<u8>,
    },
}

/// Fixed instruction length of a single encoding claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstructionLength {
    /// 16-bit compressed encoding (only valid on `IALIGN = 16` profiles and non-custom extensions).
    Len16,
    /// 32-bit standard-length encoding (`bits[1:0] == 0b11` and `bits[4:2] != 0b111`).
    Len32,
}

impl InstructionLength {
    /// Length in bytes (`2` or `4`).
    pub const fn bytes(self) -> u8 {
        match self {
            Self::Len16 => 2,
            Self::Len32 => 4,
        }
    }
}

/// Semantic class of a claimed instruction for Debug Mode program-buffer eligibility (ADR-0005 §2.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InstructionKind {
    /// Register, CSR, or data-memory operation (eligible in Debug Mode program buffer unless
    /// the extension itself is marked guest-only).
    #[default]
    RegisterCsrData,
    /// Control-transfer operation (excluded from program buffer).
    ControlTransfer,
    /// PC-dependent operation such as `AUIPC`-like encodings (excluded from program buffer).
    PcDependent,
    /// Privilege-changing operation (excluded from program buffer).
    PrivilegeChanging,
}

/// Per-encoding execution atomicity policy (ADR-0005 §2.1.3, §2.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExecutionAtomicity {
    /// Whole-instruction atomic rollback on any architectural trap (default).
    #[default]
    AtomicInstruction,
    /// Precise element-granularity `vstart` resumable vector memory (Phase 3 RVV;
    /// admitted on both `UnboundedNative` and `Bounded` routes under the 2026-12-10
    /// ADR-0004 54-transaction turn bound).
    ElementResumable,
    /// RVV fault-only-first load shortening `vl` on non-zero element faults (Phase 3 RVV;
    /// admitted on both `UnboundedNative` and `Bounded` routes under the 2026-12-10
    /// ADR-0004 54-transaction turn bound).
    FaultOnlyFirst,
}

/// Architectural context-status domain owned or participated in by an extension (ADR-0005 §2.1.3, §2.2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContextStatusClass {
    /// Extension does not participate in `mstatus.XS` or `mstatus.VS`.
    #[default]
    None,
    /// Custom user-context state aggregated read-only into `mstatus.XS`/`sstatus.XS`.
    UserCustomXs,
    /// Vector context state bound to the single Hart-owned writable `mstatus.VS`/`sstatus.VS`
    /// (permitted only for one authorized ratified RVV module).
    VectorVs,
}

/// One fixed-length `(mask, match_bits)` instruction encoding claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EncodingClaim {
    /// Fixed instruction length (`16-bit` or `32-bit`).
    pub length: InstructionLength,
    /// Bit mask specifying constrained bits.
    pub mask: u32,
    /// Required values for bits set in `mask` (`match_bits & !mask == 0`).
    pub match_bits: u32,
    /// Semantic class for Debug Mode program-buffer eligibility.
    pub kind: InstructionKind,
    /// Per-encoding execution atomicity policy.
    pub atomicity: ExecutionAtomicity,
    /// True if executing this encoding can access data memory or perform a cache-block op
    /// (excluded from in-batch `ExtCall` block admission).
    pub may_access_memory: bool,
}

impl EncodingClaim {
    /// Creates a 32-bit `RegisterCsrData` / `AtomicInstruction` encoding claim.
    pub const fn new_32(mask: u32, match_bits: u32) -> Self {
        Self {
            length: InstructionLength::Len32,
            mask,
            match_bits,
            kind: InstructionKind::RegisterCsrData,
            atomicity: ExecutionAtomicity::AtomicInstruction,
            may_access_memory: false,
        }
    }

    /// Creates a 16-bit `RegisterCsrData` / `AtomicInstruction` encoding claim.
    pub const fn new_16(mask: u16, match_bits: u16) -> Self {
        Self {
            length: InstructionLength::Len16,
            mask: mask as u32,
            match_bits: match_bits as u32,
            kind: InstructionKind::RegisterCsrData,
            atomicity: ExecutionAtomicity::AtomicInstruction,
            may_access_memory: false,
        }
    }

    /// Overrides the instruction semantic kind (for example, `ControlTransfer` or `PcDependent`).
    pub const fn with_kind(mut self, kind: InstructionKind) -> Self {
        self.kind = kind;
        self
    }

    /// Overrides the per-encoding execution atomicity policy.
    pub const fn with_atomicity(mut self, atomicity: ExecutionAtomicity) -> Self {
        self.atomicity = atomicity;
        self
    }

    /// Marks this claim as accessing data memory or issuing a cache-block operation.
    pub const fn with_memory_access(mut self) -> Self {
        self.may_access_memory = true;
        self
    }

    /// True if `raw` matches this claim's `(mask, match_bits)` pattern.
    #[inline]
    pub const fn matches(self, raw: u32) -> bool {
        (raw & self.mask) == self.match_bits
    }
}

/// Inclusive 12-bit CSR address range claimed by an extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CsrRange {
    pub start: u16,
    pub end: u16,
}

impl CsrRange {
    /// Single CSR address claim.
    pub const fn single(addr: u16) -> Self {
        Self {
            start: addr,
            end: addr,
        }
    }

    /// Inclusive CSR address range claim.
    pub const fn inclusive(start: u16, end: u16) -> Self {
        Self { start, end }
    }

    /// Iterates over all addresses in the range.
    pub fn iter(self) -> RangeInclusive<u16> {
        self.start..=self.end
    }
}

/// Worst-case per-instruction physical-access footprint declared by an extension (ADR-0005 §2.1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TransactionBudget {
    /// Maximum number of data-side Sv39 translation invocations one instruction can perform,
    /// counting every invocation including repeated walks to the same page.
    pub max_data_translations: u64,
    /// Maximum explicit data-access, snapshot, and rollback physical transactions one instruction
    /// can issue.
    pub max_data_transactions: u64,
}

impl TransactionBudget {
    /// Pure register/CSR extension with zero data-side physical accesses.
    pub const ZERO: Self = Self {
        max_data_translations: 0,
        max_data_transactions: 0,
    };

    /// Worst-case data-side physical transactions under Sv39:
    /// `max_data_translations * 5 + max_data_transactions`.
    pub const fn data_side_transactions(self) -> Option<u64> {
        self.data_side_transactions_for_paging(crate::isa::MaxPagingMode::Sv39)
    }

    /// Worst-case data-side physical transactions for `max_paging`:
    /// `max_data_translations * max_paging.max_walk_transactions() + max_data_transactions`.
    pub const fn data_side_transactions_for_paging(
        self,
        max_paging: crate::isa::MaxPagingMode,
    ) -> Option<u64> {
        self.data_side_transactions_for_paging_and_hypervisor(max_paging, false)
    }

    /// Worst-case data-side physical transactions for `(max_paging, hypervisor)`:
    /// `max_data_translations * max_paging.max_walk_transactions_for_hypervisor(hypervisor)
    /// + max_data_transactions`.
    pub const fn data_side_transactions_for_paging_and_hypervisor(
        self,
        max_paging: crate::isa::MaxPagingMode,
        hypervisor: bool,
    ) -> Option<u64> {
        match self
            .max_data_translations
            .checked_mul(max_paging.max_walk_transactions_for_hypervisor(hypervisor))
        {
            Some(walks) => walks.checked_add(self.max_data_transactions),
            None => None,
        }
    }
}

/// Route policy for composition-time transaction-budget enforcement (ADR-0005 §2.1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompositionRoute {
    /// Bounded / TLM route: enforces `worst_case_fetch + data_side <= 18 / 33`.
    #[default]
    Bounded,
    /// Explicitly opted-in unbounded native-only route (never valid on TLM).
    UnboundedNative,
}

/// Two-bit user-context extension status (`mstatus.XS` / `sstatus.XS`, Privileged Spec §3.1.6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum ExtensionStatus {
    #[default]
    Off = 0,
    Initial = 1,
    Clean = 2,
    Dirty = 3,
}

impl ExtensionStatus {
    /// Converts a 2-bit encoding (`0..=3`) to [`ExtensionStatus`].
    pub const fn from_bits(bits: u64) -> Self {
        match bits & 0b11 {
            0 => Self::Off,
            1 => Self::Initial,
            2 => Self::Clean,
            _ => Self::Dirty,
        }
    }

    /// Aggregates two extension statuses per Privileged Spec §3.1.6.6:
    /// `Dirty > Clean > Initial > Off`.
    pub const fn aggregate(self, other: Self) -> Self {
        if (self as u8) >= (other as u8) {
            self
        } else {
            other
        }
    }
}

pub use crate::csr::CsrSideEffects;

/// Result of a routed CSR bank write (ADR-0005 §2.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrWriteOutcome {
    /// WARL-legalized value stored by the bank (recorded directly without a post-write re-read).
    pub new_value: u64,
    /// Structured Hart side-effect flags.
    pub side_effects: CsrSideEffects,
}

/// Context passed to a routed CSR bank on read/write dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrAccessContext {
    /// Effective privilege mode of the access.
    pub privilege: PrivilegeMode,
    /// True for Debug Module abstract CSR access (`debug_read_csr`/`debug_write_csr`).
    pub is_debug_abstract: bool,
    /// Current `menvcfg` value.
    pub menvcfg: u64,
    /// Current `senvcfg` value.
    pub senvcfg: u64,
    /// Current `mcounteren` value.
    pub mcounteren: u64,
    /// Current `scounteren` value.
    pub scounteren: u64,
}

/// Immutable composition-time descriptor for a pluggable ISA/CSR extension (ADR-0005 §2.1.3).
#[derive(Debug, Clone)]
pub struct ExtensionDescriptor {
    /// Unique name and version/draft tag.
    pub id: ExtensionId,
    /// Custom vs standard/draft classification.
    pub class: ExtensionClass,
    /// Claimed fixed-length instruction encoding domains.
    pub encodings: Vec<EncodingClaim>,
    /// Claimed 12-bit CSR address ranges.
    pub csrs: Vec<CsrRange>,
    /// Whether this extension owns per-Hart architectural state.
    pub has_state: bool,
    /// Context-status domain (`None`, `UserCustomXs`, or `VectorVs`).
    pub context_status: ContextStatusClass,
    /// Whether `RegisterCsrData` instructions in this extension are eligible in Debug Mode
    /// program buffers (`false` marks the extension guest-only).
    pub program_buffer_eligible: bool,
    /// Per-instruction worst-case physical-access footprint.
    pub budget: TransactionBudget,
}

impl ExtensionDescriptor {
    /// True if this extension participates in read-only `mstatus.XS` aggregation.
    #[inline]
    pub const fn tracks_xs(&self) -> bool {
        matches!(self.context_status, ContextStatusClass::UserCustomXs)
    }

    /// True if this extension is bound to Hart-owned writable `mstatus.VS`.
    #[inline]
    pub const fn tracks_vs(&self) -> bool {
        matches!(self.context_status, ContextStatusClass::VectorVs)
    }

    /// True if this extension is a ratified standard extension (`StandardOrDraft { ratified: true, .. }`).
    #[inline]
    pub const fn is_ratified_standard(&self) -> bool {
        matches!(
            self.class,
            ExtensionClass::StandardOrDraft { ratified: true, .. }
        )
    }
}

/// Closed set of side-effect-bounded scalar register-register (and unary) primitives
/// admitted by Phase 2 fast-path lowering (ADR-0005 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FastScalarRrOp {
    /// `Zicond` `czero.eqz`: `if rs2 == 0 { 0 } else { rs1 }`.
    CzeroEqz = 0,
    /// `Zicond` `czero.nez`: `if rs2 != 0 { 0 } else { rs1 }`.
    CzeroNez = 1,
    /// `Zba` `add.uw`.
    AddUw = 2,
    /// `Zba` `sh1add`.
    Sh1Add = 3,
    /// `Zba` `sh2add`.
    Sh2Add = 4,
    /// `Zba` `sh3add`.
    Sh3Add = 5,
    /// `Zba` `sh1add.uw`.
    Sh1AddUw = 6,
    /// `Zba` `sh2add.uw`.
    Sh2AddUw = 7,
    /// `Zba` `sh3add.uw`.
    Sh3AddUw = 8,
    /// `Zbb` `andn`.
    Andn = 9,
    /// `Zbb` `orn`.
    Orn = 10,
    /// `Zbb` `xnor`.
    Xnor = 11,
    /// `Zbb` `clz`.
    Clz = 12,
    /// `Zbb` `clzw`.
    Clzw = 13,
    /// `Zbb` `ctz`.
    Ctz = 14,
    /// `Zbb` `ctzw`.
    Ctzw = 15,
    /// `Zbb` `cpop`.
    Cpop = 16,
    /// `Zbb` `cpopw`.
    Cpopw = 17,
    /// `Zbb` `max`.
    Max = 18,
    /// `Zbb` `maxu`.
    Maxu = 19,
    /// `Zbb` `min`.
    Min = 20,
    /// `Zbb` `minu`.
    Minu = 21,
    /// `Zbb` `sext.b`.
    SextB = 22,
    /// `Zbb` `sext.h`.
    SextH = 23,
    /// `Zbb` `zext.h`.
    ZextH = 24,
    /// `Zbb` `rol`.
    Rol = 25,
    /// `Zbb` `rolw`.
    Rolw = 26,
    /// `Zbb` `ror`.
    Ror = 27,
    /// `Zbb` `rorw`.
    Rorw = 28,
    /// `Zbb` `orc.b`.
    OrcB = 29,
    /// `Zbb` `rev8`.
    Rev8 = 30,
    /// `Zbs` `bclr`.
    Bclr = 31,
    /// `Zbs` `bext`.
    Bext = 32,
    /// `Zbs` `binv`.
    Binv = 33,
    /// `Zbs` `bset`.
    Bset = 34,
    /// `Zimop` `mop.r.*` / `mop.rr.*`: writes `0` to `rd`.
    Zero = 35,
    /// `Zcb` `c.mul`: `r1.wrapping_mul(r2)`.
    Mul = 36,
    /// `Zcb` `c.zext.b`: `r1 & 0xFF`.
    ZextB = 37,
    /// `Zcb` `c.not`: `!r1`.
    Not = 38,
}

impl FastScalarRrOp {
    /// Decodes a compact `u8` tag stored inside `FastOp`.
    #[inline]
    pub const fn from_u8(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::CzeroEqz,
            1 => Self::CzeroNez,
            2 => Self::AddUw,
            3 => Self::Sh1Add,
            4 => Self::Sh2Add,
            5 => Self::Sh3Add,
            6 => Self::Sh1AddUw,
            7 => Self::Sh2AddUw,
            8 => Self::Sh3AddUw,
            9 => Self::Andn,
            10 => Self::Orn,
            11 => Self::Xnor,
            12 => Self::Clz,
            13 => Self::Clzw,
            14 => Self::Ctz,
            15 => Self::Ctzw,
            16 => Self::Cpop,
            17 => Self::Cpopw,
            18 => Self::Max,
            19 => Self::Maxu,
            20 => Self::Min,
            21 => Self::Minu,
            22 => Self::SextB,
            23 => Self::SextH,
            24 => Self::ZextH,
            25 => Self::Rol,
            26 => Self::Rolw,
            27 => Self::Ror,
            28 => Self::Rorw,
            29 => Self::OrcB,
            30 => Self::Rev8,
            31 => Self::Bclr,
            32 => Self::Bext,
            33 => Self::Binv,
            34 => Self::Bset,
            35 => Self::Zero,
            36 => Self::Mul,
            37 => Self::ZextB,
            38 => Self::Not,
            _ => return None,
        })
    }

    /// Single-source pure semantic evaluation shared between `IsaExtension::execute`
    /// and `src/core/fast.rs`.
    #[inline]
    pub const fn eval(self, r1: u64, r2: u64) -> u64 {
        match self {
            Self::CzeroEqz => {
                if r2 == 0 {
                    0
                } else {
                    r1
                }
            }
            Self::CzeroNez => {
                if r2 != 0 {
                    0
                } else {
                    r1
                }
            }
            Self::AddUw => (r1 & 0xFFFF_FFFF).wrapping_add(r2),
            Self::Sh1Add => (r1 << 1).wrapping_add(r2),
            Self::Sh2Add => (r1 << 2).wrapping_add(r2),
            Self::Sh3Add => (r1 << 3).wrapping_add(r2),
            Self::Sh1AddUw => ((r1 & 0xFFFF_FFFF) << 1).wrapping_add(r2),
            Self::Sh2AddUw => ((r1 & 0xFFFF_FFFF) << 2).wrapping_add(r2),
            Self::Sh3AddUw => ((r1 & 0xFFFF_FFFF) << 3).wrapping_add(r2),
            Self::Andn => r1 & !r2,
            Self::Orn => r1 | !r2,
            Self::Xnor => !(r1 ^ r2),
            Self::Clz => r1.leading_zeros() as u64,
            Self::Clzw => (r1 as u32).leading_zeros() as u64,
            Self::Ctz => r1.trailing_zeros() as u64,
            Self::Ctzw => (r1 as u32).trailing_zeros() as u64,
            Self::Cpop => r1.count_ones() as u64,
            Self::Cpopw => (r1 as u32).count_ones() as u64,
            Self::Max => {
                let a = r1 as i64;
                let b = r2 as i64;
                (if a >= b { a } else { b }) as u64
            }
            Self::Maxu => {
                if r1 >= r2 {
                    r1
                } else {
                    r2
                }
            }
            Self::Min => {
                let a = r1 as i64;
                let b = r2 as i64;
                (if a <= b { a } else { b }) as u64
            }
            Self::Minu => {
                if r1 <= r2 {
                    r1
                } else {
                    r2
                }
            }
            Self::SextB => (r1 as i8) as i64 as u64,
            Self::SextH => (r1 as i16) as i64 as u64,
            Self::ZextH => r1 & 0xFFFF,
            Self::Rol => r1.rotate_left((r2 & 63) as u32),
            Self::Rolw => (r1 as u32).rotate_left((r2 & 31) as u32) as i32 as i64 as u64,
            Self::Ror => r1.rotate_right((r2 & 63) as u32),
            Self::Rorw => (r1 as u32).rotate_right((r2 & 31) as u32) as i32 as i64 as u64,
            Self::OrcB => {
                let mut out = 0u64;
                let mut i = 0;
                while i < 8 {
                    let shift = i * 8;
                    if ((r1 >> shift) & 0xFF) != 0 {
                        out |= 0xFFu64 << shift;
                    }
                    i += 1;
                }
                out
            }
            Self::Rev8 => r1.swap_bytes(),
            Self::Bclr => r1 & !(1u64 << (r2 & 63)),
            Self::Bext => (r1 >> (r2 & 63)) & 1,
            Self::Binv => r1 ^ (1u64 << (r2 & 63)),
            Self::Bset => r1 | (1u64 << (r2 & 63)),
            Self::Zero => 0,
            Self::Mul => r1.wrapping_mul(r2),
            Self::ZextB => r1 & 0xFF,
            Self::Not => !r1,
        }
    }
}

/// Closed set of side-effect-bounded scalar immediate/shift primitives admitted by
/// Phase 2 fast-path lowering (ADR-0005 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FastScalarImmOp {
    /// `Zba` `slli.uw`.
    SlliUw = 0,
    /// `Zbb` `rori`.
    Rori = 1,
    /// `Zbb` `roriw`.
    Roriw = 2,
    /// `Zbs` `bclri`.
    Bclri = 3,
    /// `Zbs` `bexti`.
    Bexti = 4,
    /// `Zbs` `binvi`.
    Binvi = 5,
    /// `Zbs` `bseti`.
    Bseti = 6,
}

impl FastScalarImmOp {
    /// Decodes a compact `u8` tag stored inside `FastOp`.
    #[inline]
    pub const fn from_u8(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::SlliUw,
            1 => Self::Rori,
            2 => Self::Roriw,
            3 => Self::Bclri,
            4 => Self::Bexti,
            5 => Self::Binvi,
            6 => Self::Bseti,
            _ => return None,
        })
    }

    /// Single-source pure semantic evaluation shared between `IsaExtension::execute`
    /// and `src/core/fast.rs`.
    #[inline]
    pub const fn eval(self, r1: u64, imm: i32) -> u64 {
        let shamt = imm as u32;
        match self {
            Self::SlliUw => (r1 & 0xFFFF_FFFF) << (shamt & 63),
            Self::Rori => r1.rotate_right(shamt & 63),
            Self::Roriw => (r1 as u32).rotate_right(shamt & 31) as i32 as i64 as u64,
            Self::Bclri => r1 & !(1u64 << (shamt & 63)),
            Self::Bexti => (r1 >> (shamt & 63)) & 1,
            Self::Binvi => r1 ^ (1u64 << (shamt & 63)),
            Self::Bseti => r1 | (1u64 << (shamt & 63)),
        }
    }
}

/// Closed, Hart-validated fast-path operation descriptor returned by a ratified
/// `IsaExtension::lower_fast` hook (ADR-0005 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastLoweredOp {
    /// Pure scalar register-register (or unary) op: `rd = op.eval(rs1, rs2)`.
    ScalarRr {
        op: FastScalarRrOp,
        rd: u8,
        rs1: u8,
        rs2: u8,
    },
    /// Pure scalar immediate/shift op: `rd = op.eval(rs1, imm)`.
    ScalarImm {
        op: FastScalarImmOp,
        rd: u8,
        rs1: u8,
        imm: i32,
    },
}

impl FastLoweredOp {
    /// Tag offset separating [`FastScalarImmOp`] (`128..`) from [`FastScalarRrOp`] (`0..128`)
    /// inside compact 8-bit fast-op tags.
    pub const COMPACT_IMM_TAG_BASE: u8 = 128;

    /// Returns `true` when every referenced GPR index is in `0..32`.
    #[inline]
    pub const fn registers_valid(self) -> bool {
        match self {
            Self::ScalarRr { rd, rs1, rs2, .. } => rd < 32 && rs1 < 32 && rs2 < 32,
            Self::ScalarImm { rd, rs1, .. } => rd < 32 && rs1 < 32,
        }
    }

    /// Encodes this descriptor into `(rd, rs1, rs2_or_zero, compact_tag, imm)` for `FastOp`.
    #[inline]
    pub const fn into_compact_parts(self) -> (u8, u8, u8, u8, i32) {
        match self {
            Self::ScalarRr { op, rd, rs1, rs2 } => (rd, rs1, rs2, op as u8, 0),
            Self::ScalarImm { op, rd, rs1, imm } => {
                (rd, rs1, 0, Self::COMPACT_IMM_TAG_BASE + (op as u8), imm)
            }
        }
    }

    /// Evaluates a compact `(tag, imm)` scalar op encoded by [`Self::into_compact_parts`].
    #[inline]
    pub const fn eval_compact(tag: u8, imm: i32, r1: u64, r2: u64) -> Option<u64> {
        if tag >= Self::COMPACT_IMM_TAG_BASE {
            match FastScalarImmOp::from_u8(tag - Self::COMPACT_IMM_TAG_BASE) {
                Some(imm_op) => Some(imm_op.eval(r1, imm)),
                None => None,
            }
        } else {
            match FastScalarRrOp::from_u8(tag) {
                Some(rr_op) => Some(rr_op.eval(r1, r2)),
                None => None,
            }
        }
    }

    /// Single-source authoritative application to an [`ExtensionHost`].
    #[inline]
    pub fn apply(&self, host: &mut dyn ExtensionHost) {
        match *self {
            Self::ScalarRr { op, rd, rs1, rs2 } => {
                let val = op.eval(host.read_gpr(rs1), host.read_gpr(rs2));
                host.write_gpr(rd, val);
            }
            Self::ScalarImm { op, rd, rs1, imm } => {
                let val = op.eval(host.read_gpr(rs1), imm);
                host.write_gpr(rd, val);
            }
        }
    }

    /// Single-source authoritative application to a raw 32-entry GPR file,
    /// returning the written destination register (`None` when `rd == 0`).
    #[inline]
    pub fn apply_regs(&self, regs: &mut [u64; 32]) -> Option<u8> {
        match *self {
            Self::ScalarRr { op, rd, rs1, rs2 } => {
                let val = op.eval(regs[(rs1 & 0x1F) as usize], regs[(rs2 & 0x1F) as usize]);
                if rd != 0 {
                    regs[(rd & 0x1F) as usize] = val;
                    Some(rd & 0x1F)
                } else {
                    None
                }
            }
            Self::ScalarImm { op, rd, rs1, imm } => {
                let val = op.eval(regs[(rs1 & 0x1F) as usize], imm);
                if rd != 0 {
                    regs[(rd & 0x1F) as usize] = val;
                    Some(rd & 0x1F)
                } else {
                    None
                }
            }
        }
    }
}

/// Per-Hart architectural extension state stored inside `CoreState`/`CsrFile` (ADR-0005 §2.2.3).
///
/// Cloning is used for atomic staged-step snapshots and trap rollback; resetting creates a
/// fresh instance via [`IsaExtension::init_state`].
pub trait ExtensionState: Any + Send + Sync + fmt::Debug {
    /// Clones this per-Hart state for atomic staged-step rollback.
    fn clone_box(&self) -> Box<dyn ExtensionState>;

    /// Upcasts to `&dyn Any` for concrete downcasting inside the owning extension.
    fn as_any(&self) -> &dyn Any;

    /// Upcasts to `&mut dyn Any` for concrete downcasting inside the owning extension.
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Current 2-bit `XS` user-context status (only consulted when `descriptor.tracks_xs` is true).
    fn xs_status(&self) -> ExtensionStatus {
        ExtensionStatus::Off
    }

    /// Appends per-turn architectural CSR and vector register (`v0..v31`) deltas relative to
    /// `before` into `csr_writes` and `vrf_writes` for observation (`ProgressRecord` /
    /// `CommitRecord` / `TrapRecord`).
    ///
    /// Implementations should avoid duplicating any CSR address already present in `csr_writes`.
    fn observe_delta(
        &self,
        _before: &dyn ExtensionState,
        _csr_writes: &mut Vec<crate::csr::CsrAccess>,
        _vrf_writes: &mut Vec<crate::core::observation::VectorRegisterWrite>,
    ) {
    }

    /// Returns `true` when this state handles transaction undo in place via
    /// [`begin_undo`](Self::begin_undo), [`commit_undo`](Self::commit_undo), and
    /// [`rollback_undo`](Self::rollback_undo), avoiding a `clone_box()` fallback snapshot.
    fn supports_in_place_undo(&self) -> bool {
        false
    }

    /// Starts an in-place undo transaction before an extension instruction executes.
    fn begin_undo(&mut self) {}

    /// Commits an in-place undo transaction on retirement or surviving resumable progress.
    fn commit_undo(&mut self) {}

    /// Rolls back an in-place undo transaction on trap or failure.
    ///
    /// Returns `true` if handled in place without needing a `clone_box()` fallback.
    fn rollback_undo(&mut self) -> bool {
        false
    }

    /// Encodes this per-Hart state as a versioned canonical section (ADR-0007 §5.2).
    ///
    /// The default reports that the state is not checkpointable, so an
    /// extension that keeps it fails checkpointing closed.
    fn snapshot_state(
        &self,
    ) -> Result<crate::snapshot::SnapshotSection, crate::snapshot::SnapshotError> {
        Err(crate::snapshot::SnapshotError::NotCheckpointable)
    }

    /// Restores this freshly constructed per-Hart state from a canonical
    /// section previously produced by [`Self::snapshot_state`] (ADR-0007 §5.2).
    ///
    /// The default reports that the state is not checkpointable, so an
    /// extension that keeps it fails restoring closed.
    fn restore_state(
        &mut self,
        _schema_version: u32,
        _bytes: &[u8],
    ) -> Result<(), crate::snapshot::SnapshotError> {
        Err(crate::snapshot::SnapshotError::NotCheckpointable)
    }
}

/// Default empty state for stateless extensions.
#[derive(Debug, Clone, Default)]
pub struct EmptyExtensionState;

impl ExtensionState for EmptyExtensionState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn snapshot_state(
        &self,
    ) -> Result<crate::snapshot::SnapshotSection, crate::snapshot::SnapshotError> {
        Ok(crate::snapshot::SnapshotSection::new(1, Vec::new()))
    }

    fn restore_state(
        &mut self,
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(), crate::snapshot::SnapshotError> {
        use crate::snapshot::SnapshotError;
        if schema_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: schema_version,
            });
        }
        if !bytes.is_empty() {
            return Err(SnapshotError::malformed(
                "stateless extension section must be empty",
            ));
        }
        Ok(())
    }
}

/// Decoded extension instruction passed to [`IsaExtension::execute`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionInstruction {
    /// Raw fetched bits (16-bit zero-extended in low half for `Len16`, full 32-bit for `Len32`).
    pub raw: u32,
    /// Fetched instruction length (`Len16` or `Len32`).
    pub length: InstructionLength,
    /// Index of the matched [`EncodingClaim`] within the extension's descriptor.
    pub claim_index: usize,
}

/// Outcome returned by a retired or in-progress extension instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtensionExecOutcome {
    /// Optional Hart-level side-effect flags (e.g., TLB/fast-cache invalidation, `XS` change).
    pub side_effects: CsrSideEffects,
    /// True when an `ElementResumable` or `FaultOnlyFirst` instruction committed a non-empty
    /// prefix of active elements `[vstart .. k)` (`k < evl`) and yields at `vstart = k` with
    /// `PC` unchanged and zero retirements (`StepOutcome::InstructionInProgress`).
    pub in_progress: bool,
}

/// Error returned by an extension instruction during execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionExecError {
    /// Architectural exception trap. For `IllegalInstruction`, `tval: None` uses the Hart's
    /// profile-specific `illegal_word_tval(raw)`.
    Trap {
        cause: ExceptionCause,
        tval: Option<u64>,
    },
    /// Precise element-level trap raised by an `ElementResumable` instruction after
    /// `[vstart .. i)` active elements committed. Preserves completed elements' RAM writes,
    /// surviving `ExtensionState` (e.g., updated `vstart = i`, completed destination elements),
    /// and optional `mstatus.VS = Dirty`.
    ResumableTrap {
        cause: ExceptionCause,
        tval: Option<u64>,
        vs_dirty: bool,
    },
    /// Deterministic simulator failure (e.g., budget overshoot, failed multi-chunk rollback,
    /// or backend/protocol error). Emits no guest trap or retirement record.
    SimulatorFailure(String),
    /// Unknown external completion on a physical access. Latches the Hart's sticky terminal
    /// quarantine, emits no guest trap or retirement record, and blocks subsequent grants.
    UnknownCompletion(String),
}

impl ExtensionExecError {
    /// Convenience constructor for an illegal-instruction trap using the profile-compliant `tval`.
    pub const fn illegal_instruction() -> Self {
        Self::Trap {
            cause: ExceptionCause::IllegalInstruction,
            tval: None,
        }
    }
}

/// One chunk in a multi-chunk physical store executed with snapshot/rollback protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionStoreChunk {
    /// Guest virtual address of this chunk.
    pub vaddr: u64,
    /// Access width (1, 2, 4, or 8 bytes; must be naturally aligned or handled per chunk).
    pub width: PhysicalWidth,
    /// Little-endian payload bytes (only the first `width.bytes()` bytes are used).
    pub bytes: [u8; 8],
}

/// Cache-block management/zeroing operation dispatched via [`ExtensionHost::execute_cache_block_op`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheBlockOp {
    Inval,
    Clean,
    Flush,
    Zero,
}

/// Hart-mediated execution context passed to [`IsaExtension::execute`].
///
/// Extensions never access host RAM pointers directly; every memory access traverses Sv39
/// translation, permission checks, `PhysicalDataAccess`, observation journaling, and
/// transaction-budget enforcement.
pub trait ExtensionHost {
    /// Architectural PC of the currently executing instruction.
    fn pc(&self) -> u64;
    /// Current privilege mode (always `Machine` inside Debug Mode program buffer).
    fn privilege(&self) -> PrivilegeMode;
    /// Active base [`IsaProfile`].
    fn isa(&self) -> IsaProfile;
    /// True when executing inside a Debug Mode program buffer.
    fn in_debug_program_buffer(&self) -> bool;
    /// True when base floating-point state is present and `mstatus.FS != Off`.
    fn fp_state_enabled(&self) -> bool;

    /// Reads GPR `x0..x31` (`x0` always returns `0`).
    fn read_gpr(&self, index: u8) -> u64;
    /// Writes GPR `x0..x31` (`x0` writes are ignored; non-zero writes are recorded for observation).
    fn write_gpr(&mut self, index: u8, value: u64);

    /// Reads raw 64-bit FPR `f0..f31` (including NaN-boxing upper bits).
    fn read_fpr(&self, index: u8) -> u64;
    /// Writes raw 64-bit FPR `f0..f31` and marks `mstatus.FS = Dirty` (updating `SD`).
    fn write_fpr(&mut self, index: u8, bits: u64);
    /// Reads current `fcsr` (`frm` in bits 7:5, `fflags` in bits 4:0).
    fn read_fcsr(&self) -> u32;
    /// Accrues exception flags (`fflags` bits 4:0) into `fcsr` and marks `mstatus.FS = Dirty`
    /// when `flags != 0` (also recording the `fflags` write for observation).
    fn accrue_fflags(&mut self, flags: u8);

    /// Executes a Hart-mediated cache-block operation (`Zicbom`/`Zicboz`) at `vaddr`,
    /// enforcing `menvcfg`/`senvcfg`, Sv39 permissions, and 64-byte block coherence.
    fn execute_cache_block_op(
        &mut self,
        op: CacheBlockOp,
        vaddr: u64,
    ) -> Result<(), ExtensionExecError>;

    /// Sets the next architectural PC (marks `branch_taken = true`). Checks `IALIGN` legality
    /// and rejects control transfers in Debug Mode program buffers.
    fn set_next_pc(&mut self, target: u64) -> Result<(), ExtensionExecError>;

    /// Borrows this extension's staged per-Hart architectural state.
    fn state(&self) -> &dyn ExtensionState;
    /// Mutably borrows this extension's staged per-Hart architectural state.
    fn state_mut(&mut self) -> &mut dyn ExtensionState;

    /// Translates `vaddr` and loads `width` bytes through the Hart's physical data port.
    fn load(&mut self, vaddr: u64, width: PhysicalWidth) -> Result<[u8; 8], ExtensionExecError>;

    /// Translates both bytes of an unaligned halfword (`vaddr` and `vaddr + 1`), verifies both
    /// lie in reversible RAM before issuing either read, and returns the little-endian `u16`.
    fn load_misaligned_halfword(&mut self, vaddr: u64) -> Result<u16, ExtensionExecError>;

    /// Loads a contiguous `1..=64`-byte resumable element at `vaddr` into `out` using at most
    /// two 4 KiB page translations, whole-span reversible-RAM preflight before any explicit
    /// data read, and coalesced naturally aligned `1/2/4/8`-byte bus chunks (`<= 11` chunks for
    /// legal RVV element lengths).
    ///
    /// Valid only for `ElementResumable` or `FaultOnlyFirst` encodings in guest mode.
    /// Returns `Ok(())` when `out.is_empty()` and latches `SimulatorFailure` for `out.len() > 64`
    /// or `AtomicInstruction` / Debug Mode callers.
    fn load_resumable_element(
        &mut self,
        vaddr: u64,
        out: &mut [u8],
    ) -> Result<(), ExtensionExecError>;

    /// Translates `vaddr` and stores `width` bytes through the Hart's physical data port.
    fn store(
        &mut self,
        vaddr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(), ExtensionExecError>;

    /// Stages a contiguous `1..=64`-byte resumable element store at `vaddr` from `bytes` using
    /// at most two 4 KiB page translations, whole-span reversible-RAM & `tohost`-exclusion
    /// preflight before any write, and coalesced naturally aligned `1/2/4/8`-byte chunks
    /// (`<= 11` chunks for legal RVV element lengths) committed via
    /// [`Self::commit_resumable_element`].
    ///
    /// Valid only for `ElementResumable` or `FaultOnlyFirst` encodings in guest mode.
    /// Returns `Ok(())` when `bytes.is_empty()` and latches `SimulatorFailure` for
    /// `bytes.len() > 64` or `AtomicInstruction` / Debug Mode callers.
    fn store_resumable_element(
        &mut self,
        vaddr: u64,
        bytes: &[u8],
    ) -> Result<(), ExtensionExecError>;

    /// Executes a multi-chunk store with snapshot-read + write + rollback-on-late-rejection
    /// semantics per ADR-0002 / ADR-0005 §2.2.2.
    ///
    /// - Translates every chunk first (preserving committed Sv39 PTE A/D updates if a later chunk
    ///   faults).
    /// - Snapshots original backing bytes before writing.
    /// - On late `TargetRejected`, restores prior chunks from snapshots; if restoration succeeds,
    ///   returns `StoreAccessFault` with zero explicit staged write observations; if restoration
    ///   fails, returns `SimulatorFailure`.
    /// - On any `UnknownCompletion` (including the first write), returns `UnknownCompletion`.
    fn store_multi_chunk(
        &mut self,
        chunks: &[ExtensionStoreChunk],
    ) -> Result<(), ExtensionExecError>;

    /// Commits the current completed active element of an `ElementResumable` or
    /// `FaultOnlyFirst` instruction: flushes any pending deferred element stores with
    /// per-element snapshot+rollback on reversible RAM, promotes this element's explicit
    /// architectural memory reads/writes into the Hart's current-turn observation journal,
    /// clears per-element rollback state, and resets the per-element budget counter so
    /// completed elements `[vstart .. i)` survive any later fault or `InstructionInProgress`
    /// yield.
    ///
    /// Rejects `AtomicInstruction` encodings or Debug Mode program-buffer execution with
    /// `SimulatorFailure`.
    fn commit_resumable_element(&mut self) -> Result<(), ExtensionExecError>;

    /// Consumes a Hart-latched memory/translation fault for `FaultOnlyFirst` at active element
    /// `i > 0` in guest mode (`debug_word.is_none()`), returning `None` when not
    /// `FaultOnlyFirst`, in Debug Mode, or when `UnknownCompletion` / `SimulatorFailure` is
    /// latched. On `Some((cause, tval))`, rolls back any uncommitted current-element stores
    /// and clears the latched trap so the handler can shorten `vl = i` and retire cleanly.
    fn take_latched_trap_for_fault_only_first(&mut self) -> Option<(ExceptionCause, u64)>;

    /// Returns the remaining bounded-route physical transactions in the current Hart turn
    /// (`Some(remaining)` on `CompositionRoute::Bounded`, `None` on `UnboundedNative`).
    fn remaining_turn_transactions(&self) -> Option<u64>;

    /// Worst-case physical transactions per single page-table walk for the Hart's active
    /// `MaxPagingMode` capability (`5` for `Sv39`, `6` for `Sv48`, `7` for `Sv57`).
    fn max_walk_transactions(&self) -> u64 {
        5
    }
}

/// Pluggable ISA and/or CSR extension trait (ADR-0005).
pub trait IsaExtension: Any + Send + Sync + fmt::Debug {
    /// Returns the immutable composition-time descriptor for this extension.
    fn descriptor(&self) -> &ExtensionDescriptor;

    /// Canonical summary of extension-specific capability flags (such as
    /// optional sub-extension toggles like `zvbb`/`zvfhmin` or `vlen`) that
    /// affect instruction legality or architectural behavior without
    /// necessarily altering descriptor counts (ADR-0006 §6.3.3).
    fn replay_capability_fingerprint(&self) -> String {
        String::new()
    }

    /// Creates fresh per-Hart architectural state (called at composition and on every reset).
    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(EmptyExtensionState)
    }

    /// Returns `true` when this ratified standard module supplies optional fast-path
    /// lowering via [`Self::lower_fast`] (ADR-0005 §2.4).
    ///
    /// Custom and unratified draft extensions are never admitted to the fast block cache
    /// even if they override this method.
    fn supports_fast_lowering(&self) -> bool {
        false
    }

    /// Optional Phase 2 fast-path lowering hook for ratified standard modules (ADR-0005 §2.4).
    ///
    /// Returns a closed [`FastLoweredOp`] validated by the Hart's block builder, or `None`
    /// to bail cleanly to single-step.
    fn lower_fast(&self, _instr: ExtensionInstruction) -> Option<FastLoweredOp> {
        None
    }

    /// Returns `true` when executing this instruction yields the remainder of
    /// the executing hart's SMP scheduling slice under `num_harts > 1` (ADR-0006 §3.4.2).
    fn yields_smp_slice(&self, _instr: ExtensionInstruction) -> bool {
        false
    }

    /// Executes one matched instruction inside the Hart's staged transition boundary.
    fn execute(
        &self,
        _instr: ExtensionInstruction,
        _host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        Err(ExtensionExecError::illegal_instruction())
    }

    /// Architectural CSR read dispatched after centralized privilege checks.
    ///
    /// Takes `&mut dyn ExtensionState` so read-side-effecting CSRs (or read-counting banks)
    /// can update state accurately on architectural Zicsr reads.
    fn read_csr(
        &self,
        _state: &mut dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        Err(CsrError::InvalidAddress(addr))
    }

    /// Non-mutating CSR inspection used by `CsrFile::read(&self, ...)` and `debug_read_csr(&self, ...)`.
    fn inspect_csr(
        &self,
        _state: &dyn ExtensionState,
        addr: u16,
        _ctx: CsrAccessContext,
    ) -> Result<u64, CsrError> {
        Err(CsrError::InvalidAddress(addr))
    }

    /// Architectural CSR write dispatched after centralized privilege and read-only checks.
    ///
    /// Returns the WARL-legalized `new_value` stored by the bank and any structured side effects,
    /// eliminating any post-write re-read.
    fn write_csr(
        &self,
        _state: &mut dyn ExtensionState,
        addr: u16,
        _value: u64,
        _ctx: CsrAccessContext,
    ) -> Result<CsrWriteOutcome, CsrError> {
        Err(CsrError::InvalidAddress(addr))
    }
}

/// Stable in-tree extension kind reconstructed by the checkpoint constructor
/// table (ADR-0007 §6.4).  Caller-defined extension types are never matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InTreeExtensionKind {
    Rvv { vlen: u32, features: RvvFeatures },
    Zawrs,
    Zba,
    Zbb,
    Zbs,
    Zcb,
    Zcmop,
    Zfa,
    Zfhmin,
    Zicbom,
    Zicond,
    Zimop,
}

impl InTreeExtensionKind {
    /// Identifies an installed concrete in-tree extension by type, rejecting
    /// caller-defined extensions even if they reuse an in-tree identifier.
    pub(crate) fn identify(ext: &dyn IsaExtension) -> Option<Self> {
        let any = ext as &dyn Any;
        if let Some(rvv) = any.downcast_ref::<rvv::RvvExtension>() {
            return Some(Self::Rvv {
                vlen: rvv.vlen(),
                features: rvv.features(),
            });
        }
        if any.downcast_ref::<zawrs::ZawrsExtension>().is_some() {
            return Some(Self::Zawrs);
        }
        if any.downcast_ref::<zba::ZbaExtension>().is_some() {
            return Some(Self::Zba);
        }
        if any.downcast_ref::<zbb::ZbbExtension>().is_some() {
            return Some(Self::Zbb);
        }
        if any.downcast_ref::<zbs::ZbsExtension>().is_some() {
            return Some(Self::Zbs);
        }
        if any.downcast_ref::<zcb::ZcbExtension>().is_some() {
            return Some(Self::Zcb);
        }
        if any.downcast_ref::<zcmop::ZcmopExtension>().is_some() {
            return Some(Self::Zcmop);
        }
        if any.downcast_ref::<zfa::ZfaExtension>().is_some() {
            return Some(Self::Zfa);
        }
        if any.downcast_ref::<zfhmin::ZfhminExtension>().is_some() {
            return Some(Self::Zfhmin);
        }
        if any.downcast_ref::<zicbom::ZicbomExtension>().is_some() {
            return Some(Self::Zicbom);
        }
        if any.downcast_ref::<zicond::ZicondExtension>().is_some() {
            return Some(Self::Zicond);
        }
        if any.downcast_ref::<zimop::ZimopExtension>().is_some() {
            return Some(Self::Zimop);
        }
        None
    }

    /// Stable in-tree name and version key.
    pub(crate) const fn id(&self) -> (&'static str, &'static str) {
        match self {
            Self::Rvv { .. } => ("rvv", "1.0"),
            Self::Zawrs => ("zawrs", "1.0"),
            Self::Zba => ("zba", "1.0"),
            Self::Zbb => ("zbb", "1.0"),
            Self::Zbs => ("zbs", "1.0"),
            Self::Zcb => ("zcb", "1.0"),
            Self::Zcmop => ("zcmop", "1.0"),
            Self::Zfa => ("zfa", "1.0"),
            Self::Zfhmin => ("zfhmin", "1.0"),
            Self::Zicbom => ("zicbom-zicboz", "1.0"),
            Self::Zicond => ("zicond", "1.0"),
            Self::Zimop => ("zimop", "1.0"),
        }
    }

    /// Capability fingerprint recorded in the effective-configuration record.
    pub(crate) fn fingerprint(&self) -> String {
        match self {
            Self::Rvv { vlen, features } => format!(
                "vlen={},zvbb={},zvfhmin={}",
                vlen, features.zvbb, features.zvfhmin
            ),
            _ => String::new(),
        }
    }

    /// Reconstructs this canonical in-tree extension.
    pub(crate) fn instantiate(&self) -> Result<Arc<dyn IsaExtension>, String> {
        let ext: Arc<dyn IsaExtension> = match *self {
            Self::Rvv { vlen, features } => Arc::new(
                rvv::RvvExtension::new_with_features(vlen, features)
                    .map_err(|error| error.to_string())?,
            ),
            Self::Zawrs => zawrs_extension(),
            Self::Zba => zba_extension(),
            Self::Zbb => zbb_extension(),
            Self::Zbs => zbs_extension(),
            Self::Zcb => zcb_extension(),
            Self::Zcmop => zcmop_extension(),
            Self::Zfa => zfa_extension(),
            Self::Zfhmin => zfhmin_extension(),
            Self::Zicbom => zicbom_extension(),
            Self::Zicond => zicond_extension(),
            Self::Zimop => zimop_extension(),
        };
        Ok(ext)
    }

    /// Parses an in-tree id and capability fingerprint from the configuration
    /// record, returning an error for unknown IDs or malformed fingerprints.
    pub(crate) fn from_record(
        name: &str,
        version: &str,
        fingerprint: &str,
    ) -> Result<Self, String> {
        let kind = match (name, version) {
            ("rvv", "1.0") => {
                let mut vlen = None;
                let mut zvbb = None;
                let mut zvfhmin = None;
                for part in fingerprint.split(',') {
                    let (key, value) = part
                        .split_once('=')
                        .ok_or_else(|| format!("malformed RVV fingerprint `{fingerprint}`"))?;
                    match key {
                        "vlen" => {
                            vlen = Some(
                                value
                                    .parse::<u32>()
                                    .map_err(|_| format!("invalid RVV VLEN `{value}`"))?,
                            );
                        }
                        "zvbb" => {
                            zvbb = Some(
                                value
                                    .parse::<bool>()
                                    .map_err(|_| format!("invalid RVV zvbb `{value}`"))?,
                            );
                        }
                        "zvfhmin" => {
                            zvfhmin = Some(
                                value
                                    .parse::<bool>()
                                    .map_err(|_| format!("invalid RVV zvfhmin `{value}`"))?,
                            );
                        }
                        _ => return Err(format!("unknown RVV fingerprint key `{key}`")),
                    }
                }
                let vlen = vlen.ok_or_else(|| "RVV fingerprint missing vlen".to_string())?;
                let features = RvvFeatures {
                    zvbb: zvbb.ok_or_else(|| "RVV fingerprint missing zvbb".to_string())?,
                    zvfhmin: zvfhmin
                        .ok_or_else(|| "RVV fingerprint missing zvfhmin".to_string())?,
                };
                Self::Rvv { vlen, features }
            }
            (_, "1.0") if name == "zawrs" => Self::Zawrs,
            (_, "1.0") if name == "zba" => Self::Zba,
            (_, "1.0") if name == "zbb" => Self::Zbb,
            (_, "1.0") if name == "zbs" => Self::Zbs,
            (_, "1.0") if name == "zcb" => Self::Zcb,
            (_, "1.0") if name == "zcmop" => Self::Zcmop,
            (_, "1.0") if name == "zfa" => Self::Zfa,
            (_, "1.0") if name == "zfhmin" => Self::Zfhmin,
            (_, "1.0") if name == "zicbom-zicboz" => Self::Zicbom,
            (_, "1.0") if name == "zicond" => Self::Zicond,
            (_, "1.0") if name == "zimop" => Self::Zimop,
            _ => return Err(format!("unknown in-tree extension `{name}@{version}`")),
        };
        if kind.fingerprint() != fingerprint {
            return Err(format!(
                "extension `{name}@{version}` capability fingerprint `{fingerprint}` is invalid"
            ));
        }
        Ok(kind)
    }
}

/// Deterministic composition-time validation error (ADR-0005 §2.1.4–2.1.6).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ExtensionConfigError {
    #[error("extension identifier must have non-empty name and version")]
    InvalidIdentifier,
    #[error("duplicate extension identifier `{0}`")]
    DuplicateExtensionId(String),
    #[error("extension `{ext}` claim #{claim_index} has bits set in match_bits ({match_bits:#010x}) outside mask ({mask:#010x})")]
    InvalidMaskMatch {
        ext: String,
        claim_index: usize,
        mask: u32,
        match_bits: u32,
    },
    #[error("extension `{ext}` claim #{claim_index} has invalid {length:?} prefix for mask={mask:#010x} match={match_bits:#010x}")]
    InvalidLengthPrefix {
        ext: String,
        claim_index: usize,
        length: InstructionLength,
        mask: u32,
        match_bits: u32,
    },
    #[error("extension `{ext}` claim #{claim_index} claims a 16-bit encoding on IALIGN=32 profile `{profile}`")]
    CompressedOnIalign32 {
        ext: String,
        claim_index: usize,
        profile: &'static str,
    },
    #[error("custom extension `{ext}` claim #{claim_index} cannot claim 16-bit encodings on RV64")]
    CustomCompressedNotAllowed { ext: String, claim_index: usize },
    #[error("custom extension `{ext}` claim #{claim_index} falls outside RV64 custom-0..3 major opcodes (example opcode {example_opcode:#04x})")]
    CustomOpcodeOutOfSpace {
        ext: String,
        claim_index: usize,
        example_opcode: u8,
    },
    #[error("extension `{ext}` CSR range {start:#05x}..={end:#05x} is invalid")]
    InvalidCsrRange { ext: String, start: u16, end: u16 },
    #[error("extension `{ext}` claims CSR {addr:#05x} which is outside its permitted CSR space ({reason})")]
    CsrOutOfSpace {
        ext: String,
        addr: u16,
        reason: &'static str,
    },
    #[error("extension `{ext}` declares invalid misa bit {bit}")]
    InvalidMisaBit { ext: String, bit: u8 },
    #[error("draft extension `{ext}` cannot declare a standard misa bit ({bit})")]
    DraftMisaBitNotAllowed { ext: String, bit: u8 },
    #[error("standard/draft extension `{ext}` must cite non-empty spec_name and spec_version")]
    MissingSpecCitation { ext: String },
    #[error("standard/draft extension `{ext}` claim #{claim_index} cannot claim custom opcode space (example opcode {example_opcode:#04x})")]
    StandardOpcodeInCustomSpace {
        ext: String,
        claim_index: usize,
        example_opcode: u8,
    },
    #[error("extension `{ext}` claim #{claim_index} collides with base profile `{profile}` encoding (example {example_word:#010x})")]
    BaseEncodingCollision {
        ext: String,
        claim_index: usize,
        profile: &'static str,
        example_word: u32,
    },
    #[error(
        "extension `{ext}` claims CSR {addr:#05x} already occupied by base profile `{profile}`"
    )]
    BaseCsrCollision {
        ext: String,
        addr: u16,
        profile: &'static str,
    },
    #[error("encoding conflict between `{ext_a}` (claim #{claim_a}) and `{ext_b}` (claim #{claim_b}) (example {example_word:#010x})")]
    EncodingConflict {
        ext_a: String,
        claim_a: usize,
        ext_b: String,
        claim_b: usize,
        example_word: u32,
    },
    #[error("CSR conflict at {addr:#05x} between `{ext_a}` and `{ext_b}`")]
    CsrConflict {
        ext_a: String,
        ext_b: String,
        addr: u16,
    },
    #[error("extension `{ext}` declares unauthorized standard misa bit {bit}")]
    UnauthorizedMisaBit { ext: String, bit: u8 },
    #[error("duplicate standard misa bit {bit} claimed by `{first}` and `{second}`")]
    DuplicateMisaBit {
        first: String,
        second: String,
        bit: u8,
    },
    #[error("extension `{ext}` requires ratified StandardOrDraft class to claim ContextStatusClass::VectorVs")]
    VectorVsRequiresRatifiedStandard { ext: String },
    #[error(
        "multiple ContextStatusClass::VectorVs extensions registered (`{first}` and `{second}`)"
    )]
    DuplicateVectorVsExtension { first: String, second: String },
    #[error("extension `{ext}` claim #{claim_index} declares unsupported execution atomicity {atomicity:?} (Phase 3 RVV only)")]
    UnsupportedExecutionAtomicity {
        ext: String,
        claim_index: usize,
        atomicity: ExecutionAtomicity,
    },
    #[error("extension `{ext}` worst-case transaction total ({total:?}) exceeds bounded limit {limit} for profile `{profile}`")]
    TransactionBudgetExceeded {
        ext: String,
        profile: &'static str,
        total: Option<u64>,
        limit: u64,
    },
    #[error(
        "RVV extension `{ext}` has invalid VLEN {vlen} (must be a power of two in 128..=65536)"
    )]
    InvalidVlen { ext: String, vlen: u32 },
}

/// Resolved match in the decode overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MatchedExtension {
    pub ext_index: usize,
    pub claim_index: usize,
    pub claim: EncodingClaim,
}

/// Immutable, validated set of pluggable ISA/CSR extensions composed for one [`IsaProfile`].
#[derive(Debug, Clone)]
pub struct ExtensionRegistry {
    isa: IsaProfile,
    route: CompositionRoute,
    /// Number of leading `extensions` entries originating from `isa.builtin_extensions()`.
    builtin_count: usize,
    extensions: Vec<Arc<dyn IsaExtension>>,
    /// Direct 12-bit CSR address -> extension index lookup table (`None` = unmapped).
    csr_map: Box<[Option<u16>; 4096]>,
    /// Precomputed 16-bit claims: `(ext_index, claim_index, claim)`.
    claims_16: Vec<(usize, usize, EncodingClaim)>,
    /// Precomputed 32-bit claims indexed by fixed opcode (`mask & 0x7F == 0x7F`, `opcode != 0x57`):
    /// `(ext_index, claim_index, claim)`.
    claims_32_by_opcode: Box<[Vec<(usize, usize, EncodingClaim)>; 128]>,
    /// Precomputed `OP-V` (`opcode == 0x57`) 32-bit claims indexed by `funct3` (`mask & 0x7000 == 0x7000`).
    claims_32_opv_by_funct3: Box<[Vec<(usize, usize, EncodingClaim)>; 8]>,
    /// Fallback 32-bit claims whose mask does not fix bits `0..7` (or `funct3` for `opcode == 0x57`).
    claims_32_fallback: Vec<(usize, usize, EncodingClaim)>,
    /// True if at least one `ExtensionClass::Custom` extension is registered (`misa.X == 1`).
    has_custom: bool,
    /// Additional ratified standard `misa` bits declared by `StandardOrDraft` extensions.
    extra_misa_bits: u64,
    /// True if at least one extension tracks `mstatus.XS`.
    has_xs_extensions: bool,
    /// Index of the sole `ContextStatusClass::VectorVs` extension, if registered.
    vector_vs_ext_index: Option<usize>,
    /// True if at least one ratified standard extension opted into Phase 2 fast-path lowering.
    has_fast_lowering: bool,
    /// True if at least one registered extension declares `ElementResumable` or `FaultOnlyFirst`.
    has_resumable_claims: bool,
    /// True when the `H` Hypervisor extension is enabled for this composition.
    hypervisor: bool,
}

impl ExtensionRegistry {
    /// Builds and validates an [`ExtensionRegistry`] for `isa` and `route` under
    /// `isa.default_max_paging_mode()`, prepending any built-in recipe modules for `isa`
    /// so an empty caller list retains recipe defaults.
    pub fn build(
        isa: IsaProfile,
        route: CompositionRoute,
        caller_extensions: Vec<Arc<dyn IsaExtension>>,
    ) -> Result<Self, ExtensionConfigError> {
        Self::build_with_paging(isa, isa.default_max_paging_mode(), route, caller_extensions)
    }

    /// Builds and validates an [`ExtensionRegistry`] for `(isa, max_paging, route)`.
    pub fn build_with_paging(
        isa: IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        route: CompositionRoute,
        caller_extensions: Vec<Arc<dyn IsaExtension>>,
    ) -> Result<Self, ExtensionConfigError> {
        Self::build_with_capabilities(
            isa,
            max_paging,
            isa.default_svinval(),
            route,
            caller_extensions,
        )
    }

    /// Builds and validates an [`ExtensionRegistry`] for `(isa, max_paging, svinval, route)`.
    pub fn build_with_capabilities(
        isa: IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        svinval: bool,
        route: CompositionRoute,
        caller_extensions: Vec<Arc<dyn IsaExtension>>,
    ) -> Result<Self, ExtensionConfigError> {
        Self::build_with_privileged_capabilities(
            isa,
            max_paging,
            svinval,
            isa.default_ssstateen(),
            isa.default_sscofpmf(),
            route,
            caller_extensions,
        )
    }

    /// Builds and validates an [`ExtensionRegistry`] for
    /// `(isa, max_paging, svinval, ssstateen, sscofpmf, route)`.
    pub fn build_with_privileged_capabilities(
        isa: IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        svinval: bool,
        ssstateen: bool,
        sscofpmf: bool,
        route: CompositionRoute,
        caller_extensions: Vec<Arc<dyn IsaExtension>>,
    ) -> Result<Self, ExtensionConfigError> {
        Self::build_with_all_capabilities(
            isa,
            max_paging,
            svinval,
            ssstateen,
            sscofpmf,
            isa.default_hypervisor(),
            route,
            caller_extensions,
        )
    }

    /// Builds and validates an [`ExtensionRegistry`] for
    /// `(isa, max_paging, svinval, ssstateen, sscofpmf, hypervisor, route)`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_with_all_capabilities(
        isa: IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        svinval: bool,
        ssstateen: bool,
        sscofpmf: bool,
        hypervisor: bool,
        route: CompositionRoute,
        caller_extensions: Vec<Arc<dyn IsaExtension>>,
    ) -> Result<Self, ExtensionConfigError> {
        let mut extensions = isa.builtin_extensions();
        // When an ISA profile bundles a built-in RVV module (`Rva23U64`), only a
        // concrete ratified `RvvExtension` (verified via unforgeable `Any` downcast)
        // that preserves all mandatory RVA23 vector sub-extensions (`Zvbb` + `Zvfhmin`,
        // e.g. `--vlen 256`) replaces the default built-in `rvv@1.0`.
        let is_ratified_rva23_rvv = |ext: &Arc<dyn IsaExtension>| {
            (ext.as_ref() as &dyn Any)
                .downcast_ref::<rvv::RvvExtension>()
                .is_some_and(|rvv| rvv.features() == RvvFeatures::RVA23)
        };
        if isa.has_rva23_vector() && caller_extensions.iter().any(is_ratified_rva23_rvv) {
            extensions.retain(|ext| !is_ratified_rva23_rvv(ext));
        }
        let builtin_count = extensions.len();
        extensions.extend(caller_extensions);
        oracle::validate_extensions_with_all_capabilities(
            isa,
            max_paging,
            svinval,
            ssstateen,
            sscofpmf,
            hypervisor,
            route,
            &extensions,
        )?;

        let mut csr_map = Box::new([None; 4096]);
        let mut claims_16 = Vec::new();
        let mut claims_32_by_opcode: Box<[Vec<(usize, usize, EncodingClaim)>; 128]> =
            Box::new(std::array::from_fn(|_| Vec::new()));
        let mut claims_32_opv_by_funct3: Box<[Vec<(usize, usize, EncodingClaim)>; 8]> =
            Box::new(std::array::from_fn(|_| Vec::new()));
        let mut claims_32_fallback = Vec::new();
        let mut has_custom = false;
        let mut extra_misa_bits = 0u64;
        let mut has_xs_extensions = false;
        let mut vector_vs_ext_index = None;
        let mut has_fast_lowering = false;
        let mut has_resumable_claims = false;

        for (ext_idx, ext) in extensions.iter().enumerate() {
            let desc = ext.descriptor();
            match &desc.class {
                ExtensionClass::Custom => has_custom = true,
                ExtensionClass::StandardOrDraft {
                    misa_bit: Some(bit),
                    ..
                } => {
                    extra_misa_bits |= 1u64 << (*bit as u32);
                }
                ExtensionClass::StandardOrDraft { misa_bit: None, .. } => {}
            }
            if desc.tracks_xs() {
                has_xs_extensions = true;
            }
            if desc.tracks_vs() {
                vector_vs_ext_index = Some(ext_idx);
            }
            if desc.is_ratified_standard() && ext.supports_fast_lowering() {
                has_fast_lowering = true;
            }
            for (claim_idx, &claim) in desc.encodings.iter().enumerate() {
                if matches!(
                    claim.atomicity,
                    ExecutionAtomicity::ElementResumable | ExecutionAtomicity::FaultOnlyFirst
                ) {
                    has_resumable_claims = true;
                }
                match claim.length {
                    InstructionLength::Len16 => claims_16.push((ext_idx, claim_idx, claim)),
                    InstructionLength::Len32 => {
                        if (claim.mask & 0x7F) == 0x7F {
                            let opcode = (claim.match_bits & 0x7F) as usize;
                            if opcode == 0x57 {
                                if (claim.mask & 0x7000) == 0x7000 {
                                    let funct3 = ((claim.match_bits >> 12) & 0x7) as usize;
                                    claims_32_opv_by_funct3[funct3]
                                        .push((ext_idx, claim_idx, claim));
                                } else {
                                    claims_32_fallback.push((ext_idx, claim_idx, claim));
                                }
                            } else {
                                claims_32_by_opcode[opcode].push((ext_idx, claim_idx, claim));
                            }
                        } else {
                            claims_32_fallback.push((ext_idx, claim_idx, claim));
                        }
                    }
                }
            }
            for range in &desc.csrs {
                for addr in range.iter() {
                    csr_map[addr as usize] = Some(ext_idx as u16);
                }
            }
        }

        Ok(Self {
            isa,
            route,
            builtin_count,
            extensions,
            csr_map,
            claims_16,
            claims_32_by_opcode,
            claims_32_opv_by_funct3,
            claims_32_fallback,
            has_custom,
            extra_misa_bits,
            has_xs_extensions,
            vector_vs_ext_index,
            has_fast_lowering,
            has_resumable_claims,
            hypervisor,
        })
    }

    /// Base [`IsaProfile`] this registry was validated against.
    pub const fn isa(&self) -> IsaProfile {
        self.isa
    }

    /// Composition route policy used to validate transaction budgets.
    pub const fn route(&self) -> CompositionRoute {
        self.route
    }

    /// True if no extensions are registered.
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// Number of registered extensions.
    pub fn len(&self) -> usize {
        self.extensions.len()
    }

    /// Registered extension slice (built-in profile recipe modules followed by caller additions).
    pub fn extensions(&self) -> &[Arc<dyn IsaExtension>] {
        &self.extensions
    }

    /// Caller-supplied extension slice (excluding built-in recipe modules for `self.isa()`).
    pub fn caller_extensions(&self) -> &[Arc<dyn IsaExtension>] {
        &self.extensions[self.builtin_count..]
    }

    /// Number of leading entries originating from `isa.builtin_extensions()`.
    pub(crate) fn builtin_count(&self) -> usize {
        self.builtin_count
    }

    /// True if at least one ratified standard extension in this registry opted into Phase 2
    /// fast-path lowering.
    #[inline]
    pub const fn has_fast_lowering(&self) -> bool {
        self.has_fast_lowering
    }

    /// True if at least one registered extension declares `ElementResumable` or
    /// `FaultOnlyFirst` encodings (ADR-0004 2026-12-10 amendment).
    #[inline]
    pub const fn has_resumable_claims(&self) -> bool {
        self.has_resumable_claims
    }

    /// Attempts Hart-validated Phase 2 fast-path lowering for a pre-matched extension instruction
    /// (ADR-0005 §2.4).
    ///
    /// Returns `None` immediately when no ratified module opted into fast lowering, or when
    /// the matched module is custom/draft, non-atomic, non-`RegisterCsrData`, tracks `XS`/`VS`
    /// context status, or returns out-of-range register indices.
    #[inline]
    pub(crate) fn lower_fast_matched(
        &self,
        matched: MatchedExtension,
        raw: u32,
    ) -> Option<FastLoweredOp> {
        if !self.has_fast_lowering {
            return None;
        }
        if matched.claim.atomicity != ExecutionAtomicity::AtomicInstruction
            || matched.claim.kind != InstructionKind::RegisterCsrData
        {
            return None;
        }
        let ext = &self.extensions[matched.ext_index];
        let desc = ext.descriptor();
        if !desc.is_ratified_standard()
            || !ext.supports_fast_lowering()
            || desc.tracks_xs()
            || desc.tracks_vs()
        {
            return None;
        }
        let lowered = ext.lower_fast(ExtensionInstruction {
            raw,
            length: matched.claim.length,
            claim_index: matched.claim_index,
        })?;
        lowered.registers_valid().then_some(lowered)
    }

    /// Attempts Hart-validated Phase 2 fast-path lowering for an unclaimed raw instruction
    /// encoding (ADR-0005 §2.4).
    #[inline]
    pub(crate) fn lower_fast(&self, raw: u32, length_bytes: u8) -> Option<FastLoweredOp> {
        if !self.has_fast_lowering {
            return None;
        }
        let matched = self.lookup_instruction(raw, length_bytes)?;
        self.lower_fast_matched(matched, raw)
    }

    /// Returns `true` when a pre-matched extension instruction yields the
    /// remainder of the executing hart's SMP slice under `num_harts > 1`.
    #[inline]
    pub(crate) fn yields_smp_slice_matched(&self, matched: MatchedExtension, raw: u32) -> bool {
        self.extensions[matched.ext_index].yields_smp_slice(ExtensionInstruction {
            raw,
            length: matched.claim.length,
            claim_index: matched.claim_index,
        })
    }

    /// Returns `true` when an extension instruction matching `(raw, length_bytes)`
    /// yields the remainder of the executing hart's SMP slice under `num_harts > 1`.
    #[inline]
    pub(crate) fn yields_smp_slice(&self, raw: u32, length_bytes: u8) -> bool {
        let Some(matched) = self.lookup_instruction(raw, length_bytes) else {
            return false;
        };
        self.yields_smp_slice_matched(matched, raw)
    }

    /// Returns `true` when a pre-matched extension instruction is eligible for in-batch
    /// authoritative execution via `FastOpKind::ExtCall` (ADR-0005 §2.4.5).
    ///
    /// Admits only ratified standard (`!Custom`, `ratified == true`), `AtomicInstruction`,
    /// `RegisterCsrData`, non-memory claims.
    #[inline]
    pub(crate) fn can_admit_ext_call(&self, matched: MatchedExtension) -> bool {
        if matched.claim.atomicity != ExecutionAtomicity::AtomicInstruction
            || matched.claim.kind != InstructionKind::RegisterCsrData
            || matched.claim.may_access_memory
        {
            return false;
        }
        self.extensions[matched.ext_index]
            .descriptor()
            .is_ratified_standard()
    }

    /// True when `H` (Hypervisor 1.0) is enabled in this registry's metadata.
    pub const fn hypervisor(&self) -> bool {
        self.hypervisor
    }

    /// Returns a cloned registry with updated `hypervisor` capability metadata.
    pub(crate) fn with_hypervisor_enabled(&self, enabled: bool) -> Self {
        let mut cloned = self.clone();
        cloned.hypervisor = enabled;
        cloned
    }

    /// Composed `misa` value for this profile + extension set (ADR-0005 §2.1.7).
    pub fn composed_misa(&self) -> u64 {
        let mut misa = self.isa.misa_value() | self.extra_misa_bits;
        if self.has_custom {
            misa |= crate::csr::MISA_X_BIT;
        }
        if self.hypervisor {
            misa |= crate::csr::MISA_H_BIT;
        } else {
            misa &= !crate::csr::MISA_H_BIT;
        }
        misa
    }

    /// True when at least one `ExtensionClass::Custom` extension is registered (`misa.X == 1`).
    pub const fn has_custom_extensions(&self) -> bool {
        self.has_custom
    }

    /// True when at least one registered extension participates in `mstatus.XS`.
    pub const fn has_xs_extensions(&self) -> bool {
        self.has_xs_extensions
    }

    /// True when a ratified `ContextStatusClass::VectorVs` extension is registered.
    pub const fn has_vector_vs(&self) -> bool {
        self.vector_vs_ext_index.is_some()
    }

    /// Extension index of the registered `VectorVs` module, if any.
    pub const fn vector_vs_ext_index(&self) -> Option<usize> {
        self.vector_vs_ext_index
    }

    /// Allocates fresh per-Hart extension states for all registered extensions.
    pub(crate) fn init_states(&self) -> Vec<Box<dyn ExtensionState>> {
        self.extensions.iter().map(|ext| ext.init_state()).collect()
    }

    /// Looks up the owning extension index for a 12-bit CSR address.
    #[inline]
    pub(crate) fn lookup_csr_owner(&self, addr: u16) -> Option<usize> {
        if addr > 0xFFF {
            return None;
        }
        self.csr_map[addr as usize].map(usize::from)
    }

    /// Looks up an instruction in the decode overlay (called only when the raw bits are not
    /// claimed as an enabled base-profile instruction).
    #[inline]
    pub(crate) fn lookup_instruction(
        &self,
        raw: u32,
        length_bytes: u8,
    ) -> Option<MatchedExtension> {
        if length_bytes == 2 {
            for &(ext_index, claim_index, claim) in &self.claims_16 {
                if claim.matches(raw) {
                    return Some(MatchedExtension {
                        ext_index,
                        claim_index,
                        claim,
                    });
                }
            }
            return None;
        }
        let opcode = (raw & 0x7F) as usize;
        let primary = if opcode == 0x57 {
            &self.claims_32_opv_by_funct3[((raw >> 12) & 0x7) as usize]
        } else {
            &self.claims_32_by_opcode[opcode]
        };
        for &(ext_index, claim_index, claim) in primary {
            if claim.matches(raw) {
                return Some(MatchedExtension {
                    ext_index,
                    claim_index,
                    claim,
                });
            }
        }
        if !self.claims_32_fallback.is_empty() {
            for &(ext_index, claim_index, claim) in &self.claims_32_fallback {
                if claim.matches(raw) {
                    return Some(MatchedExtension {
                        ext_index,
                        claim_index,
                        claim,
                    });
                }
            }
        }
        None
    }
}

#[cfg(test)]
#[path = "fast_fallback_tests.rs"]
mod fast_fallback_tests;
#[cfg(test)]
#[path = "phase2_fast_lowering_tests.rs"]
mod phase2_fast_lowering_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
