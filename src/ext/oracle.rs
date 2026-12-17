//! Authoritative per-profile base-occupied encoding/CSR oracle and composition-time validation
//! (ADR-0005 §2.1.4–2.1.6).

use super::{
    CompositionRoute, ContextStatusClass, EncodingClaim, ExecutionAtomicity, ExtensionClass,
    ExtensionConfigError, InstructionLength, IsaExtension,
};
use crate::blocking::{
    MAX_GUEST_TRANSACTIONS_PER_TURN, RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN,
    RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN,
};
use crate::isa::{IsaProfile, MaxPagingMode};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Designated RV64 32-bit custom major opcodes (Unprivileged Spec).
const CUSTOM_OPCODES: [u8; 4] = [0x0B, 0x2B, 0x5B, 0x7B];

/// Worst-case instruction fetch transactions per turn for `(isa, max_paging)` (ADR-0004 / ADR-0005).
pub fn worst_case_fetch_transactions_for_paging(isa: IsaProfile, max_paging: MaxPagingMode) -> u64 {
    worst_case_fetch_transactions_for_paging_and_hypervisor(
        isa,
        max_paging,
        isa.default_hypervisor(),
    )
}

/// Worst-case instruction fetch transactions per turn for `(isa, max_paging, hypervisor)`.
pub fn worst_case_fetch_transactions_for_paging_and_hypervisor(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    hypervisor: bool,
) -> u64 {
    let per_walk_plus_fetch = max_paging.max_walk_transactions_for_hypervisor(hypervisor) + 1;
    if isa.allows_compressed() {
        2 * per_walk_plus_fetch
    } else {
        per_walk_plus_fetch
    }
}

/// Worst-case instruction fetch transactions per turn for `isa` under `Sv39` (ADR-0005 §2.1.6).
///
/// - `IALIGN = 16` (`rv64imac`, `rv64imafdc`, `rva23-scalar`): 2 straddling parcels × 6 tx = 12.
/// - `IALIGN = 32` (`rv64ima`, `rv64imafd`): 1 aligned word × 6 tx = 6.
pub fn worst_case_fetch_transactions(isa: IsaProfile) -> u64 {
    worst_case_fetch_transactions_for_paging(isa, MaxPagingMode::Sv39)
}

/// Bounded per-turn guest physical-transaction limit for `isa` under `Sv39` (ADR-0004 / ADR-0005 §2.1.6).
pub fn bounded_turn_transaction_limit(isa: IsaProfile) -> u64 {
    bounded_turn_transaction_limit_with_resumable(isa, false)
}

/// Bounded per-turn guest physical-transaction limit for `(isa, max_paging)`.
pub fn bounded_turn_transaction_limit_for_paging(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
) -> u64 {
    bounded_turn_transaction_limit_with_resumable_and_paging(isa, max_paging, false)
}

/// Bounded per-turn guest physical-transaction limit for a composed `(isa, extensions)` pair
/// under `Sv39` (ADR-0004 2026-12-10 amendment).
pub fn bounded_turn_transaction_limit_for_composition(
    isa: IsaProfile,
    extensions: Option<&super::ExtensionRegistry>,
) -> u64 {
    bounded_turn_transaction_limit_for_composition_with_paging(isa, MaxPagingMode::Sv39, extensions)
}

/// Bounded per-turn guest physical-transaction limit for `(isa, max_paging, extensions)`
/// (ADR-0004 2026-12-13 amendment).
pub fn bounded_turn_transaction_limit_for_composition_with_paging(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    extensions: Option<&super::ExtensionRegistry>,
) -> u64 {
    let hypervisor = extensions.map_or_else(
        || isa.default_hypervisor(),
        super::ExtensionRegistry::hypervisor,
    );
    bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor(
        isa, max_paging, hypervisor, extensions,
    )
}

/// Bounded per-turn guest physical-transaction limit for
/// `(isa, max_paging, hypervisor, extensions)` (ADR-0004 two-stage H-extension amendment).
pub fn bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    hypervisor: bool,
    extensions: Option<&super::ExtensionRegistry>,
) -> u64 {
    let has_resumable = extensions.is_some_and(super::ExtensionRegistry::has_resumable_claims);
    bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
        isa,
        max_paging,
        hypervisor,
        has_resumable,
    )
}

/// Bounded per-turn guest physical-transaction limit given `isa` and whether an
/// `ElementResumable`/`FaultOnlyFirst` claim is active (under `Sv39`).
pub fn bounded_turn_transaction_limit_with_resumable(isa: IsaProfile, has_resumable: bool) -> u64 {
    bounded_turn_transaction_limit_with_resumable_and_paging(
        isa,
        MaxPagingMode::Sv39,
        has_resumable,
    )
}

/// Bounded per-turn guest physical-transaction limit given `(isa, max_paging, has_resumable)`
/// per ADR-0004 2026-12-13 amendment.
pub fn bounded_turn_transaction_limit_with_resumable_and_paging(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    has_resumable: bool,
) -> u64 {
    bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
        isa,
        max_paging,
        isa.default_hypervisor(),
        has_resumable,
    )
}

/// Bounded per-turn guest physical-transaction limit given
/// `(isa, max_paging, hypervisor, has_resumable)` per ADR-0004.
pub fn bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    hypervisor: bool,
    has_resumable: bool,
) -> u64 {
    let w = max_paging.max_walk_transactions_for_hypervisor(hypervisor);
    if has_resumable || isa.has_rva23_vector() {
        if !hypervisor && max_paging == MaxPagingMode::Sv39 {
            debug_assert_eq!(4 * 5 + 34, RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN);
        }
        4 * w + 34
    } else if isa.has_rva23_scalar() {
        if !hypervisor && max_paging == MaxPagingMode::Sv39 {
            debug_assert_eq!(4 * 5 + 13, RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN);
        }
        4 * w + 13
    } else {
        if !hypervisor && max_paging == MaxPagingMode::Sv39 {
            debug_assert_eq!(3 * (5 + 1), MAX_GUEST_TRANSACTIONS_PER_TURN);
        }
        3 * (w + 1)
    }
}

/// Returns true iff `addr` lies in the RISC-V Privileged Spec §2.1 designated custom CSR ranges.
pub const fn is_custom_csr_address(addr: u16) -> bool {
    matches!(
        addr,
        // U-mode R/W
        0x800..=0x8FF
        // U-mode RO
        | 0xCC0..=0xCFF
        // S-mode R/W
        | 0x5C0..=0x5FF
        | 0x9C0..=0x9FF
        // S-mode RO
        | 0xDC0..=0xDFF
        // M-mode R/W
        | 0x7C0..=0x7FF
        | 0xBC0..=0xBFF
        // M-mode RO
        | 0xFC0..=0xFFF
    )
}

/// Returns true iff `addr` is occupied by the selected base `IsaProfile` (or exclusively owned
/// by the Debug Module `0x7B0..=0x7BF`).
pub fn is_base_csr_occupied(isa: IsaProfile, addr: u16) -> bool {
    is_base_csr_occupied_with_capabilities(
        isa,
        isa.default_ssstateen(),
        isa.default_sscofpmf(),
        addr,
    )
}

/// Returns true iff `addr` is occupied by `(isa, ssstateen, sscofpmf)` (or exclusively owned
/// by the Debug Module `0x7B0..=0x7BF`).
pub fn is_base_csr_occupied_with_capabilities(
    isa: IsaProfile,
    ssstateen: bool,
    sscofpmf: bool,
    addr: u16,
) -> bool {
    is_base_csr_occupied_with_all_capabilities(
        isa,
        ssstateen,
        sscofpmf,
        isa.default_hypervisor(),
        addr,
    )
}

/// Returns true iff `addr` is occupied by `(isa, ssstateen, sscofpmf, hypervisor)` (or
/// exclusively owned by the Debug Module `0x7B0..=0x7BF`).
pub fn is_base_csr_occupied_with_all_capabilities(
    isa: IsaProfile,
    ssstateen: bool,
    sscofpmf: bool,
    hypervisor: bool,
    addr: u16,
) -> bool {
    // Internal Debug Module CSRs (0x7B0..=0x7BF) are always owned by Debug Mode.
    if (0x7B0..=0x7BF).contains(&addr) {
        return true;
    }
    // Floating-point CSRs exist when the base profile has FP state.
    if isa.has_fp() && crate::csr::is_fp_csr(addr) {
        return true;
    }
    if ssstateen
        && matches!(
            addr,
            crate::csr::machine::MSTATEEN0..=crate::csr::machine::MSTATEEN3
                | crate::csr::supervisor::SSTATEEN0..=crate::csr::supervisor::SSTATEEN3
        )
    {
        return true;
    }
    if sscofpmf
        && (addr == crate::csr::supervisor::SCOUNTOVF
            || (crate::csr::unprivileged::HPMCOUNTER3..=crate::csr::unprivileged::HPMCOUNTER31)
                .contains(&addr))
    {
        return true;
    }
    if hypervisor
        && (matches!(
            addr,
            crate::csr::machine::MTINST
                | crate::csr::machine::MTVAL2
                | crate::csr::hypervisor::HSTATUS
                | crate::csr::hypervisor::HEDELEG
                | crate::csr::hypervisor::HIDELEG
                | crate::csr::hypervisor::HIE
                | crate::csr::hypervisor::HTIMEDELTA
                | crate::csr::hypervisor::HCOUNTEREN
                | crate::csr::hypervisor::HGEIE
                | crate::csr::hypervisor::HENVCFG
                | crate::csr::hypervisor::HTVAL
                | crate::csr::hypervisor::HIP
                | crate::csr::hypervisor::HVIP
                | crate::csr::hypervisor::HTINST
                | crate::csr::hypervisor::HGATP
                | crate::csr::hypervisor::HGEIP
                | crate::csr::virtualization::VSSTATUS
                | crate::csr::virtualization::VSIE
                | crate::csr::virtualization::VSTVEC
                | crate::csr::virtualization::VSSCRATCH
                | crate::csr::virtualization::VSEPC
                | crate::csr::virtualization::VSCAUSE
                | crate::csr::virtualization::VSTVAL
                | crate::csr::virtualization::VSIP
                | crate::csr::virtualization::VSTIMECMP
                | crate::csr::virtualization::VSATP
        ) || (ssstateen
            && (crate::csr::hypervisor::HSTATEEN0..=crate::csr::hypervisor::HSTATEEN3)
                .contains(&addr)))
    {
        return true;
    }
    // Standard backed CSRs + views + read-only-zero CSRs in CsrFile.
    matches!(
        addr,
        crate::csr::machine::MVENDORID
            | crate::csr::machine::MARCHID
            | crate::csr::machine::MIMPID
            | crate::csr::machine::MHARTID
            | crate::csr::machine::MCONFIGPTR
            | crate::csr::machine::MSTATUS
            | crate::csr::machine::MISA
            | crate::csr::machine::MEDELEG
            | crate::csr::machine::MIDELEG
            | crate::csr::machine::MIE
            | crate::csr::machine::MTVEC
            | crate::csr::machine::MCOUNTEREN
            | crate::csr::machine::MENVCFG
            | crate::csr::machine::MCOUNTINHIBIT
            | crate::csr::machine::MCYCLE
            | crate::csr::machine::MINSTRET
            | crate::csr::machine::MSCRATCH
            | crate::csr::machine::MEPC
            | crate::csr::machine::MCAUSE
            | crate::csr::machine::MTVAL
            | crate::csr::machine::MIP
            | crate::csr::supervisor::SSTATUS
            | crate::csr::supervisor::SIE
            | crate::csr::supervisor::STVEC
            | crate::csr::supervisor::SCOUNTEREN
            | crate::csr::supervisor::SENVCFG
            | crate::csr::supervisor::SSCRATCH
            | crate::csr::supervisor::SEPC
            | crate::csr::supervisor::SCAUSE
            | crate::csr::supervisor::STVAL
            | crate::csr::supervisor::SIP
            | crate::csr::supervisor::SATP
            | crate::csr::supervisor::STIMECMP
            | crate::csr::unprivileged::CYCLE
            | crate::csr::unprivileged::TIME
            | crate::csr::unprivileged::INSTRET
            // pmpaddr0..pmpaddr63
            | 0x3B0..=0x3EF
            // mhpmcounter3..mhpmcounter31
            | 0xB03..=0xB1F
            // mhpmevent3..mhpmevent31
            | 0x323..=0x33F
    ) || ((0x3A0..=0x3AF).contains(&addr) && (addr & 1) == 0)
}

/// Checks whether two valid `(mask, match_bits)` domains overlap, returning one colliding word
/// when they do.
#[inline]
pub const fn pattern_overlap_example(m1: u32, v1: u32, m2: u32, v2: u32) -> Option<u32> {
    if ((m1 & m2) & (v1 ^ v2)) == 0 {
        Some(v1 | v2)
    } else {
        None
    }
}

/// Exact-encoding `(mask, match_bits)` patterns occupied by RV64IMA + Zicsr + Zifencei (all profiles).
const BASE_RV64IMA_32: &[(u32, u32)] = &[
    // LUI, AUIPC, JAL
    (0x0000_007F, 0x0000_0037),
    (0x0000_007F, 0x0000_0017),
    (0x0000_007F, 0x0000_006F),
    // JALR (funct3 == 0)
    (0x0000_707F, 0x0000_0067),
    // BRANCH (funct3 in {0,1,4,5,6,7})
    (0x0000_707F, 0x0000_0063),
    (0x0000_707F, 0x0000_1063),
    (0x0000_707F, 0x0000_4063),
    (0x0000_707F, 0x0000_5063),
    (0x0000_707F, 0x0000_6063),
    (0x0000_707F, 0x0000_7063),
    // LOAD (funct3 in 0..=6)
    (0x0000_707F, 0x0000_0003),
    (0x0000_707F, 0x0000_1003),
    (0x0000_707F, 0x0000_2003),
    (0x0000_707F, 0x0000_3003),
    (0x0000_707F, 0x0000_4003),
    (0x0000_707F, 0x0000_5003),
    (0x0000_707F, 0x0000_6003),
    // STORE (funct3 in 0..=3)
    (0x0000_707F, 0x0000_0023),
    (0x0000_707F, 0x0000_1023),
    (0x0000_707F, 0x0000_2023),
    (0x0000_707F, 0x0000_3023),
    // OP-IMM (ADDI, SLTI, SLTIU, XORI, ORI, ANDI: funct3 in {0,2,3,4,6,7})
    (0x0000_707F, 0x0000_0013),
    (0x0000_707F, 0x0000_2013),
    (0x0000_707F, 0x0000_3013),
    (0x0000_707F, 0x0000_4013),
    (0x0000_707F, 0x0000_6013),
    (0x0000_707F, 0x0000_7013),
    // OP-IMM shifts (RV64I 6-bit shamt: bits[31:26] = 0x00 or 0x10)
    (0xFC00_707F, 0x0000_1013), // SLLI
    (0xFC00_707F, 0x0000_5013), // SRLI
    (0xFC00_707F, 0x4000_5013), // SRAI
    // OP-IMM-32 (ADDIW, SLLIW, SRLIW, SRAIW)
    (0x0000_707F, 0x0000_001B),
    (0xFE00_707F, 0x0000_101B),
    (0xFE00_707F, 0x0000_501B),
    (0xFE00_707F, 0x4000_501B),
    // OP (RV64I funct7=0x00 all funct3, funct7=0x20 funct3={0,5}, RV64M funct7=0x01 all funct3)
    (0xFE00_007F, 0x0000_0033),
    (0xFE00_707F, 0x4000_0033), // SUB
    (0xFE00_707F, 0x4000_5033), // SRA
    (0xFE00_007F, 0x0200_0033), // RV64M MUL/DIV/REM
    // OP-32 (ADDW, SUBW, SLLW, SRLW, SRAW, MULW, DIVW, DIVUW, REMW, REMUW)
    (0xFE00_707F, 0x0000_003B),
    (0xFE00_707F, 0x4000_003B),
    (0xFE00_707F, 0x0000_103B),
    (0xFE00_707F, 0x0000_503B),
    (0xFE00_707F, 0x4000_503B),
    (0xFE00_707F, 0x0200_003B),
    (0xFE00_707F, 0x0200_403B),
    (0xFE00_707F, 0x0200_503B),
    (0xFE00_707F, 0x0200_603B),
    (0xFE00_707F, 0x0200_703B),
    // MISC-MEM: FENCE (funct3=0) and FENCE.I (funct3=1)
    (0x0000_707F, 0x0000_000F),
    (0x0000_707F, 0x0000_100F),
    // SYSTEM: ECALL, EBREAK, SRET, MRET, WFI, SFENCE.VMA, Zicsr
    (0xFFFF_FFFF, 0x0000_0073),
    (0xFFFF_FFFF, 0x0010_0073),
    (0xFFFF_FFFF, 0x1020_0073),
    (0xFFFF_FFFF, 0x3020_0073),
    (0xFFFF_FFFF, 0x1050_0073),
    (0xFE00_7FFF, 0x1200_0073), // SFENCE.VMA
    (0x0000_707F, 0x0000_1073), // CSRRW
    (0x0000_707F, 0x0000_2073), // CSRRS
    (0x0000_707F, 0x0000_3073), // CSRRC
    (0x0000_707F, 0x0000_5073), // CSRRWI
    (0x0000_707F, 0x0000_6073), // CSRRSI
    (0x0000_707F, 0x0000_7073), // CSRRCI
    // AMO (RV64A: funct3 in {2,3}, funct5 in {0,1,3,4,8,12,16,20,24,28} and LR funct5=2 with rs2=0)
    // funct3 = 2 (W) and 3 (D) -> mask 0x0000_6000 == 0x0000_2000 covers both 0b010 and 0b011!
    (0xF800_607F, 0x0000_202F), // AMOADD.{W,D}
    (0xF800_607F, 0x0800_202F), // AMOSWAP.{W,D}
    (0xF9F0_607F, 0x1000_202F), // LR.{W,D} (rs2 == 0)
    (0xF800_607F, 0x1800_202F), // SC.{W,D}
    (0xF800_607F, 0x2000_202F), // AMOXOR.{W,D}
    (0xF800_607F, 0x4000_202F), // AMOOR.{W,D}
    (0xF800_607F, 0x6000_202F), // AMOAND.{W,D}
    (0xF800_607F, 0x8000_202F), // AMOMIN.{W,D}
    (0xF800_607F, 0xA000_202F), // AMOMAX.{W,D}
    (0xF800_607F, 0xC000_202F), // AMOMINU.{W,D}
    (0xF800_607F, 0xE000_202F), // AMOMAXU.{W,D}
];

/// Exact-encoding `(mask, match_bits)` patterns occupied by `Svinval` 1.0 when enabled.
const BASE_SVINVAL_32: &[(u32, u32)] = &[
    (0xFE00_7FFF, 0x1600_0073), // SINVAL.VMA (funct7=0b0001011, funct3=0, rd=0)
    (0xFFFF_FFFF, 0x1800_0073), // SFENCE.W.INVAL
    (0xFFFF_FFFF, 0x1810_0073), // SFENCE.INVAL.IR
];

/// Exact-encoding `(mask, match_bits)` patterns occupied by RV64F + RV64D (`isa.has_fp()`).
const BASE_FD_32: &[(u32, u32)] = &[
    // LOAD-FP: FLW (funct3=2), FLD (funct3=3)
    (0x0000_707F, 0x0000_2007),
    (0x0000_707F, 0x0000_3007),
    // STORE-FP: FSW (funct3=2), FSD (funct3=3)
    (0x0000_707F, 0x0000_2027),
    (0x0000_707F, 0x0000_3027),
    // R4 FMA (MADD, MSUB, NMSUB, NMADD) with fmt in {00 (S), 01 (D)} -> bits[26:25] & 0b10 == 0
    (0x0400_007F, 0x0000_0043),
    (0x0400_007F, 0x0000_0047),
    (0x0400_007F, 0x0000_004B),
    (0x0400_007F, 0x0000_004F),
    // OP-FP (opcode 0x53), fmt in {00, 01} (bit 26 == 0, bit 25 don't care -> mask 0xFC00_007F):
    (0xFC00_007F, 0x0000_0053), // FADD.{S,D}
    (0xFC00_007F, 0x0800_0053), // FSUB.{S,D}
    (0xFC00_007F, 0x1000_0053), // FMUL.{S,D}
    (0xFC00_007F, 0x1800_0053), // FDIV.{S,D}
    (0xFDF0_007F, 0x5800_0053), // FSQRT.{S,D} (rs2 == 0)
    // FSGNJ/N/X.{S,D}: funct7[6:2]=0x04, funct3 in {0,1,2}
    (0xFC00_707F, 0x2000_0053),
    (0xFC00_707F, 0x2000_1053),
    (0xFC00_707F, 0x2000_2053),
    // FMIN/FMAX.{S,D}: funct7[6:2]=0x05, funct3 in {0,1}
    (0xFC00_707F, 0x2800_0053),
    (0xFC00_707F, 0x2800_1053),
    // FLE/FLT/FEQ.{S,D}: funct7[6:2]=0x14, funct3 in {0,1,2}
    (0xFC00_707F, 0xA000_0053),
    (0xFC00_707F, 0xA000_1053),
    (0xFC00_707F, 0xA000_2053),
    // FCVT.{W,WU,L,LU}.{S,D}: funct7[6:2]=0x18, rs2 in 0..=3 (bits[24:22] == 0)
    (0xFDC0_007F, 0xC000_0053),
    // FCVT.{S,D}.{W,WU,L,LU}: funct7[6:2]=0x1A, rs2 in 0..=3 (bits[24:22] == 0)
    (0xFDC0_007F, 0xD000_0053),
    // FCVT.S.D (funct7=0x20, rs2=1) and FCVT.D.S (funct7=0x21, rs2=0)
    (0xFFF0_007F, 0x4010_0053),
    (0xFFF0_007F, 0x4200_0053),
    // FMV.X.{W,D} (funct7[6:2]=0x1C, rs2=0, funct3=0) and FCLASS.{S,D} (funct3=1)
    (0xFDF0_707F, 0xE000_0053),
    (0xFDF0_707F, 0xE000_1053),
    // FMV.{W,D}.X (funct7[6:2]=0x1E, rs2=0, funct3=0)
    (0xFDF0_707F, 0xF000_0053),
];

/// 32-bit Hypervisor instruction encodings reserved whenever `hypervisor == true`
/// (`hfence.vvma`, `hfence.gvma`, and all 13 `hlv.*`/`hlvx.*`/`hsv.*` encodings).
const BASE_HYPERVISOR_32: &[(u32, u32)] = &[
    (0xFE00_7FFF, 0x2200_0073), // HFENCE.VVMA
    (0xFE00_7FFF, 0x6200_0073), // HFENCE.GVMA
    (0xFFF0_707F, 0x6000_4073), // HLV.B
    (0xFFF0_707F, 0x6010_4073), // HLV.BU
    (0xFFF0_707F, 0x6400_4073), // HLV.H
    (0xFFF0_707F, 0x6410_4073), // HLV.HU
    (0xFFF0_707F, 0x6430_4073), // HLVX.HU
    (0xFFF0_707F, 0x6800_4073), // HLV.W
    (0xFFF0_707F, 0x6810_4073), // HLV.WU
    (0xFFF0_707F, 0x6830_4073), // HLVX.WU
    (0xFFF0_707F, 0x6C00_4073), // HLV.D
    (0xFE00_7FFF, 0x6200_4073), // HSV.B
    (0xFE00_7FFF, 0x6600_4073), // HSV.H
    (0xFE00_7FFF, 0x6A00_4073), // HSV.W
    (0xFE00_7FFF, 0x6E00_4073), // HSV.D
];

/// 32-bit Hypervisor+Svinval instruction encodings reserved whenever `hypervisor && svinval`.
const BASE_HYPERVISOR_SVINVAL_32: &[(u32, u32)] = &[
    (0xFE00_7FFF, 0x2600_0073), // HINVAL.VVMA
    (0xFE00_7FFF, 0x6600_0073), // HINVAL.GVMA
];

/// Checks whether a 16-bit or 32-bit encoding claim overlaps ANY exact encoding occupied by `isa`.
/// Returns an example colliding instruction word if a collision exists.
pub fn find_base_encoding_collision(isa: IsaProfile, claim: EncodingClaim) -> Option<u32> {
    find_base_encoding_collision_with_svinval(isa, isa.default_svinval(), claim)
}

/// Checks whether `claim` collides with any instruction decoded by the primary
/// base/FP/compressed/Svinval decoder for `(isa, svinval)`.
pub fn find_base_encoding_collision_with_svinval(
    isa: IsaProfile,
    svinval: bool,
    claim: EncodingClaim,
) -> Option<u32> {
    find_base_encoding_collision_with_capabilities(isa, svinval, isa.default_hypervisor(), claim)
}

/// Checks whether `claim` collides with any instruction decoded by the primary
/// base/FP/compressed/Svinval/Hypervisor decoder for `(isa, svinval, hypervisor)`.
pub fn find_base_encoding_collision_with_capabilities(
    isa: IsaProfile,
    svinval: bool,
    hypervisor: bool,
    claim: EncodingClaim,
) -> Option<u32> {
    match claim.length {
        InstructionLength::Len16 => {
            if !isa.allows_compressed() {
                return None;
            }
            let compressed = if isa.has_zcd() {
                crate::isa::rv64c::CompressedDecoder::with_profile(
                    crate::isa::rv64c::ZcaProfile::Zcd,
                )
            } else {
                crate::isa::rv64c::CompressedDecoder::new()
            };
            for raw in 0..=u16::MAX {
                let word = u32::from(raw);
                if claim.matches(word) && compressed.decode_16bit(raw).is_ok() {
                    return Some(word);
                }
            }
            None
        }
        InstructionLength::Len32 => {
            for &(m, v) in BASE_RV64IMA_32 {
                if let Some(ex) = pattern_overlap_example(claim.mask, claim.match_bits, m, v) {
                    return Some(ex);
                }
            }
            if isa.has_fp() {
                for &(m, v) in BASE_FD_32 {
                    if let Some(ex) = pattern_overlap_example(claim.mask, claim.match_bits, m, v) {
                        return Some(ex);
                    }
                }
            }
            if svinval {
                for &(m, v) in BASE_SVINVAL_32 {
                    if let Some(ex) = pattern_overlap_example(claim.mask, claim.match_bits, m, v) {
                        return Some(ex);
                    }
                }
            }
            if hypervisor {
                for &(m, v) in BASE_HYPERVISOR_32 {
                    if let Some(ex) = pattern_overlap_example(claim.mask, claim.match_bits, m, v) {
                        return Some(ex);
                    }
                }
                if svinval {
                    for &(m, v) in BASE_HYPERVISOR_SVINVAL_32 {
                        if let Some(ex) =
                            pattern_overlap_example(claim.mask, claim.match_bits, m, v)
                        {
                            return Some(ex);
                        }
                    }
                }
            }
            None
        }
    }
}

/// Repository-owned allowlist for ratified optional standard modules permitted to bind
/// Hart-owned `mstatus.VS` / `misa.V` (ADR-0005 §2.1.4).
fn is_authorized_vector_vs_spec(spec_name: &str, spec_version: &str) -> bool {
    spec_name == "RVV" && spec_version == "1.0"
}

/// Validates a list of extensions against ADR-0005 §2.1.4–2.1.6 rules under `isa.default_max_paging_mode()`.
#[allow(dead_code)]
pub(crate) fn validate_extensions(
    isa: IsaProfile,
    route: CompositionRoute,
    extensions: &[Arc<dyn IsaExtension>],
) -> Result<(), ExtensionConfigError> {
    validate_extensions_with_paging(isa, isa.default_max_paging_mode(), route, extensions)
}

/// Validates a list of extensions against ADR-0005 §2.1.4–2.1.6 rules for `(isa, max_paging)`.
#[allow(dead_code)]
pub(crate) fn validate_extensions_with_paging(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    route: CompositionRoute,
    extensions: &[Arc<dyn IsaExtension>],
) -> Result<(), ExtensionConfigError> {
    validate_extensions_with_capabilities(isa, max_paging, isa.default_svinval(), route, extensions)
}

/// Validates a list of extensions against ADR-0005 §2.1.4–2.1.6 rules for
/// `(isa, max_paging, svinval)`.
#[allow(dead_code)]
pub(crate) fn validate_extensions_with_capabilities(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    svinval: bool,
    route: CompositionRoute,
    extensions: &[Arc<dyn IsaExtension>],
) -> Result<(), ExtensionConfigError> {
    validate_extensions_with_privileged_capabilities(
        isa,
        max_paging,
        svinval,
        isa.default_ssstateen(),
        isa.default_sscofpmf(),
        route,
        extensions,
    )
}

/// Validates a list of extensions against ADR-0005 §2.1.4–2.1.6 rules for
/// `(isa, max_paging, svinval, ssstateen, sscofpmf)`.
#[allow(dead_code)]
pub(crate) fn validate_extensions_with_privileged_capabilities(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    svinval: bool,
    ssstateen: bool,
    sscofpmf: bool,
    route: CompositionRoute,
    extensions: &[Arc<dyn IsaExtension>],
) -> Result<(), ExtensionConfigError> {
    validate_extensions_with_all_capabilities(
        isa,
        max_paging,
        svinval,
        ssstateen,
        sscofpmf,
        isa.default_hypervisor(),
        route,
        extensions,
    )
}

/// Validates a list of extensions against ADR-0005 §2.1.4–2.1.6 rules for
/// `(isa, max_paging, svinval, ssstateen, sscofpmf, hypervisor)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_extensions_with_all_capabilities(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    svinval: bool,
    ssstateen: bool,
    sscofpmf: bool,
    hypervisor: bool,
    route: CompositionRoute,
    extensions: &[Arc<dyn IsaExtension>],
) -> Result<(), ExtensionConfigError> {
    let mut seen_ids = HashSet::new();
    let mut seen_csrs: HashMap<u16, String> = HashMap::new();
    let mut seen_misa_bits: HashMap<u8, String> = HashMap::new();
    let mut vector_vs_owner: Option<String> = None;
    let mut all_claims: Vec<(String, usize, EncodingClaim)> = Vec::new();

    let fetch_tx =
        worst_case_fetch_transactions_for_paging_and_hypervisor(isa, max_paging, hypervisor);

    for ext in extensions {
        let desc = ext.descriptor();
        if desc.id.name.trim().is_empty() || desc.id.version.trim().is_empty() {
            return Err(ExtensionConfigError::InvalidIdentifier);
        }
        let ext_label = desc.id.to_string();
        if !seen_ids.insert(desc.id.clone()) {
            return Err(ExtensionConfigError::DuplicateExtensionId(ext_label));
        }

        // Validate ContextStatusClass::VectorVs ownership against repository allowlist (ADR-0005 §2.1.3, §2.1.4).
        if desc.context_status == ContextStatusClass::VectorVs {
            let is_authorized_rvv = matches!(
                &desc.class,
                ExtensionClass::StandardOrDraft {
                    spec_name,
                    spec_version,
                    ratified: true,
                    ..
                } if is_authorized_vector_vs_spec(spec_name, spec_version)
            );
            if !is_authorized_rvv {
                return Err(ExtensionConfigError::VectorVsRequiresRatifiedStandard {
                    ext: ext_label,
                });
            }
            if let Some(first) = &vector_vs_owner {
                return Err(ExtensionConfigError::DuplicateVectorVsExtension {
                    first: first.clone(),
                    second: ext_label,
                });
            }
            vector_vs_owner = Some(ext_label.clone());
        }

        // Validate standard/draft specification citation and authoritative misa letter ownership
        // (ADR-0005 §2.1.4): nucleus letters (`I/M/A/F/D/C/S/U`) and `X` are never claimable by
        // extensions (even when inactive on `isa`); optional standard letters are allowlisted
        // (`V` = 21 requires the repository-authorized ratified RVV 1.0 spec + `VectorVs`).
        if let ExtensionClass::StandardOrDraft {
            spec_name,
            spec_version,
            ratified,
            misa_bit,
        } = &desc.class
        {
            if spec_name.trim().is_empty() || spec_version.trim().is_empty() {
                return Err(ExtensionConfigError::MissingSpecCitation { ext: ext_label });
            }
            if let Some(bit) = misa_bit {
                if !ratified {
                    return Err(ExtensionConfigError::DraftMisaBitNotAllowed {
                        ext: ext_label,
                        bit: *bit,
                    });
                }
                if *bit >= 26 || *bit == 23 {
                    return Err(ExtensionConfigError::InvalidMisaBit {
                        ext: ext_label,
                        bit: *bit,
                    });
                }
                // Nucleus / privilege letters: A(0), C(2), D(3), F(5), I(8), M(12), S(18), U(20).
                const AUTHORIZED_OPTIONAL_MISA_V: u8 = b'V' - b'A'; // 21
                if *bit != AUTHORIZED_OPTIONAL_MISA_V
                    || !is_authorized_vector_vs_spec(spec_name, spec_version)
                    || desc.context_status != ContextStatusClass::VectorVs
                    || ((isa.misa_value() & (1u64 << (*bit as u32))) != 0
                        && !isa.has_rva23_vector())
                {
                    return Err(ExtensionConfigError::UnauthorizedMisaBit {
                        ext: ext_label,
                        bit: *bit,
                    });
                }
                if let Some(first) = seen_misa_bits.insert(*bit, ext_label.clone()) {
                    return Err(ExtensionConfigError::DuplicateMisaBit {
                        first,
                        second: ext_label,
                        bit: *bit,
                    });
                }
            }
        }

        // 1. Validate individual encoding claims: mask/match, length prefix, space, base oracle.
        // `ElementResumable` and `FaultOnlyFirst` are admitted on both `UnboundedNative` and
        // `Bounded` (subject to the 54-transaction per-element bound checked below).
        let mut ext_has_resumable = false;
        for (claim_idx, &claim) in desc.encodings.iter().enumerate() {
            if matches!(
                claim.atomicity,
                ExecutionAtomicity::ElementResumable | ExecutionAtomicity::FaultOnlyFirst
            ) {
                ext_has_resumable = true;
            }
            if (claim.match_bits & !claim.mask) != 0 {
                return Err(ExtensionConfigError::InvalidMaskMatch {
                    ext: ext_label,
                    claim_index: claim_idx,
                    mask: claim.mask,
                    match_bits: claim.match_bits,
                });
            }

            match claim.length {
                InstructionLength::Len16 => {
                    if claim.mask > 0xFFFF || claim.match_bits > 0xFFFF {
                        return Err(ExtensionConfigError::InvalidLengthPrefix {
                            ext: ext_label,
                            claim_index: claim_idx,
                            length: claim.length,
                            mask: claim.mask,
                            match_bits: claim.match_bits,
                        });
                    }
                    if matches!(desc.class, ExtensionClass::Custom) {
                        return Err(ExtensionConfigError::CustomCompressedNotAllowed {
                            ext: ext_label,
                            claim_index: claim_idx,
                        });
                    }
                    if !isa.allows_compressed() {
                        return Err(ExtensionConfigError::CompressedOnIalign32 {
                            ext: ext_label,
                            claim_index: claim_idx,
                            profile: isa.name(),
                        });
                    }
                    // Every matching 16-bit word must satisfy bits[1:0] != 0b11.
                    if ((claim.mask & 0b11) & !claim.match_bits) == 0 {
                        return Err(ExtensionConfigError::InvalidLengthPrefix {
                            ext: ext_label,
                            claim_index: claim_idx,
                            length: claim.length,
                            mask: claim.mask,
                            match_bits: claim.match_bits,
                        });
                    }
                }
                InstructionLength::Len32 => {
                    // Every matching 32-bit word must satisfy bits[1:0] == 0b11 and bits[4:2] != 0b111.
                    let low2_ok = (claim.mask & 0b11) == 0b11 && (claim.match_bits & 0b11) == 0b11;
                    let bits4_2_ok = ((claim.mask & 0b1_1100) & !claim.match_bits) != 0;
                    if !low2_ok || !bits4_2_ok {
                        return Err(ExtensionConfigError::InvalidLengthPrefix {
                            ext: ext_label,
                            claim_index: claim_idx,
                            length: claim.length,
                            mask: claim.mask,
                            match_bits: claim.match_bits,
                        });
                    }
                    if matches!(desc.class, ExtensionClass::Custom) {
                        // Every reachable 7-bit major opcode under (mask, match_bits) must be in custom-0..3.
                        let op_mask = (claim.mask & 0x7F) as u8;
                        let op_match = (claim.match_bits & 0x7F) as u8;
                        for op in 0..=0x7Fu8 {
                            if (op & op_mask) == op_match && !CUSTOM_OPCODES.contains(&op) {
                                return Err(ExtensionConfigError::CustomOpcodeOutOfSpace {
                                    ext: ext_label,
                                    claim_index: claim_idx,
                                    example_opcode: op,
                                });
                            }
                        }
                    } else {
                        // Standard/draft extensions must not claim custom-0..3 opcode space.
                        let op_mask = (claim.mask & 0x7F) as u8;
                        let op_match = (claim.match_bits & 0x7F) as u8;
                        for op in CUSTOM_OPCODES {
                            if (op & op_mask) == op_match {
                                return Err(ExtensionConfigError::StandardOpcodeInCustomSpace {
                                    ext: ext_label,
                                    claim_index: claim_idx,
                                    example_opcode: op,
                                });
                            }
                        }
                    }
                }
            }

            // Check against authoritative base-profile exact-encoding oracle.
            if let Some(example_word) =
                find_base_encoding_collision_with_capabilities(isa, svinval, hypervisor, claim)
            {
                return Err(ExtensionConfigError::BaseEncodingCollision {
                    ext: ext_label,
                    claim_index: claim_idx,
                    profile: isa.name(),
                    example_word,
                });
            }

            // Check pairwise disjointness against all previously accepted claims (including same extension).
            for (prev_ext, prev_idx, prev_claim) in &all_claims {
                if prev_claim.length == claim.length {
                    if let Some(example_word) = pattern_overlap_example(
                        prev_claim.mask,
                        prev_claim.match_bits,
                        claim.mask,
                        claim.match_bits,
                    ) {
                        return Err(ExtensionConfigError::EncodingConflict {
                            ext_a: prev_ext.clone(),
                            claim_a: *prev_idx,
                            ext_b: ext_label,
                            claim_b: claim_idx,
                            example_word,
                        });
                    }
                }
            }
            all_claims.push((ext_label.clone(), claim_idx, claim));
        }

        // 2. Validate individual CSR claims: range, space ownership, base oracle, pairwise disjointness.
        for range in &desc.csrs {
            if range.start > range.end || range.end > 0xFFF {
                return Err(ExtensionConfigError::InvalidCsrRange {
                    ext: ext_label,
                    start: range.start,
                    end: range.end,
                });
            }
            for addr in range.iter() {
                // Debug Module CSRs 0x7B0..=0x7BF are exclusively owned by Debug Mode.
                if (0x7B0..=0x7BF).contains(&addr) {
                    return Err(ExtensionConfigError::CsrOutOfSpace {
                        ext: ext_label,
                        addr,
                        reason: "Debug Module CSRs 0x7B0..=0x7BF are reserved for Debug Mode",
                    });
                }
                if matches!(desc.class, ExtensionClass::Custom) {
                    if !is_custom_csr_address(addr) {
                        return Err(ExtensionConfigError::CsrOutOfSpace {
                            ext: ext_label,
                            addr,
                            reason:
                                "custom CSR must fall within Privileged Spec §2.1 custom ranges",
                        });
                    }
                } else if is_custom_csr_address(addr) {
                    return Err(ExtensionConfigError::CsrOutOfSpace {
                        ext: ext_label,
                        addr,
                        reason: "standard/draft extension cannot claim Privileged Spec §2.1 custom CSR ranges",
                    });
                }
                if is_base_csr_occupied_with_all_capabilities(
                    isa, ssstateen, sscofpmf, hypervisor, addr,
                ) {
                    return Err(ExtensionConfigError::BaseCsrCollision {
                        ext: ext_label,
                        addr,
                        profile: isa.name(),
                    });
                }
                // Hypervisor/VS CSRs (addr[9:8] == 0b10) are always disallowed for extensions.
                if ((addr >> 8) & 0b11) == 0b10 {
                    return Err(ExtensionConfigError::CsrOutOfSpace {
                        ext: ext_label,
                        addr,
                        reason: "Hypervisor/VS CSRs (addr[9:8] == 0b10) are unavailable",
                    });
                }
                if let Some(prev_ext) = seen_csrs.insert(addr, ext_label.clone()) {
                    return Err(ExtensionConfigError::CsrConflict {
                        ext_a: prev_ext,
                        ext_b: ext_label,
                        addr,
                    });
                }
            }
        }

        // 3. Validate per-turn (or per-element for resumable vector ops) physical transaction
        // budget (ADR-0004 2026-12-10 / 2026-12-13 / two-stage amendments, ADR-0005 §2.1.5).
        let turn_limit = bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
            isa,
            max_paging,
            hypervisor,
            ext_has_resumable,
        );
        let total = desc
            .budget
            .data_side_transactions_for_paging_and_hypervisor(max_paging, hypervisor)
            .and_then(|d| fetch_tx.checked_add(d));
        if route == CompositionRoute::Bounded {
            match total {
                Some(t) if t <= turn_limit => {}
                other => {
                    return Err(ExtensionConfigError::TransactionBudgetExceeded {
                        ext: ext_label,
                        profile: isa.name(),
                        total: other,
                        limit: turn_limit,
                    });
                }
            }
        }
    }

    Ok(())
}
