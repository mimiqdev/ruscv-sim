//! Control and Status Registers (CSR) module
//!
//! Implements RISC-V Control and Status Registers (CSRs) for privilege modes:
//! - Machine mode (M)
//! - Supervisor mode (S)
//! - User mode (U)

use crate::core::observation::{FpCsrAlias, FpCsrWrite};
use crate::core::PrivilegeMode;
use thiserror::Error;

/// CSR access error types
#[derive(Debug, Error, PartialEq)]
pub enum CsrError {
    #[error("CSR address {0:#x} not found")]
    InvalidAddress(u16),
    #[error("Insufficient privilege to access CSR {0:#x}")]
    PrivilegeViolation(u16),
    #[error("Virtual instruction exception accessing CSR {0:#x}")]
    VirtualInstruction(u16),
    #[error("CSR {0:#x} is read-only")]
    ReadOnly(u16),
    #[error("floating-point CSR {0:#x} is inaccessible while mstatus.FS is Off")]
    FpStateDisabled(u16),
}

/// CSR address constants (Machine Mode)
pub mod machine {
    // Machine Information Registers
    pub const MVENDORID: u16 = 0xF11;
    pub const MARCHID: u16 = 0xF12;
    pub const MIMPID: u16 = 0xF13;
    pub const MHARTID: u16 = 0xF14;
    pub const MCONFIGPTR: u16 = 0xF15;

    // Machine Trap Setup
    pub const MSTATUS: u16 = 0x300;
    pub const MISA: u16 = 0x301;
    pub const MEDELEG: u16 = 0x302;
    pub const MIDELEG: u16 = 0x303;
    pub const MIE: u16 = 0x304;
    pub const MTVEC: u16 = 0x305;
    pub const MCOUNTEREN: u16 = 0x306;

    // Machine Configuration
    pub const MENVCFG: u16 = 0x30A;
    // Machine State Enable (Smstateen)
    pub const MSTATEEN0: u16 = 0x30C;
    pub const MSTATEEN1: u16 = 0x30D;
    pub const MSTATEEN2: u16 = 0x30E;
    pub const MSTATEEN3: u16 = 0x30F;
    // Machine Counter-Inhibit (Privileged v1.11+; read-only zero unless Sscofpmf is enabled)
    pub const MCOUNTINHIBIT: u16 = 0x320;
    // Machine HPM Event Selectors (mhpmevent3..mhpmevent31)
    pub const MHPMEVENT3: u16 = 0x323;
    pub const MHPMEVENT31: u16 = 0x33F;

    // Machine Counters
    pub const MCYCLE: u16 = 0xB00;
    pub const MINSTRET: u16 = 0xB02;
    pub const MHPMCOUNTER3: u16 = 0xB03;
    pub const MHPMCOUNTER31: u16 = 0xB1F;

    // Machine Trap Handling
    pub const MSCRATCH: u16 = 0x340;
    pub const MEPC: u16 = 0x341;
    pub const MCAUSE: u16 = 0x342;
    pub const MTVAL: u16 = 0x343;
    pub const MIP: u16 = 0x344;
    pub const MTINST: u16 = 0x34A;
    pub const MTVAL2: u16 = 0x34B;

    // Machine Memory Protection
    pub const PMPCFG0: u16 = 0x3A0;
    pub const PMPCFG2: u16 = 0x3A2;
    pub const PMPADDR0: u16 = 0x3B0;
    pub const PMPADDR15: u16 = 0x3BF;
}

/// Physical Memory Protection (`pmpcfg*` / `pmpaddr*`) field masks (Privileged Spec §3.7).
pub mod pmpcfg {
    /// Read permission bit.
    pub const R: u8 = 1 << 0;
    /// Write permission bit (`R=0, W=1` is reserved and cleared to `W=0` via WARL).
    pub const W: u8 = 1 << 1;
    /// Execute permission bit.
    pub const X: u8 = 1 << 2;
    /// Address-matching mode field mask (bits `[4:3]`).
    pub const A_MASK: u8 = 0b11 << 3;
    /// Address-matching mode field shift.
    pub const A_SHIFT: u32 = 3;
    /// `A = 0` (`OFF`): null region (disabled).
    pub const A_OFF: u8 = 0 << 3;
    /// `A = 1` (`TOR`): top of range `[pmpaddr[i-1] << 2, pmpaddr[i] << 2)`.
    pub const A_TOR: u8 = 1 << 3;
    /// `A = 2` (`NA4`): naturally aligned 4-byte region (`G = 0`).
    pub const A_NA4: u8 = 2 << 3;
    /// `A = 3` (`NAPOT`): naturally aligned power-of-two region (`>= 8` bytes).
    pub const A_NAPOT: u8 = 3 << 3;
    /// Reserved bits `[6:5]` (WARL hardwired to `0`).
    pub const RESERVED: u8 = 0b0110_0000;
    /// Lock bit (bit `7`): locks `pmpcfg[i]`, `pmpaddr[i]`, and (when `A == TOR`) `pmpaddr[i-1]`.
    pub const L: u8 = 1 << 7;
}

/// Implemented physical address bits `[55:2]` stored in `pmpaddr0..15` (`PHYS_ADDR_WIDTH = 56`, `G = 0`).
pub const PMPADDR_MASK: u64 = (1u64 << 54) - 1;

/// CSR address constants (Supervisor Mode)
pub mod supervisor {
    // Supervisor Trap Setup
    pub const SSTATUS: u16 = 0x100;
    pub const SIE: u16 = 0x104;
    pub const STVEC: u16 = 0x105;
    pub const SCOUNTEREN: u16 = 0x106;

    // Supervisor Configuration
    pub const SENVCFG: u16 = 0x10A;

    // Supervisor State Enable (Ssstateen)
    pub const SSTATEEN0: u16 = 0x10C;
    pub const SSTATEEN1: u16 = 0x10D;
    pub const SSTATEEN2: u16 = 0x10E;
    pub const SSTATEEN3: u16 = 0x10F;

    // Supervisor Count Overflow (Sscofpmf, read-only)
    pub const SCOUNTOVF: u16 = 0xDA0;

    // Supervisor Trap Handling
    pub const SSCRATCH: u16 = 0x140;
    pub const SEPC: u16 = 0x141;
    pub const SCAUSE: u16 = 0x142;
    pub const STVAL: u16 = 0x143;
    pub const SIP: u16 = 0x144;

    // Supervisor Protection and Translation
    pub const SATP: u16 = 0x180;

    // Supervisor Timer Compare (Sstc extension)
    pub const STIMECMP: u16 = 0x14D;
}

/// `menvcfg` / `senvcfg` field masks.
pub mod envcfg {
    /// Fence of I/O implies Memory (bit 0).
    pub const FIOM: u64 = 1 << 0;
    /// Cache Block Invalidate instruction Enable (`Zicbom`, bits 5:4: 00=illegal, 01=flush, 11=inval; 10 reserved).
    pub const CBIE: u64 = 0b11 << 4;
    pub const CBIE_SHIFT: u32 = 4;
    /// Cache Block Clean and Flush instruction Enable (`Zicbom`, bit 6).
    pub const CBCFE: u64 = 1 << 6;
    /// Cache Block Zero instruction Enable (`Zicboz`, bit 7).
    pub const CBZE: u64 = 1 << 7;
    /// Writable CBO control bits enabled under `IsaProfile::Rva23Scalar`.
    pub const CBO_MASK: u64 = CBIE | CBCFE | CBZE;
    /// Pointer Masking Mode shift (`Smnpm`/`Ssnpm`, bits `[33:32]`).
    pub const PMM_SHIFT: u32 = 32;
    /// Pointer Masking Mode field (`Smnpm`/`Ssnpm`, `menvcfg` / `senvcfg` bits `[33:32]`).
    pub const PMM: u64 = 0b11 << PMM_SHIFT;
    /// Hardware Accessed/Dirty Update Enable (`Svadu`, `menvcfg` / `henvcfg` bit 61).
    pub const ADUE: u64 = 1 << 61;
    /// Page-Based Memory Types Enable (`Svpbmt`, `menvcfg` bit 62).
    pub const PBMTE: u64 = 1 << 62;
    /// Supervisor Timer Compare Enable (Sstc, `menvcfg` bit 63).
    pub const STCE: u64 = 1 << 63;
    /// Fields in `henvcfg` gated by their corresponding `menvcfg` bits.
    pub(super) const HENVCFG_GATED: u64 = ADUE | PBMTE | STCE;
    /// Writable bits in `menvcfg` (base profiles).
    pub const MENVCFG_WRITABLE: u64 = FIOM | STCE;
    /// Writable bits in `senvcfg` (base profiles).
    pub const SENVCFG_WRITABLE: u64 = FIOM;

    /// Converts a 2-bit `PMM` field (`0..=3`) to effective `PMLEN` (`0`, `7`, or `16`).
    #[inline]
    pub const fn pmm_to_pmlen(pmm: u64) -> u8 {
        match pmm & 0b11 {
            0b10 => 7,
            0b11 => 16,
            _ => 0,
        }
    }
}

/// Effective behavior of `cbo.inval` under current privilege and `menvcfg`/`senvcfg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CboInvalMode {
    /// `CBIE == 0b01`: execute as flush (requires read or write permission).
    Flush,
    /// `CBIE == 0b11` (or M-mode): execute as invalidate (requires write permission).
    Inval,
}

/// Unprivileged counter addresses.  `cycle` and `instret` are read-only
/// shadows of `mcycle` and `minstret`.  `time` is a read-only shadow of
/// platform `mtime` (privileged specification 20250508 §3.2.1).  The three
/// together are Zicntr, gated in S-mode by `mcounteren` and in U-mode by
/// `mcounteren & scounteren`.
///
/// `fflags`, `frm` and `fcsr` are the floating-point CSRs (unprivileged
/// specification 20250508, "F" chapter).  They alias one architectural
/// `fcsr`: the `fflags` CSR is `fcsr` bits 4:0, the `frm` CSR is `fcsr` bits
/// 7:5 (and reads in its own bits 2:0), and `fcsr` is bits 7:0.  Bits 63:8
/// read zero and ignore writes.  They exist only under an FP profile and
/// only while `mstatus.FS` is not Off (contract D5/D6).
pub mod unprivileged {
    pub const CYCLE: u16 = 0xC00;
    pub const TIME: u16 = 0xC01;
    pub const INSTRET: u16 = 0xC02;
    pub const HPMCOUNTER3: u16 = 0xC03;
    pub const HPMCOUNTER31: u16 = 0xC1F;

    pub const FFLAGS: u16 = 0x001;
    pub const FRM: u16 = 0x002;
    pub const FCSR: u16 = 0x003;
}

/// `mstateen0..3` / `sstateen0..3` field masks (`Smstateen` / `Ssstateen` 1.0).
pub mod stateen {
    /// `C` (bit 0): gates lower-privilege access to custom extension state.
    pub const C: u64 = 1 << 0;
    /// `ENVCFG` (bit 62): gates S-mode access to `senvcfg` (bit 62 of `mstateen0`).
    pub const ENVCFG: u64 = 1 << 62;
    /// `SE0` (bit 63): gates S-mode access to `sstateen0..3` (and `hstateen0..3` when H is enabled).
    pub const SE0: u64 = 1 << 63;
    /// `SE1`/`SE2`/`SE3` (bit 63 of `mstateen1..3` / `hstateen1..3` when H is enabled).
    pub const SE_HIGH: u64 = 1 << 63;
    /// Base writable bits of `mstateen0` on this non-H RV64 core (matches Sail 0.17.1
    /// when no custom extension is installed; bit `C` becomes writable when a custom
    /// extension is composed on the Hart).
    pub const MSTATEEN0_WRITABLE: u64 = ENVCFG | SE0;
    /// Writable bits of `mstateen1..3` on a non-H core (read-only zero without H).
    pub const MSTATEEN_HIGH_WRITABLE: u64 = 0;
    /// Base writable bits of `sstateen0` on this non-H, non-Zfinx/Zcmt core (bit `C`
    /// becomes writable when a custom extension is composed on the Hart and `mstateen0.C == 1`).
    pub const SSTATEEN0_WRITABLE: u64 = 0;
}

/// `mhpmevent3..31` field masks and implemented event selectors (`Sscofpmf` 1.0).
pub mod mhpmevent {
    /// Overflow Flag (bit 63).
    pub const OF: u64 = 1 << 63;
    /// Machine-mode counting inhibit (bit 62).
    pub const MINH: u64 = 1 << 62;
    /// Supervisor-mode counting inhibit (bit 61).
    pub const SINH: u64 = 1 << 61;
    /// User-mode counting inhibit (bit 60).
    pub const UINH: u64 = 1 << 60;
    /// Virtual Supervisor-mode counting inhibit (bit 59, H + Sscofpmf).
    pub const VSINH: u64 = 1 << 59;
    /// Virtual User-mode counting inhibit (bit 58, H + Sscofpmf).
    pub const VUINH: u64 = 1 << 58;
    /// Event selector field (bits `[55:0]`).
    pub const EVENT_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;
    /// Writable bits of `mhpmevent3..31` on a non-H RV64 core (`0xF0FF_FFFF_FFFF_FFFF`,
    /// matching Sail 0.17.1).
    pub const WRITABLE: u64 = OF | MINH | SINH | UINH | EVENT_MASK;
    /// Writable bits of `mhpmevent3..31` when `H` + `Sscofpmf` are both enabled
    /// (`0xFCFF_FFFF_FFFF_FFFF`, matching Sail 0.17.1).
    pub const WRITABLE_H: u64 = WRITABLE | VSINH | VUINH;
    /// Disabled event selector (`0` = no event counted).
    pub const EVENT_NONE: u64 = 0;
    /// `EV_FENCE` (`0x1` in Sail 0.17.1 default `event_selectors`).
    pub const EVENT_FENCE: u64 = 1;
}

/// True when `addr` is one of the three floating-point CSRs.
pub const fn is_fp_csr(addr: u16) -> bool {
    matches!(
        addr,
        unprivileged::FFLAGS | unprivileged::FRM | unprivileged::FCSR
    )
}

/// Hypervisor CSR address constants (active when `hypervisor == true`).
pub mod hypervisor {
    pub const HSTATUS: u16 = 0x600;
    pub const HEDELEG: u16 = 0x602;
    pub const HIDELEG: u16 = 0x603;
    pub const HIE: u16 = 0x604;
    pub const HTIMEDELTA: u16 = 0x605;
    pub const HCOUNTEREN: u16 = 0x606;
    pub const HGEIE: u16 = 0x607;
    pub const HENVCFG: u16 = 0x60A;
    pub const HSTATEEN0: u16 = 0x60C;
    pub const HSTATEEN1: u16 = 0x60D;
    pub const HSTATEEN2: u16 = 0x60E;
    pub const HSTATEEN3: u16 = 0x60F;
    pub const HTVAL: u16 = 0x643;
    pub const HIP: u16 = 0x644;
    pub const HVIP: u16 = 0x645;
    pub const HTINST: u16 = 0x64A;
    pub const HGATP: u16 = 0x680;
    pub const HGEIP: u16 = 0xE12;
}

/// `hstatus` field masks (Hypervisor Extension 1.0 §18.2.1).
pub mod hstatus {
    /// Virtual Supervisor Big-Endian (bit 5, RO 0).
    pub const VSBE: u64 = 1 << 5;
    /// Guest Virtual Address (bit 6).
    pub const GVA: u64 = 1 << 6;
    /// Supervisor Previous Virtualization mode (bit 7).
    pub const SPV: u64 = 1 << 7;
    /// Supervisor Previous Virtual Privilege (bit 8).
    pub const SPVP: u64 = 1 << 8;
    /// Hypervisor in U-mode (bit 9).
    pub const HU: u64 = 1 << 9;
    /// Virtual Guest External Interrupt Number (`GEILEN = 0`, RO 0).
    pub const VGEIN_MASK: u64 = 0x3F << 12;
    /// Virtual Trap Virtual Memory (bit 20).
    pub const VTVM: u64 = 1 << 20;
    /// Virtual Trap Wait for Interrupt (bit 21).
    pub const VTW: u64 = 1 << 21;
    /// Virtual Trap SRET (bit 22).
    pub const VTSR: u64 = 1 << 22;
    /// `VSXL = 2` (64-bit VS-mode, bits 33:32, RO).
    pub const VSXL_2: u64 = 0b10 << 32;
    /// Hypervisor User-mode Pointer Masking Mode shift (`Ssnpm`, bits 49:48).
    pub const HUPMM_SHIFT: u32 = 48;
    /// Hypervisor User-mode Pointer Masking Mode (`Ssnpm`, bits 49:48).
    pub const HUPMM: u64 = 0b11 << HUPMM_SHIFT;
    /// Writable `hstatus` fields when `GEILEN = 0` and Pointer Masking is disabled.
    pub const WRITABLE: u64 = GVA | SPV | SPVP | HU | VTVM | VTW | VTSR;
    /// Reset value: `VSXL = 2`, all other fields zero.
    pub const RESET: u64 = VSXL_2;
}

/// Hypervisor Virtual Supervisor (VS) CSR address constants (active when `hypervisor == true`).
pub mod virtualization {
    pub const VSSTATUS: u16 = 0x200;
    pub const VSIE: u16 = 0x204;
    pub const VSTVEC: u16 = 0x205;
    pub const VSSCRATCH: u16 = 0x240;
    pub const VSEPC: u16 = 0x241;
    pub const VSCAUSE: u16 = 0x242;
    pub const VSTVAL: u16 = 0x243;
    pub const VSIP: u16 = 0x244;
    pub const VSTIMECMP: u16 = 0x24D;
    pub const VSATP: u16 = 0x280;
}

/// `mstatus` field masks for the Stage 4 RV64 M/S/U profile, extended by the
/// floating-point fields under an FP profile (contract D6).
pub mod mstatus {
    pub const SIE: u64 = 1 << 1;
    pub const MIE: u64 = 1 << 3;
    pub const SPIE: u64 = 1 << 5;
    pub const MPIE: u64 = 1 << 7;
    pub const SPP: u64 = 1 << 8;
    pub const MPP: u64 = 0b11 << 11;
    pub const MPP_SHIFT: u32 = 11;
    /// Vector extension state, bits 10:9: Off (0), Initial (1), Clean (2),
    /// Dirty (3). Writable only when a ratified `VectorVs` module is installed;
    /// Off on reset (ADR-0005 §2.2.5).
    pub const VS: u64 = 0b11 << 9;
    pub const VS_SHIFT: u32 = 9;
    pub const VS_OFF: u64 = 0;
    pub const VS_INITIAL: u64 = 1 << 9;
    pub const VS_CLEAN: u64 = 2 << 9;
    pub const VS_DIRTY: u64 = 3 << 9;
    /// Floating-point state, bits 14:13: Off (0), Initial (1), Clean (2),
    /// Dirty (3).  Writable only under an FP profile; Off on reset.
    pub const FS: u64 = 0b11 << 13;
    pub const FS_OFF: u64 = 0;
    pub const FS_INITIAL: u64 = 1 << 13;
    pub const FS_CLEAN: u64 = 2 << 13;
    pub const FS_DIRTY: u64 = 3 << 13;
    /// User-mode extension state, bits 16:15: Off (0), Initial (1), Clean (2),
    /// Dirty (3). Read-only aggregate synthesized from stateful registered
    /// extensions (ADR-0005 §2.2.3, Privileged Spec §3.1.6.6).
    pub const XS: u64 = 0b11 << 15;
    pub const XS_SHIFT: u32 = 15;
    pub const XS_OFF: u64 = 0;
    pub const XS_INITIAL: u64 = 1 << 15;
    pub const XS_CLEAN: u64 = 2 << 15;
    pub const XS_DIRTY: u64 = 3 << 15;
    pub const MPRV: u64 = 1 << 17;
    pub const SUM: u64 = 1 << 18;
    pub const MXR: u64 = 1 << 19;
    pub const TVM: u64 = 1 << 20;
    pub const TW: u64 = 1 << 21;
    pub const TSR: u64 = 1 << 22;
    /// `SD`, bit 63.  Read-only and, under an FP profile, set exactly when
    /// `FS == Dirty` (contract D6).  Hard-wired 0 otherwise.
    pub const SD: u64 = 1 << 63;
    /// UXL = 2 (bits 33:32), read-only.
    pub const UXL_2: u64 = 0b10 << 32;
    /// UXL = 2 (bits 33:32) and SXL = 2 (bits 35:34), both read-only.
    pub const XLEN_FIELDS: u64 = 0x0000_000A_0000_0000;
    /// Guest Virtual Address (bit 38, H extension).
    pub const GVA: u64 = 1 << 38;
    /// Machine Previous Virtualization mode (bit 39, H extension).
    pub const MPV: u64 = 1 << 39;
    /// Every field software can change through the `mstatus` address under a
    /// profile without floating-point state.
    pub const WRITABLE: u64 =
        SIE | MIE | SPIE | MPIE | SPP | MPP | MPRV | SUM | MXR | TVM | TW | TSR;
    /// [`WRITABLE`] plus the floating-point state field (contract D6).
    pub const WRITABLE_FP: u64 = WRITABLE | FS;
    /// [`WRITABLE`] plus the Hypervisor `GVA`/`MPV` fields.
    pub const WRITABLE_H: u64 = WRITABLE | GVA | MPV;
    /// [`WRITABLE_H`] plus the floating-point state field.
    pub const WRITABLE_H_FP: u64 = WRITABLE_H | FS;
    /// Fields of the SXLEN-64 `sstatus` layout: SIE, SPIE, UBE, SPP, VS, FS,
    /// XS, SUM, MXR, UXL, and SD.
    pub const SSTATUS_VIEW: u64 = 0x8000_0003_000D_E762;
    /// `sstatus` fields that are writable without floating-point state.
    pub const SSTATUS_WRITABLE: u64 = SIE | SPIE | SPP | SUM | MXR;
    /// [`SSTATUS_WRITABLE`] plus the floating-point state field (contract D6).
    pub const SSTATUS_WRITABLE_FP: u64 = SSTATUS_WRITABLE | FS;
    /// Translation-control fields (`SUM`, `MXR`, `MPRV`, `MPP`) whose writes
    /// invalidate cached software-TLB translations (dev-plan D2).
    pub const TRANSLATION_CONTROL_MASK: u64 = SUM | MXR | MPRV | MPP;
    /// Reset value: everything 0 except the read-only SXL and UXL.
    pub const RESET: u64 = XLEN_FIELDS;
}

/// `misa` for RV64IMA plus S and U.  No bit is writable.
pub const MISA_VALUE: u64 = 0x8000_0000_0014_1101;
/// `misa` bit for the C extension (Zca under the compressed profiles).
pub const MISA_C_BIT: u64 = 1 << 2;
/// `misa` bit for the D extension (contract D3).
pub const MISA_D_BIT: u64 = 1 << 3;
/// `misa` bit for the F extension (contract D3).
pub const MISA_F_BIT: u64 = 1 << 5;
/// `misa` bit for the H extension (Hypervisor 1.0).
pub const MISA_H_BIT: u64 = 1 << 7;
/// `misa` bit for the V extension (RVV 1.0).
pub const MISA_V_BIT: u64 = 1 << 21;
/// `misa` bit for non-standard/custom extensions (`X`, bit 23, ADR-0005 §2.1.7).
pub const MISA_X_BIT: u64 = 1 << 23;

/// Supervisor bits of `mip` and `mie`: SSIP/SSIE, STIP/STIE, SEIP/SEIE.
pub const SUPERVISOR_INTERRUPTS: u64 = 0x222;
/// Virtual Supervisor interrupt bits in `mip`/`mie`/`mideleg`/`hip`/`hie`/`hvip`/`hideleg`:
/// `VSSI` (2), `VSTI` (6), `VSEI` (10).
pub const VIRTUAL_SUPERVISOR_INTERRUPTS: u64 = (1 << 2) | (1 << 6) | (1 << 10);
/// `mip`/`mie`/`mideleg`/`sip`/`sie` bit for Local Counter Overflow Interrupt (`LCOFI`, cause 13).
pub const LCOFI_BIT: u64 = 1 << 13;

/// Implemented writable bits of `medeleg` (causes `0..=9`, `12`, `13`, `15`).
/// Bit 11 (`EcallM`) and reserved bits remain read-only zero (Privileged §3.1.8).
pub const MEDELEG_MASK: u64 = 0x0000_0000_0000_B3FF;
/// Implemented writable bits of `medeleg` when `H` is enabled (adds causes `10`, `20..=23`).
pub const MEDELEG_MASK_HYPERVISOR: u64 =
    MEDELEG_MASK | (1 << 10) | (1 << 20) | (1 << 21) | (1 << 22) | (1 << 23);
/// Implemented writable bits of `hedeleg` (`0..=8`, `12`, `13`, `15`, `18`, `19`;
/// bits `9..=11`, `20..=23` RO-0 per Privileged §18.2.2 Table 29).
pub const HEDELEG_MASK: u64 = 0x0000_0000_000C_B1FF;

/// Implemented writable Zicntr bits of `mcounteren` and `scounteren`
/// (`CY` bit 0, `TM` bit 1, `IR` bit 2).
pub const COUNTEREN_MASK: u64 = 0b111;
/// Writable bits of `mcounteren` and `scounteren` when `Sscofpmf` is enabled
/// (`CY`, `TM`, `IR`, and `HPM3..HPM31`).
pub const COUNTEREN_MASK_SSCOFPMF: u64 = 0x0000_0000_FFFF_FFFF;
/// Writable bits of `mcountinhibit` when `Sscofpmf` is enabled
/// (`CY`, `IR`, and `HPM3..HPM31`; bit 1 `TM` is read-only zero).
pub const MCOUNTINHIBIT_MASK: u64 = 0x0000_0000_FFFF_FFFD;

/// `mip`/`sip` bit for Supervisor Software Interrupt Pending (`SSIP`).
const SSIP_BIT: u64 = 1 << 1;
/// `mip`/`sip` bit for Supervisor Timer Interrupt Pending (`STIP`).
const STIP_BIT: u64 = 1 << 5;
/// `mip`/`sip` bit for Supervisor External Interrupt Pending (`SEIP`).
const SEIP_BIT: u64 = 1 << 9;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor Software Interrupt Pending (`VSSIP`).
const VSSI_BIT: u64 = 1 << 2;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor Timer Interrupt Pending (`VSTIP`).
const VSTI_BIT: u64 = 1 << 6;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor External Interrupt Pending (`VSEIP`).
const VSEI_BIT: u64 = 1 << 10;

/// Platform lines in `mip` and their enables in `mie`: MSIP/MSIE, MTIP/MTIE, MEIP/MEIE.
/// SEIP stays in [`SUPERVISOR_INTERRUPTS`]. Its software bit is writable, and the
/// supervisor PLIC line is ORed at read time (privileged §3.1.9).
const MACHINE_LINE_BITS: u64 = (1 << 3) | (1 << 7) | (1 << 11);

/// `satp` MODE encodings this simulator may implement.
pub const SATP_MODE_BARE: u64 = 0;
/// `satp` MODE encoding for Sv39.
pub const SATP_MODE_SV39: u64 = 8;
/// `satp` MODE encoding for Sv48.
pub const SATP_MODE_SV48: u64 = 9;
/// `satp` MODE encoding for Sv57.
pub const SATP_MODE_SV57: u64 = 10;
/// `hgatp` MODE encoding for Bare.
pub const HGATP_MODE_BARE: u64 = 0;
/// `hgatp` MODE encoding for Sv39x4.
pub const HGATP_MODE_SV39X4: u64 = 8;
/// `hgatp` MODE encoding for Sv48x4.
pub const HGATP_MODE_SV48X4: u64 = 9;
/// `hgatp` MODE encoding for Sv57x4.
pub const HGATP_MODE_SV57X4: u64 = 10;
/// `hgatp` 14-bit `VMID` field (`bits [57:44]`).
pub const HGATP_VMID_MASK: u64 = 0x3FFF << 44;
/// `hgatp` `PPN` field (`bits [43:0]`).
pub const HGATP_PPN_MASK: u64 = (1u64 << 44) - 1;
/// `hgatp` `PPN` alignment mask (`PPN[1:0]` hardwired to zero).
pub const HGATP_PPN_ALIGN_MASK: u64 = HGATP_PPN_MASK & !0b11;
/// `satp` ASID field (bits 59:44), read-only zero because ASIDLEN is 0.
const SATP_ASID_MASK: u64 = 0xFFFF << 44;
/// Implemented ASID bit mask in `satp` and `SFENCE.VMA` `rs2` (0 for ASIDLEN = 0).
pub(crate) const SATP_ASID_IMPLEMENTED_MASK: u64 = 0;

/// CSR access permission based on address encoding
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsrPermission {
    ReadWrite,
    ReadOnly,
}

impl CsrPermission {
    /// Determine permission from CSR address (bits \[11:10\])
    pub fn from_address(addr: u16) -> Self {
        if (addr >> 10) & 0b11 == 0b11 {
            Self::ReadOnly
        } else {
            Self::ReadWrite
        }
    }
}

/// Result of one CSR access.
///
/// `wrote` records the architectural write classification, not whether the
/// resulting value differs from the old value.  This distinction lets the
/// retirement layer give an explicit `minstret` write precedence even when a
/// CSR operation writes the same value back.
///
/// `old_value` is `None` when the operation performed no architectural read
/// (`CSRRW`/`CSRRWI` with `rd == x0`, ADR-0005 §2.3.3) and `Some(v)` whenever
/// an architectural read occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrAccess {
    /// CSR address accessed.
    pub addr: u16,
    /// Value observed before the operation, or `None` when unread (`CSRRW[I] rd == x0`).
    pub old_value: Option<u64>,
    /// Value observed after the operation (or the read value for a read-only access).
    pub new_value: u64,
    /// Whether this access performed an explicit architectural write.
    pub wrote: bool,
}

impl CsrAccess {
    /// Return whether the operation performed an explicit write.
    pub const fn is_write(self) -> bool {
        self.wrote
    }
}

/// Inline architectural storage for the 16-entry RV64 PMP CSRs (`pmpcfg0`/`pmpcfg2`, `pmpaddr0..15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PmpBank {
    pub(crate) cfg: [u64; 2],
    pub(crate) addr: [u64; 16],
}

impl PmpBank {
    #[inline]
    pub(crate) const fn entry_cfg(&self, index: usize) -> u8 {
        let word = index >> 3;
        let shift = (index & 7) * 8;
        ((self.cfg[word] >> shift) & 0xFF) as u8
    }

    #[inline]
    pub(crate) const fn entry_addr(&self, index: usize) -> u64 {
        self.addr[index]
    }
}

/// Inline storage for backed CSRs in this profile (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CsrStorage {
    mhartid: u64,
    mstatus: u64,
    misa: u64,
    medeleg: u64,
    mideleg: u64,
    mie: u64,
    mtvec: u64,
    mcounteren: u64,
    menvcfg: u64,
    mcycle: u64,
    minstret: u64,
    mscratch: u64,
    mepc: u64,
    mcause: u64,
    mtval: u64,
    mip: u64,
    stvec: u64,
    scounteren: u64,
    senvcfg: u64,
    sscratch: u64,
    sepc: u64,
    scause: u64,
    stval: u64,
    satp: u64,
    stimecmp: u64,
    mstateen: [u64; 4],
    sstateen: [u64; 4],
    mcountinhibit: u64,
    mhpmcounter: [u64; 29],
    mhpmevent: [u64; 29],
    mtinst: u64,
    mtval2: u64,
    hstatus: u64,
    hedeleg: u64,
    hideleg: u64,
    htimedelta: u64,
    hcounteren: u64,
    henvcfg: u64,
    hstateen: [u64; 4],
    htval: u64,
    hvip: u64,
    htinst: u64,
    hgatp: u64,
    vsstatus: u64,
    vstvec: u64,
    vsscratch: u64,
    vsepc: u64,
    vscause: u64,
    vstval: u64,
    vsatp: u64,
    vstimecmp: u64,
    pmp: PmpBank,
}

impl CsrStorage {
    fn new(hart_id: u64, misa: u64) -> Self {
        Self {
            mhartid: hart_id,
            mstatus: mstatus::RESET,
            misa,
            medeleg: 0,
            mideleg: 0,
            mie: 0,
            mtvec: 0,
            mcounteren: 0,
            menvcfg: 0,
            mcycle: 0,
            minstret: 0,
            mscratch: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            mip: 0,
            stvec: 0,
            scounteren: 0,
            senvcfg: 0,
            sscratch: 0,
            sepc: 0,
            scause: 0,
            stval: 0,
            satp: 0,
            stimecmp: u64::MAX,
            mstateen: [0; 4],
            sstateen: [0; 4],
            mcountinhibit: 0,
            mhpmcounter: [0; 29],
            mhpmevent: [0; 29],
            mtinst: 0,
            mtval2: 0,
            hstatus: hstatus::RESET,
            hedeleg: 0,
            hideleg: 0,
            htimedelta: 0,
            hcounteren: 0,
            henvcfg: 0,
            hstateen: [0; 4],
            htval: 0,
            hvip: 0,
            htinst: 0,
            hgatp: 0,
            vsstatus: mstatus::UXL_2,
            vstvec: 0,
            vsscratch: 0,
            vsepc: 0,
            vscause: 0,
            vstval: 0,
            vsatp: 0,
            vstimecmp: u64::MAX,
            pmp: PmpBank::default(),
        }
    }

    #[inline]
    fn get(&self, addr: u16) -> Option<u64> {
        Some(match addr {
            machine::MHARTID => self.mhartid,
            machine::MSTATUS => self.mstatus,
            machine::MISA => self.misa,
            machine::MEDELEG => self.medeleg,
            machine::MIDELEG => self.mideleg,
            machine::MIE => self.mie,
            machine::MTVEC => self.mtvec,
            machine::MCOUNTEREN => self.mcounteren,
            machine::MENVCFG => self.menvcfg,
            machine::MSTATEEN0..=machine::MSTATEEN3 => {
                self.mstateen[(addr - machine::MSTATEEN0) as usize]
            }
            machine::MCOUNTINHIBIT => self.mcountinhibit,
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                self.mhpmevent[(addr - machine::MHPMEVENT3) as usize]
            }
            machine::MCYCLE => self.mcycle,
            machine::MINSTRET => self.minstret,
            machine::MHPMCOUNTER3..=machine::MHPMCOUNTER31 => {
                self.mhpmcounter[(addr - machine::MHPMCOUNTER3) as usize]
            }
            machine::MSCRATCH => self.mscratch,
            machine::MEPC => self.mepc,
            machine::MCAUSE => self.mcause,
            machine::MTVAL => self.mtval,
            machine::MIP => self.mip,
            machine::MTINST => self.mtinst,
            machine::MTVAL2 => self.mtval2,
            hypervisor::HSTATUS => self.hstatus,
            hypervisor::HEDELEG => self.hedeleg,
            hypervisor::HIDELEG => self.hideleg,
            hypervisor::HTIMEDELTA => self.htimedelta,
            hypervisor::HCOUNTEREN => self.hcounteren,
            hypervisor::HENVCFG => self.henvcfg,
            hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3 => {
                self.hstateen[(addr - hypervisor::HSTATEEN0) as usize]
            }
            hypervisor::HTVAL => self.htval,
            hypervisor::HVIP => self.hvip,
            hypervisor::HTINST => self.htinst,
            hypervisor::HGATP => self.hgatp,
            virtualization::VSSTATUS => self.vsstatus,
            virtualization::VSTVEC => self.vstvec,
            virtualization::VSSCRATCH => self.vsscratch,
            virtualization::VSEPC => self.vsepc,
            virtualization::VSCAUSE => self.vscause,
            virtualization::VSTVAL => self.vstval,
            virtualization::VSATP => self.vsatp,
            virtualization::VSTIMECMP => self.vstimecmp,
            supervisor::STVEC => self.stvec,
            supervisor::SCOUNTEREN => self.scounteren,
            supervisor::SENVCFG => self.senvcfg,
            supervisor::SSTATEEN0..=supervisor::SSTATEEN3 => {
                self.sstateen[(addr - supervisor::SSTATEEN0) as usize]
            }
            supervisor::SSCRATCH => self.sscratch,
            supervisor::SEPC => self.sepc,
            supervisor::SCAUSE => self.scause,
            supervisor::STVAL => self.stval,
            supervisor::SATP => self.satp,
            supervisor::STIMECMP => self.stimecmp,
            machine::PMPCFG0 => self.pmp.cfg[0],
            machine::PMPCFG2 => self.pmp.cfg[1],
            machine::PMPADDR0..=machine::PMPADDR15 => {
                self.pmp.addr[(addr - machine::PMPADDR0) as usize]
            }
            _ => return None,
        })
    }

    #[inline]
    fn set(&mut self, addr: u16, value: u64) {
        match addr {
            machine::MSTATUS => self.mstatus = value,
            machine::MISA => self.misa = value,
            machine::MEDELEG => self.medeleg = value,
            machine::MIDELEG => self.mideleg = value,
            machine::MIE => self.mie = value,
            machine::MTVEC => self.mtvec = value,
            machine::MCOUNTEREN => self.mcounteren = value,
            machine::MENVCFG => self.menvcfg = value,
            machine::MSTATEEN0..=machine::MSTATEEN3 => {
                self.mstateen[(addr - machine::MSTATEEN0) as usize] = value;
            }
            machine::MCOUNTINHIBIT => self.mcountinhibit = value,
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                self.mhpmevent[(addr - machine::MHPMEVENT3) as usize] = value;
            }
            machine::MCYCLE => self.mcycle = value,
            machine::MINSTRET => self.minstret = value,
            machine::MHPMCOUNTER3..=machine::MHPMCOUNTER31 => {
                self.mhpmcounter[(addr - machine::MHPMCOUNTER3) as usize] = value;
            }
            machine::MSCRATCH => self.mscratch = value,
            machine::MEPC => self.mepc = value,
            machine::MCAUSE => self.mcause = value,
            machine::MTVAL => self.mtval = value,
            machine::MIP => {
                self.mip = value & !VIRTUAL_SUPERVISOR_INTERRUPTS;
                self.hvip = (self.hvip & !VSSI_BIT) | (value & VSSI_BIT);
            }
            machine::MTINST => self.mtinst = value,
            machine::MTVAL2 => self.mtval2 = value,
            hypervisor::HSTATUS => self.hstatus = value,
            hypervisor::HEDELEG => self.hedeleg = value,
            hypervisor::HIDELEG => self.hideleg = value,
            hypervisor::HTIMEDELTA => self.htimedelta = value,
            hypervisor::HCOUNTEREN => self.hcounteren = value,
            hypervisor::HENVCFG => self.henvcfg = value,
            hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3 => {
                self.hstateen[(addr - hypervisor::HSTATEEN0) as usize] = value;
            }
            hypervisor::HTVAL => self.htval = value,
            hypervisor::HVIP => self.hvip = value & VIRTUAL_SUPERVISOR_INTERRUPTS,
            hypervisor::HTINST => self.htinst = value,
            hypervisor::HGATP => self.hgatp = value,
            virtualization::VSSTATUS => self.vsstatus = value,
            virtualization::VSTVEC => self.vstvec = value,
            virtualization::VSSCRATCH => self.vsscratch = value,
            virtualization::VSEPC => self.vsepc = value,
            virtualization::VSCAUSE => self.vscause = value,
            virtualization::VSTVAL => self.vstval = value,
            virtualization::VSATP => self.vsatp = value,
            virtualization::VSTIMECMP => self.vstimecmp = value,
            supervisor::STVEC => self.stvec = value,
            supervisor::SCOUNTEREN => self.scounteren = value,
            supervisor::SENVCFG => self.senvcfg = value,
            supervisor::SSTATEEN0..=supervisor::SSTATEEN3 => {
                self.sstateen[(addr - supervisor::SSTATEEN0) as usize] = value;
            }
            supervisor::SSCRATCH => self.sscratch = value,
            supervisor::SEPC => self.sepc = value,
            supervisor::SCAUSE => self.scause = value,
            supervisor::STVAL => self.stval = value,
            supervisor::SATP => self.satp = value,
            supervisor::STIMECMP => self.stimecmp = value,
            machine::PMPCFG0 => self.pmp.cfg[0] = value,
            machine::PMPCFG2 => self.pmp.cfg[1] = value,
            machine::PMPADDR0..=machine::PMPADDR15 => {
                self.pmp.addr[(addr - machine::PMPADDR0) as usize] = value;
            }
            _ => {}
        }
    }
}

/// Structured side-effect flags returned by a routed CSR bank write or extension instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CsrSideEffects {
    /// Bumps the Hart's translation epoch, invalidating cached software-TLB entries.
    pub translation_epoch_changed: bool,
    /// Invalidates the Hart's fast basic-block cache.
    pub invalidate_fast_cache: bool,
    /// Signals that extension `XS` status may have changed (re-synthesizes `mstatus`/`sstatus` `XS` and `SD`).
    pub xs_status_changed: bool,
    /// Signals that vector architectural state was mutated (marks Hart-owned `mstatus.VS`/`sstatus.VS` `Dirty` and updates `SD`).
    pub vs_status_changed: bool,
}

/// Explicit capability overrides on a standalone [`CsrFile`], preserving override
/// provenance across [`CsrFile::set_isa`] profile switches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CsrCapabilityOverrides {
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

/// Control and Status Register File
#[derive(Debug, Clone)]
pub struct CsrFile {
    /// CSR storage (64-bit for RV64)
    csrs: CsrStorage,
    /// Internal subscribed transition journal; absent during ordinary execution.
    observed_writes: Option<Vec<CsrAccess>>,
    /// Aliased `fflags`/`frm` writes of the current instruction, collected
    /// only while observation is demanded (contract D9).
    observed_fp_csr_writes: Option<Vec<FpCsrWrite>>,
    /// Current privilege mode
    privilege: PrivilegeMode,
    /// Current virtualization mode (`V` bit: `true` in VS/VU-mode, always `false` in M-mode or when `!hypervisor`).
    virtualized: bool,
    /// Hart ID (hardware thread ID)
    #[allow(dead_code)]
    hart_id: u64,
    /// `mtime` at the start of the current instruction. Not `mcycle`.
    time: u64,
    /// Supervisor PLIC context line. ORed into SEIP on read. Not the software bit.
    seip_external: bool,
    /// IALIGN=32 mask rule for `mepc`/`sepc`. The `rv64imac` profile clears
    /// this flag so only bit 0 is masked on write (contract D5).
    epc_ialign32: bool,
    /// True when the selected profile has architectural floating-point state.
    /// It makes `mstatus.FS` writable and derives the read-only `SD` from it
    /// (contract D6).
    fp_enabled: bool,
    /// True when `IsaProfile::Rva23Scalar` is active, enabling writable
    /// `menvcfg`/`senvcfg` CBO control bits (`CBIE`, `CBCFE`, `CBZE`).
    rva23_scalar: bool,
    /// Monotonic counter bumped on `satp` writes, on `mstatus`/`sstatus`
    /// writes that change any translation-control bit (`SUM`, `MXR`, `MPRV`,
    /// `MPP`), and on routed CSR writes that signal `translation_epoch_changed`.
    /// Consumed by external tests and control-plane epoch checks.
    translation_epoch: u64,
    /// Monotonic counter bumped only on global TLB-affecting changes (PMP,
    /// `menvcfg`/`henvcfg`/`senvcfg` `ADUE`/`PBMTE`/`PMM`, `Svade`, `Svadu`,
    /// `Svnapot`, `max_paging_mode`,
    /// `hypervisor`, `reset`, and extension `translation_epoch_changed`).
    tlb_global_epoch: u64,
    /// Monotonic counter bumped on `satp` writes to deterministically
    /// invalidate `V=0` (`satp`) entries without flushing `V=1` guest entries.
    tlb_host_epoch: u64,
    /// Monotonic counter bumped on `vsatp` writes along with the active `hgatp.VMID`.
    tlb_vs_epoch: u64,
    tlb_vs_vmid: u16,
    /// Monotonic counter bumped on same-VMID `hgatp` writes along with that `VMID`.
    tlb_hgatp_epoch: u64,
    tlb_hgatp_vmid: u16,
    /// Composed `misa` value supplied by the Hart's extension registry, if any.
    composed_misa: Option<u64>,
    /// True when a ratified `VectorVs` extension is installed on the Hart.
    has_vector_vs: bool,
    /// True when at least one `ExtensionClass::Custom` extension is installed on the Hart.
    has_custom_extension: bool,
    /// Cached 2-bit `mstatus.XS` aggregates (`0=Off`, `1=Initial`, `2=Clean`, `3=Dirty`)
    /// split between non-custom (`StandardOrDraft`) and `Custom` extensions so guest
    /// `vsstatus.XS`/`SD` only hides `Custom` state when `mstateen0.C`/`hstateen0.C` is 0.
    xs_bits_non_custom: u8,
    xs_bits_custom: u8,
    /// Installed ISA profile mirrored from the Hart for O(1) control-plane sync checks.
    installed_isa: Option<crate::isa::IsaProfile>,
    /// Maximum supported virtual-memory paging mode enforced by `satp.MODE` WARL.
    max_paging_mode: crate::isa::MaxPagingMode,
    /// Configured PMP entry count (`Disabled` = 0 read-only-zero, `Sixteen` = 16 entries at G=0).
    pmp_entries: crate::isa::PmpEntries,
    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled on `menvcfg`/`senvcfg`.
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
    /// True when `H` Hypervisor 1.0 (`V` state, `h*`/`vs*` CSRs) is enabled.
    hypervisor: bool,
    /// Provenance of explicit capability overrides so `set_isa` preserves them.
    capability_overrides: CsrCapabilityOverrides,
    /// Monotonic counter bumped on effective PMP CSR or capability changes.
    pmp_epoch: u64,
    /// Latched when a routed CSR bank write signals `invalidate_fast_cache`.
    pending_fast_cache_invalidation: bool,
}

impl CsrFile {
    /// Full architectural CSR file comparison for parity tests, covering every
    /// backed CSR register (`mcountinhibit`, PMP, HPM, stateen, H/VS, timers).
    #[cfg(test)]
    pub(crate) fn assert_eq_full(&self, other: &Self, label: &str) {
        assert_eq!(
            self.csrs.mcountinhibit, other.csrs.mcountinhibit,
            "{label}: csr mcountinhibit"
        );
        assert_eq!(self.csrs, other.csrs, "{label}: full CsrStorage mismatch");
        assert_eq!(self.privilege, other.privilege, "{label}: csr privilege");
        assert_eq!(
            self.virtualized, other.virtualized,
            "{label}: csr virtualized"
        );
        assert_eq!(self.hart_id, other.hart_id, "{label}: csr hart_id");
        assert_eq!(self.time, other.time, "{label}: csr time");
        assert_eq!(
            self.seip_external, other.seip_external,
            "{label}: csr seip_external"
        );
        assert_eq!(
            self.xs_bits_non_custom, other.xs_bits_non_custom,
            "{label}: csr xs_bits_non_custom"
        );
        assert_eq!(
            self.xs_bits_custom, other.xs_bits_custom,
            "{label}: csr xs_bits_custom"
        );
        assert_eq!(
            self.epc_ialign32, other.epc_ialign32,
            "{label}: csr epc_ialign32"
        );
        assert_eq!(self.fp_enabled, other.fp_enabled, "{label}: csr fp_enabled");
        assert_eq!(
            self.rva23_scalar, other.rva23_scalar,
            "{label}: csr rva23_scalar"
        );
        assert_eq!(
            self.max_paging_mode, other.max_paging_mode,
            "{label}: csr max_paging_mode"
        );
        assert_eq!(
            self.pmp_entries, other.pmp_entries,
            "{label}: csr pmp_entries"
        );
        assert_eq!(
            self.pointer_masking, other.pointer_masking,
            "{label}: csr pointer_masking"
        );
        assert_eq!(self.svinval, other.svinval, "{label}: csr svinval");
        assert_eq!(self.svnapot, other.svnapot, "{label}: csr svnapot");
        assert_eq!(self.svade, other.svade, "{label}: csr svade");
        assert_eq!(self.svadu, other.svadu, "{label}: csr svadu");
        assert_eq!(self.ssstateen, other.ssstateen, "{label}: csr ssstateen");
        assert_eq!(self.sscofpmf, other.sscofpmf, "{label}: csr sscofpmf");
        assert_eq!(self.hypervisor, other.hypervisor, "{label}: csr hypervisor");
    }

    /// Create a new CSR file
    pub fn new(hart_id: u64) -> Self {
        let csrs = CsrStorage::new(hart_id, MISA_VALUE);

        Self {
            csrs,
            observed_writes: None,
            observed_fp_csr_writes: None,
            privilege: PrivilegeMode::Machine,
            virtualized: false,
            hart_id,
            time: 0,
            seip_external: false,
            epc_ialign32: true,
            fp_enabled: false,
            rva23_scalar: false,
            translation_epoch: 0,
            tlb_global_epoch: 0,
            tlb_host_epoch: 0,
            tlb_vs_epoch: 0,
            tlb_vs_vmid: 0,
            tlb_hgatp_epoch: 0,
            tlb_hgatp_vmid: 0,
            composed_misa: None,
            has_vector_vs: false,
            has_custom_extension: false,
            xs_bits_non_custom: 0,
            xs_bits_custom: 0,
            installed_isa: None,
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
            capability_overrides: CsrCapabilityOverrides::default(),
            pmp_epoch: 0,
            pending_fast_cache_invalidation: false,
        }
    }

    #[inline]
    fn effective_misa(&self) -> u64 {
        let base = self.composed_misa.unwrap_or_else(|| {
            self.installed_isa
                .map_or(MISA_VALUE, |isa| isa.misa_value())
        });
        if self.hypervisor {
            base | MISA_H_BIT
        } else {
            base & !MISA_H_BIT
        }
    }

    /// Resets architectural CSR values (including all `pmpcfg*` lock bits and `pmpaddr*`)
    /// to their power-on state while preserving installed capability metadata
    /// (`installed_isa`, `max_paging_mode`, `pmp_entries`, and extension layout).
    pub fn reset(&mut self) {
        let misa = self.effective_misa();
        self.csrs = CsrStorage::new(self.hart_id, misa);
        self.privilege = PrivilegeMode::Machine;
        self.virtualized = false;
        self.time = 0;
        self.seip_external = false;
        self.translation_epoch = self.translation_epoch.wrapping_add(1);
        self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
        self.pending_fast_cache_invalidation = true;
        self.observed_writes = None;
        self.observed_fp_csr_writes = None;
        if self.hypervisor {
            self.csrs.mideleg = VIRTUAL_SUPERVISOR_INTERRUPTS;
        }
        self.sync_xs_sd();
    }

    /// Installs extension CSR metadata (`composed_misa`, `has_vector_vs`,
    /// `has_custom_extension`, and cached 2-bit `xs_bits`) from the Hart without
    /// holding any extension registry or state.
    pub(crate) fn set_extension_layout(
        &mut self,
        composed_misa: Option<u64>,
        has_vector_vs: bool,
        has_custom_extension: bool,
        xs_bits: (u8, u8),
    ) {
        self.composed_misa = composed_misa;
        self.has_vector_vs = has_vector_vs;
        self.has_custom_extension = has_custom_extension;
        self.xs_bits_non_custom = xs_bits.0 & 0b11;
        self.xs_bits_custom = xs_bits.1 & 0b11;
        if composed_misa.is_some() {
            self.csrs.misa = self.effective_misa();
        }
        self.csrs.mstateen[0] &= self.mstateen0_writable_mask();
        if self.hypervisor {
            self.csrs.hstateen[0] &= self.mstateen0_writable_mask();
        } else {
            self.csrs.hstateen[0] = 0;
        }
        self.csrs.sstateen[0] &= self.sstateen0_writable_mask();
        self.pending_fast_cache_invalidation = false;
        self.sync_xs_sd();
    }

    /// True when the cached extension CSR metadata matches the Hart's current registry.
    #[inline]
    pub(crate) fn extension_layout_matches(
        &self,
        composed_misa: Option<u64>,
        has_vector_vs: bool,
        has_custom_extension: bool,
        isa: crate::isa::IsaProfile,
    ) -> bool {
        self.installed_isa == Some(isa)
            && self.composed_misa == composed_misa
            && self.has_vector_vs == has_vector_vs
            && self.has_custom_extension == has_custom_extension
    }

    /// Cached 2-bit `mstatus.XS` status (`0=Off`, `1=Initial`, `2=Clean`, `3=Dirty`).
    #[inline]
    pub(crate) fn xs_bits(&self) -> u8 {
        self.xs_bits_non_custom.max(self.xs_bits_custom)
    }

    /// Cached `(non_custom_xs, custom_xs)` 2-bit aggregates.
    #[inline]
    pub(crate) fn xs_bits_split(&self) -> (u8, u8) {
        (self.xs_bits_non_custom, self.xs_bits_custom)
    }

    /// Updates cached `(non_custom_xs, custom_xs)` aggregates and re-synthesizes `mstatus`/`vsstatus`.
    #[inline]
    pub(crate) fn set_xs_bits_split(&mut self, non_custom: u8, custom: u8) {
        self.xs_bits_non_custom = non_custom & 0b11;
        self.xs_bits_custom = custom & 0b11;
        self.sync_xs_sd();
    }

    /// True if a ratified `ContextStatusClass::VectorVs` module is installed.
    #[inline]
    pub(crate) fn has_vector_vs(&self) -> bool {
        self.has_vector_vs
    }

    /// True when a `VectorVs` module is installed and Hart-owned `mstatus.VS != Off`
    /// (and `vsstatus.VS != Off` when `virtualized == true`).
    #[inline]
    pub(crate) fn vector_state_enabled_in_mode(&self, virtualized: bool) -> bool {
        self.has_vector_vs
            && (self.csrs.mstatus & mstatus::VS) != mstatus::VS_OFF
            && (!virtualized || (self.csrs.vsstatus & mstatus::VS) != mstatus::VS_OFF)
    }

    /// True when a `VectorVs` module is installed and Hart-owned `mstatus.VS != Off`
    /// (and `vsstatus.VS != Off` when `V == 1`).
    #[inline]
    pub(crate) fn vector_state_enabled(&self) -> bool {
        self.vector_state_enabled_in_mode(self.virtualized)
    }

    /// Transitions Hart-owned `mstatus.VS` (and `vsstatus.VS` when `virtualized == true`)
    /// to `Dirty` and updates `SD` (ADR-0005 §2.2.5).
    pub(crate) fn mark_vs_dirty_in_mode(&mut self, virtualized: bool) {
        if self.has_vector_vs {
            let status = self.csrs.mstatus;
            let next_mstatus =
                self.legal_mstatus(status, (status & !mstatus::VS) | mstatus::VS_DIRTY);
            if next_mstatus != status {
                self.set_mstatus(next_mstatus);
            }
            if virtualized {
                let vsstatus = self.csrs.vsstatus;
                let next_vsstatus =
                    self.legal_vsstatus(vsstatus, (vsstatus & !mstatus::VS) | mstatus::VS_DIRTY);
                if next_vsstatus != vsstatus {
                    self.set_vsstatus(next_vsstatus);
                }
            }
        }
    }

    /// Transitions Hart-owned `mstatus.VS` (and `vsstatus.VS` when `V == 1`) to `Dirty`
    /// and updates `SD` (ADR-0005 §2.2.5).
    pub(crate) fn mark_vs_dirty(&mut self) {
        self.mark_vs_dirty_in_mode(self.virtualized);
    }

    /// True when `mstatus.FS != Off` (and `vsstatus.FS != Off` when `virtualized == true`).
    #[inline]
    pub(crate) fn fp_state_not_off_in_mode(&self, virtualized: bool) -> bool {
        (self.csrs.mstatus & mstatus::FS) != mstatus::FS_OFF
            && (!virtualized || (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_OFF)
    }

    /// True when `mstatus.FS != Off` (and `vsstatus.FS != Off` when `V == 1`).
    #[inline]
    pub(crate) fn fp_state_not_off(&self) -> bool {
        (self.csrs.mstatus & mstatus::FS) != mstatus::FS_OFF && self.vs_fp_state_not_off()
    }

    /// True when `V == 0` or `vsstatus.FS != Off` (the virtual-supervisor half of
    /// the dual FP-state gate; `mstatus.FS` is checked separately in `fp_encoding_is_legal`).
    #[inline]
    pub(crate) fn vs_fp_state_not_off(&self) -> bool {
        !self.virtualized || (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_OFF
    }

    /// Transitions Hart-owned `mstatus.FS` (and `vsstatus.FS` when `virtualized == true`)
    /// to `Dirty`.
    pub(crate) fn mark_fs_dirty_in_mode(&mut self, virtualized: bool) {
        let status = self.csrs.mstatus;
        if (status & mstatus::FS) != mstatus::FS_DIRTY {
            self.set_mstatus(status | mstatus::FS_DIRTY);
        }
        if virtualized && (self.csrs.vsstatus & mstatus::FS) != mstatus::FS_DIRTY {
            let vs = self.csrs.vsstatus | mstatus::FS_DIRTY;
            self.set_vsstatus(vs);
        }
    }

    /// Transitions Hart-owned `mstatus.FS` (and `vsstatus.FS` when `V == 1`) to `Dirty`.
    pub(crate) fn mark_fs_dirty(&mut self) {
        self.mark_fs_dirty_in_mode(self.virtualized);
    }

    /// True when custom extension state (`XS`) is visible to VS/VU-mode under `Smstateen`/`Ssstateen`.
    #[inline]
    pub(crate) fn guest_custom_xs_visible(&self) -> bool {
        !self.ssstateen
            || ((self.csrs.mstateen[0] & stateen::C) != 0
                && (self.csrs.hstateen[0] & stateen::C) != 0)
    }

    /// Guest-visible `XS` summary bits for `vsstatus.XS` / `vsstatus.SD`.
    #[inline]
    pub(crate) fn guest_xs_bits(&self) -> u8 {
        if self.guest_custom_xs_visible() {
            self.xs_bits_non_custom.max(self.xs_bits_custom)
        } else {
            self.xs_bits_non_custom
        }
    }

    /// Re-synthesizes read-only `mstatus.XS`/`SD` (and `vsstatus.XS`/`SD` when `hypervisor`).
    pub(crate) fn sync_xs_sd(&mut self) {
        let status = self.csrs.mstatus;
        let next_mstatus = self.legal_mstatus(status, status);
        if next_mstatus != status {
            self.set_mstatus(next_mstatus);
        }
        if self.hypervisor {
            let vsstatus = self.csrs.vsstatus;
            let next_vsstatus = self.legal_vsstatus(vsstatus, vsstatus);
            if next_vsstatus != vsstatus {
                self.set_vsstatus(next_vsstatus);
            }
        }
    }

    /// Applies structured side-effect flags returned by a routed CSR bank or extension
    /// instruction using the specified effective virtualization mode (`virtualized = false`
    /// for M-mode Debug abstract accesses per Debug Spec §3.7.1.1).
    pub(crate) fn apply_side_effects_for_mode(
        &mut self,
        effects: CsrSideEffects,
        owner_tracks_xs: bool,
        owner_tracks_vs: bool,
        virtualized: bool,
    ) {
        if effects.translation_epoch_changed {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if effects.invalidate_fast_cache {
            self.pending_fast_cache_invalidation = true;
        }
        if effects.vs_status_changed
            && owner_tracks_vs
            && self.vector_state_enabled_in_mode(virtualized)
        {
            self.mark_vs_dirty_in_mode(virtualized);
        }
        if effects.xs_status_changed && owner_tracks_xs {
            self.sync_xs_sd();
        }
    }

    /// Applies structured side-effect flags returned by a routed CSR bank or extension
    /// instruction, gating `xs_status_changed` / `vs_status_changed` by the emitting module's
    /// declared context-status ownership so an unrelated module can never flip `VS` from `Off`
    /// to `Dirty` (ADR-0005 §2.2.5).
    pub(crate) fn apply_side_effects_for(
        &mut self,
        effects: CsrSideEffects,
        owner_tracks_xs: bool,
        owner_tracks_vs: bool,
    ) {
        self.apply_side_effects_for_mode(
            effects,
            owner_tracks_xs,
            owner_tracks_vs,
            self.virtualized,
        );
    }

    /// Drains any pending fast-cache invalidation signaled by a routed CSR write.
    pub(crate) fn take_fast_cache_invalidation(&mut self) -> bool {
        std::mem::replace(&mut self.pending_fast_cache_invalidation, false)
    }

    #[inline]
    pub(crate) fn menvcfg(&self) -> u64 {
        self.csrs.menvcfg
    }

    #[inline]
    pub(crate) fn senvcfg(&self) -> u64 {
        self.csrs.senvcfg
    }

    #[inline]
    pub(crate) fn mcounteren(&self) -> u64 {
        self.csrs.mcounteren
    }

    #[inline]
    pub(crate) fn scounteren(&self) -> u64 {
        self.csrs.scounteren
    }

    /// Install the Machine-selected ISA profile. `rv64imac` sets `misa.C`
    /// and relaxes `mepc`/`sepc` to the IALIGN=16 (bit-0-only) write mask. The
    /// FP profiles add `misa.F`/`misa.D` and make `mstatus.FS`/`SD` live
    /// (contract D3/D6). `misa` remains read-only; the profile never changes at
    /// run time.
    /// Convenience wrapper using `isa`'s default paging/pointer-masking capabilities
    /// (retained for unit tests and Stage 6 mutation controls; `RiscvCore` uses
    /// [`Self::set_isa_with_capabilities`]).
    #[allow(dead_code)]
    pub(crate) fn set_isa(&mut self, isa: crate::isa::IsaProfile) {
        let overrides = self.capability_overrides;
        let max_paging = overrides
            .max_paging
            .unwrap_or_else(|| isa.default_max_paging_mode());
        let pointer_masking = overrides
            .pointer_masking
            .unwrap_or_else(|| isa.default_pointer_masking());
        let pmp_entries = overrides
            .pmp_entries
            .unwrap_or_else(|| isa.default_pmp_entries());
        let svinval = overrides.svinval.unwrap_or_else(|| isa.default_svinval());
        let svnapot = overrides.svnapot.unwrap_or_else(|| isa.default_svnapot());
        let ssstateen = overrides
            .ssstateen
            .unwrap_or_else(|| isa.default_ssstateen());
        let sscofpmf = overrides.sscofpmf.unwrap_or_else(|| isa.default_sscofpmf());
        let hypervisor = overrides
            .hypervisor
            .unwrap_or_else(|| isa.default_hypervisor());
        self.set_pmp_entries(pmp_entries);
        self.set_svinval(svinval);
        self.set_svnapot(svnapot);
        self.set_svade(overrides.svade.unwrap_or_else(|| isa.default_svade()));
        self.set_svadu(overrides.svadu.unwrap_or_else(|| isa.default_svadu()));
        self.set_ssstateen(ssstateen);
        self.set_sscofpmf(sscofpmf);
        self.set_hypervisor(hypervisor);
        self.set_isa_with_capabilities(isa, max_paging, pointer_masking);
        self.capability_overrides = overrides;
    }

    /// Install the Machine-selected ISA profile together with its authoritative
    /// orthogonal capabilities (`max_paging` and `pointer_masking`), so live/imported
    /// `satp` and `PMM` fields are sanitized against the actual target capabilities
    /// without prematurely clobbering `PMM` or skipping epoch invalidation.
    pub(crate) fn set_isa_with_capabilities(
        &mut self,
        isa: crate::isa::IsaProfile,
        max_paging: crate::isa::MaxPagingMode,
        pointer_masking: bool,
    ) {
        self.installed_isa = Some(isa);
        self.epc_ialign32 = !isa.allows_compressed();
        self.fp_enabled = isa.has_fp();
        self.rva23_scalar = isa.has_rva23_scalar();
        self.csrs.misa = self.effective_misa();
        // A profile installed on live state (a fresh Hart, or a test helper
        // that rebuilds the profile) must not keep `FS`/`SD` bits the new
        // profile does not implement (contract D6).
        let status = self.csrs.mstatus;
        self.csrs.mstatus = self.legal_mstatus(status, status);
        let vsstatus = self.csrs.vsstatus;
        self.csrs.vsstatus = self.legal_vsstatus(vsstatus, vsstatus);
        if !self.rva23_scalar {
            self.csrs.menvcfg &= self.menvcfg_capability_mask() | envcfg::PMM;
            self.csrs.senvcfg &= envcfg::SENVCFG_WRITABLE | envcfg::PMM;
            self.csrs.henvcfg &= self.menvcfg_capability_mask() | envcfg::PMM;
        }
        self.set_max_paging_mode(max_paging);
        self.set_pointer_masking(pointer_masking);
        self.set_ssstateen(self.ssstateen);
        self.set_sscofpmf(self.sscofpmf);
        self.set_hypervisor(self.hypervisor);
    }

    /// Returns `true` when the selected profile has architectural floating-point state.
    pub(crate) fn has_fp(&self) -> bool {
        self.fp_enabled
    }

    /// Maximum virtual-memory paging mode enforced by `satp.MODE` WARL.
    #[inline]
    pub fn max_paging_mode(&self) -> crate::isa::MaxPagingMode {
        self.max_paging_mode
    }

    #[inline]
    fn satp_mode_supported(&self, mode: u64) -> bool {
        matches!(
            (mode, self.max_paging_mode),
            (SATP_MODE_BARE | SATP_MODE_SV39, _)
                | (
                    SATP_MODE_SV48,
                    crate::isa::MaxPagingMode::Sv48 | crate::isa::MaxPagingMode::Sv57
                )
                | (SATP_MODE_SV57, crate::isa::MaxPagingMode::Sv57)
        )
    }

    /// Clears `satp`, `vsatp`, and `hgatp` to `Bare` (`0`) if their active `MODE` is
    /// no longer supported under `self.max_paging_mode` (e.g., after a capability
    /// downgrade or state import).
    fn sanitize_satp_for_max_paging(&mut self) {
        if !self.satp_mode_supported(self.csrs.satp >> 60) {
            self.csrs.satp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_host_epoch = self.tlb_host_epoch.wrapping_add(1);
        }
        if !self.satp_mode_supported(self.csrs.vsatp >> 60) {
            self.csrs.vsatp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if !self.satp_mode_supported(self.csrs.hgatp >> 60) {
            self.csrs.hgatp = 0;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
    }

    /// Configures the maximum `satp.MODE` accepted by this CSR file, sanitizing
    /// `satp` back to `Bare` if its current `MODE` exceeds `mode`.
    pub fn set_max_paging_mode(&mut self, mode: crate::isa::MaxPagingMode) {
        self.capability_overrides.max_paging = Some(mode);
        if self.max_paging_mode != mode {
            self.max_paging_mode = mode;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        self.sanitize_satp_for_max_paging();
    }

    /// Configured PMP entry count (`0` = disabled/read-only-zero, `16` = 16 entries at `G=0`).
    #[inline]
    pub const fn pmp_entries(&self) -> crate::isa::PmpEntries {
        self.pmp_entries
    }

    /// Configures the number of hardware PMP entries (`Disabled` or `Sixteen`).
    ///
    /// Disabling PMP clears any stored `pmpcfg*`/`pmpaddr*` entries; changing the
    /// capability bumps `translation_epoch`/`pmp_epoch` and flags fast-cache invalidation.
    pub fn set_pmp_entries(&mut self, entries: crate::isa::PmpEntries) {
        self.capability_overrides.pmp_entries = Some(entries);
        if self.pmp_entries != entries {
            self.pmp_entries = entries;
            if !entries.is_enabled() {
                self.csrs.pmp = PmpBank::default();
            }
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        } else if !entries.is_enabled() {
            self.csrs.pmp = PmpBank::default();
        }
    }

    /// Returns a read-only view of the architectural 16-entry PMP CSR bank.
    #[inline]
    pub(crate) const fn pmp_bank(&self) -> &PmpBank {
        &self.csrs.pmp
    }

    /// Monotonic epoch incremented whenever `pmp_entries` or an active PMP CSR changes.
    #[inline]
    pub(crate) const fn pmp_epoch(&self) -> u64 {
        self.pmp_epoch
    }

    /// True when Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled.
    #[inline]
    pub const fn pointer_masking(&self) -> bool {
        self.pointer_masking
    }

    /// Configures the Pointer Masking capability (`Smnpm`/`Ssnpm`/`Supm`).
    ///
    /// Disabling clears `menvcfg.PMM` and `senvcfg.PMM` to `0` and bumps
    /// `translation_epoch`; any capability change bumps `translation_epoch`
    /// and latches fast-cache invalidation.
    pub fn set_pointer_masking(&mut self, enabled: bool) {
        self.capability_overrides.pointer_masking = Some(enabled);
        let pmm_nonzero = !enabled
            && ((self.csrs.menvcfg & envcfg::PMM) != 0
                || (self.csrs.senvcfg & envcfg::PMM) != 0
                || (self.csrs.henvcfg & envcfg::PMM) != 0
                || (self.csrs.hstatus & hstatus::HUPMM) != 0);
        if !enabled {
            self.csrs.menvcfg &= !envcfg::PMM;
            self.csrs.senvcfg &= !envcfg::PMM;
            self.csrs.henvcfg &= !envcfg::PMM;
            self.csrs.hstatus &= !hstatus::HUPMM;
        }
        if self.pointer_masking != enabled || pmm_nonzero {
            self.pointer_masking = enabled;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    #[inline]
    pub const fn svinval(&self) -> bool {
        self.svinval
    }

    /// Configures `Svinval` capability (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`).
    pub fn set_svinval(&mut self, enabled: bool) {
        self.capability_overrides.svinval = Some(enabled);
        if self.svinval != enabled {
            self.svinval = enabled;
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when `Svnapot` (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    #[inline]
    pub const fn svnapot(&self) -> bool {
        self.svnapot
    }

    /// Configures `Svnapot` capability, bumping `translation_epoch` and latching
    /// fast-cache invalidation when the capability changes.
    pub fn set_svnapot(&mut self, enabled: bool) {
        self.capability_overrides.svnapot = Some(enabled);
        if self.svnapot != enabled {
            self.svnapot = enabled;
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
            self.pending_fast_cache_invalidation = true;
        }
    }

    /// True when the `Svade` capability is enabled.
    pub const fn svade(&self) -> bool {
        self.svade
    }

    /// Builder helper enabling or disabling `Svade`.
    pub fn with_svade(mut self, enabled: bool) -> Self {
        self.set_svade(enabled);
        self
    }

    /// Enables or disables the `Svade` capability.
    pub fn set_svade(&mut self, enabled: bool) {
        self.capability_overrides.svade = Some(enabled);
        if self.svade != enabled {
            self.svade = enabled;
            self.invalidate_ad_translation();
        }
    }

    /// True when writable `ADUE` fields are implemented by `Svadu`.
    pub const fn svadu(&self) -> bool {
        self.svadu
    }

    /// Builder helper enabling or disabling `Svadu`.
    pub fn with_svadu(mut self, enabled: bool) -> Self {
        self.set_svadu(enabled);
        self
    }

    /// Enables or disables the `Svadu` capability and clears unsupported ADUE state.
    pub fn set_svadu(&mut self, enabled: bool) {
        self.capability_overrides.svadu = Some(enabled);
        let changed = self.svadu != enabled;
        self.svadu = enabled;
        if !enabled {
            self.csrs.menvcfg &= !envcfg::ADUE;
            self.csrs.henvcfg &= !envcfg::ADUE;
        }
        if changed {
            self.invalidate_ad_translation();
        }
    }

    fn invalidate_ad_translation(&mut self) {
        self.translation_epoch = self.translation_epoch.wrapping_add(1);
        self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        self.pending_fast_cache_invalidation = true;
    }

    /// `vs_stage` selects VS-stage; S-stage and G-stage use the machine control.
    pub(crate) fn hardware_ad_update(&self, vs_stage: bool) -> bool {
        if !self.svadu {
            return !self.svade;
        }
        self.csrs.menvcfg & envcfg::ADUE != 0
            && (!vs_stage || self.csrs.henvcfg & envcfg::ADUE != 0)
    }

    /// True when `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    #[inline]
    pub const fn ssstateen(&self) -> bool {
        self.ssstateen
    }

    #[inline]
    const fn mstateen0_writable_mask(&self) -> u64 {
        if self.has_custom_extension {
            stateen::MSTATEEN0_WRITABLE | stateen::C
        } else {
            stateen::MSTATEEN0_WRITABLE
        }
    }

    #[inline]
    const fn sstateen0_writable_mask(&self) -> u64 {
        if self.has_custom_extension {
            stateen::SSTATEEN0_WRITABLE | stateen::C
        } else {
            stateen::SSTATEEN0_WRITABLE
        }
    }

    /// Checks whether `ExtensionClass::Custom` state is accessible at `(privilege, virtualized)`
    /// under `Smstateen`/`Ssstateen` 1.0 (`mstateen0.C` / `hstateen0.C` / `sstateen0.C`).
    #[inline]
    pub(crate) fn check_custom_state_access(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
    ) -> Result<(), CsrError> {
        if !self.ssstateen {
            return Ok(());
        }
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        match (privilege, v) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.mstateen[0] & stateen::C) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.mstateen[0] & self.csrs.sstateen[0] & stateen::C) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.mstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else if (self.csrs.hstateen[0] & stateen::C) == 0 {
                    Err(CsrError::VirtualInstruction(addr))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.mstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else if (self.csrs.hstateen[0] & stateen::C) == 0 {
                    Err(CsrError::VirtualInstruction(addr))
                } else if (self.csrs.sstateen[0] & stateen::C) == 0 {
                    Err(CsrError::PrivilegeViolation(addr))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// True when `ExtensionClass::Custom` state is accessible at `privilege` (`V=0`)
    /// under `Smstateen`/`Ssstateen` 1.0 (`mstateen0.C` / `sstateen0.C`).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn custom_state_enabled_at(&self, privilege: PrivilegeMode) -> bool {
        self.check_custom_state_access(privilege, false, 0).is_ok()
    }

    /// Configures `Smstateen`/`Ssstateen` 1.0, sanitizing stateen CSRs against
    /// the target capability (clearing all stateen state when disabled, or
    /// re-legalizing imported values when enabled).
    pub fn set_ssstateen(&mut self, enabled: bool) {
        self.capability_overrides.ssstateen = Some(enabled);
        if enabled {
            let high_mask = if self.hypervisor { stateen::SE_HIGH } else { 0 };
            self.csrs.mstateen[0] &= self.mstateen0_writable_mask();
            self.csrs.mstateen[1] &= high_mask;
            self.csrs.mstateen[2] &= high_mask;
            self.csrs.mstateen[3] &= high_mask;
            if self.hypervisor {
                self.csrs.hstateen[0] &= self.mstateen0_writable_mask();
                for reg in self.csrs.hstateen.iter_mut().skip(1) {
                    *reg &= stateen::SE_HIGH;
                }
            } else {
                self.csrs.hstateen = [0; 4];
            }
            self.csrs.sstateen[0] &= self.sstateen0_writable_mask();
            self.csrs.sstateen[1] = 0;
            self.csrs.sstateen[2] = 0;
            self.csrs.sstateen[3] = 0;
            if !self.ssstateen {
                self.ssstateen = true;
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.csrs.mstateen != [0; 4]
                || self.csrs.hstateen != [0; 4]
                || self.csrs.sstateen != [0; 4];
            self.csrs.mstateen = [0; 4];
            self.csrs.hstateen = [0; 4];
            self.csrs.sstateen = [0; 4];
            if self.ssstateen || had_state {
                self.ssstateen = false;
                self.pending_fast_cache_invalidation = true;
            }
        }
        if self.hypervisor {
            self.sync_xs_sd();
        }
    }

    /// True when `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*`, `LCOFI`) is enabled.
    #[inline]
    pub const fn sscofpmf(&self) -> bool {
        self.sscofpmf
    }

    /// Configures `Sscofpmf` 1.0, sanitizing HPM/counteren/interrupt state against
    /// the target capability (clearing `mcountinhibit`, `mhpmcounter3..31`,
    /// `mhpmevent3..31`, bits `[31:3]` of `*counteren`, and bit 13 `LCOFI` in
    /// `mideleg`/`mie`/`mip` when disabled).
    pub fn set_sscofpmf(&mut self, enabled: bool) {
        self.capability_overrides.sscofpmf = Some(enabled);
        if enabled {
            self.csrs.mcountinhibit &= MCOUNTINHIBIT_MASK;
            self.csrs.mcounteren &= COUNTEREN_MASK_SSCOFPMF;
            self.csrs.scounteren &= COUNTEREN_MASK_SSCOFPMF;
            self.csrs.hcounteren &= COUNTEREN_MASK_SSCOFPMF;
            let ev_mask = self.writable_mhpmevent_mask();
            for ev in &mut self.csrs.mhpmevent {
                *ev &= ev_mask;
            }
            if !self.sscofpmf {
                self.sscofpmf = true;
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.csrs.mcountinhibit != 0
                || self.csrs.mhpmcounter.iter().any(|&v| v != 0)
                || self.csrs.mhpmevent.iter().any(|&v| v != 0)
                || (self.csrs.mcounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.scounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.hcounteren & !COUNTEREN_MASK) != 0
                || (self.csrs.mideleg & LCOFI_BIT) != 0
                || (self.csrs.mie & LCOFI_BIT) != 0
                || (self.csrs.mip & LCOFI_BIT) != 0;
            self.csrs.mcountinhibit = 0;
            self.csrs.mhpmcounter = [0; 29];
            self.csrs.mhpmevent = [0; 29];
            self.csrs.mcounteren &= COUNTEREN_MASK;
            self.csrs.scounteren &= COUNTEREN_MASK;
            self.csrs.hcounteren &= COUNTEREN_MASK;
            self.csrs.mideleg &= !LCOFI_BIT;
            self.csrs.mie &= !LCOFI_BIT;
            self.csrs.mip &= !LCOFI_BIT;
            if self.sscofpmf || had_state {
                self.sscofpmf = false;
                self.pending_fast_cache_invalidation = true;
            }
        }
    }

    /// True when `H` Hypervisor 1.0 (`V` state, `h*`/`vs*` CSRs) is enabled.
    #[inline]
    pub const fn hypervisor(&self) -> bool {
        self.hypervisor
    }

    /// True when virtualization mode `V = 1` (VS/VU-mode) is currently active.
    #[inline]
    pub const fn virtualized(&self) -> bool {
        self.virtualized
    }

    /// Sets virtualization mode `V` (forced `false` when `!hypervisor` or `privilege == Machine`).
    #[inline]
    pub(crate) fn set_virtualized(&mut self, virtualized: bool) {
        self.virtualized =
            self.hypervisor && self.privilege != PrivilegeMode::Machine && virtualized;
    }

    /// Configures `H` Hypervisor 1.0 capability, updating `misa.H` and sanitizing
    /// all `h*`, `vs*`, and M-mode hypervisor CSRs (`mstatus.MPV`/`GVA`, `mtval2`,
    /// `mtinst`, `mideleg[2,6,10]`, `mstateen1..3`, `mhpmevent` `VSINH`/`VUINH`).
    pub fn set_hypervisor(&mut self, enabled: bool) {
        self.capability_overrides.hypervisor = Some(enabled);
        let was_hypervisor = self.hypervisor;
        if enabled {
            self.hypervisor = true;
            if self.privilege == PrivilegeMode::Machine {
                self.virtualized = false;
            }
            self.csrs.misa = self.effective_misa();
            self.csrs.mstatus = self.legal_mstatus(self.csrs.mstatus, self.csrs.mstatus);
            self.csrs.medeleg &= self.writable_medeleg_mask();
            self.csrs.mideleg = (self.csrs.mideleg & self.writable_supervisor_interrupts())
                | VIRTUAL_SUPERVISOR_INTERRUPTS;
            self.csrs.hstatus = self.legal_hstatus(0, self.csrs.hstatus);
            self.csrs.hedeleg &= HEDELEG_MASK;
            self.csrs.hideleg &= VIRTUAL_SUPERVISOR_INTERRUPTS;
            self.csrs.hcounteren &= self.writable_counteren_mask();
            self.csrs.hvip &= VIRTUAL_SUPERVISOR_INTERRUPTS;
            self.csrs.henvcfg = self.sanitize_henvcfg(self.csrs.henvcfg);
            self.csrs.hgatp = self.legal_hgatp(self.csrs.hgatp, self.csrs.hgatp);
            self.csrs.vsstatus = self.legal_vsstatus(self.csrs.vsstatus, self.csrs.vsstatus);
            self.csrs.vstvec = self.legal_tvec(self.csrs.vstvec, self.csrs.vstvec);
            self.csrs.vsepc &= self.epc_mask();
            self.csrs.vsatp = self.legal_satp(self.csrs.vsatp, self.csrs.vsatp);
            let saved_ssstateen = self.capability_overrides.ssstateen;
            let saved_sscofpmf = self.capability_overrides.sscofpmf;
            self.set_ssstateen(self.ssstateen);
            self.set_sscofpmf(self.sscofpmf);
            self.capability_overrides.ssstateen = saved_ssstateen;
            self.capability_overrides.sscofpmf = saved_sscofpmf;
            if !was_hypervisor {
                self.translation_epoch = self.translation_epoch.wrapping_add(1);
                self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
                self.pending_fast_cache_invalidation = true;
            }
        } else {
            let had_state = self.virtualized
                || (self.csrs.mstatus & (mstatus::MPV | mstatus::GVA)) != 0
                || self.csrs.mtinst != 0
                || self.csrs.mtval2 != 0
                || (self.csrs.medeleg & !MEDELEG_MASK) != 0
                || (self.csrs.mideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || (self.csrs.mie & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || (self.csrs.mip & VIRTUAL_SUPERVISOR_INTERRUPTS) != 0
                || self.csrs.hstatus != hstatus::RESET
                || self.csrs.hedeleg != 0
                || self.csrs.hideleg != 0
                || self.csrs.htimedelta != 0
                || self.csrs.hcounteren != 0
                || self.csrs.henvcfg != 0
                || self.csrs.hstateen != [0; 4]
                || self.csrs.htval != 0
                || self.csrs.hvip != 0
                || self.csrs.htinst != 0
                || self.csrs.hgatp != 0
                || self.csrs.vsstatus != mstatus::UXL_2
                || self.csrs.vstvec != 0
                || self.csrs.vsscratch != 0
                || self.csrs.vsepc != 0
                || self.csrs.vscause != 0
                || self.csrs.vstval != 0
                || self.csrs.vsatp != 0
                || self.csrs.vstimecmp != u64::MAX
                || self.csrs.mstateen[1..4].iter().any(|&v| v != 0)
                || self
                    .csrs
                    .mhpmevent
                    .iter()
                    .any(|&v| (v & (mhpmevent::VSINH | mhpmevent::VUINH)) != 0);
            self.hypervisor = false;
            self.virtualized = false;
            self.csrs.misa = self.effective_misa();
            self.csrs.mstatus = self.legal_mstatus(self.csrs.mstatus, self.csrs.mstatus);
            self.csrs.mtinst = 0;
            self.csrs.mtval2 = 0;
            self.csrs.medeleg &= MEDELEG_MASK;
            let sup_int_mask = self.writable_supervisor_interrupts();
            self.csrs.mideleg &= sup_int_mask;
            self.csrs.mie &= sup_int_mask | MACHINE_LINE_BITS;
            self.csrs.mip &= sup_int_mask | MACHINE_LINE_BITS;
            self.csrs.hstatus = hstatus::RESET;
            self.csrs.hedeleg = 0;
            self.csrs.hideleg = 0;
            self.csrs.htimedelta = 0;
            self.csrs.hcounteren = 0;
            self.csrs.henvcfg = 0;
            self.csrs.hstateen = [0; 4];
            self.csrs.htval = 0;
            self.csrs.hvip = 0;
            self.csrs.htinst = 0;
            self.csrs.hgatp = 0;
            self.csrs.vsstatus = mstatus::UXL_2;
            self.csrs.vstvec = 0;
            self.csrs.vsscratch = 0;
            self.csrs.vsepc = 0;
            self.csrs.vscause = 0;
            self.csrs.vstval = 0;
            self.csrs.vsatp = 0;
            self.csrs.vstimecmp = u64::MAX;
            let saved_ssstateen = self.capability_overrides.ssstateen;
            let saved_sscofpmf = self.capability_overrides.sscofpmf;
            self.set_ssstateen(self.ssstateen);
            self.set_sscofpmf(self.sscofpmf);
            self.capability_overrides.ssstateen = saved_ssstateen;
            self.capability_overrides.sscofpmf = saved_sscofpmf;
            if was_hypervisor || had_state {
                self.translation_epoch = self.translation_epoch.wrapping_add(1);
                self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
                self.pending_fast_cache_invalidation = true;
            }
        }
    }

    #[inline]
    pub(crate) const fn mcountinhibit(&self) -> u64 {
        self.csrs.mcountinhibit
    }

    /// True when `Sscofpmf` is enabled and an uninhibited HPM counter (`3..=31`)
    /// is actively counting `EVENT_FENCE` in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn has_active_event_fence_hpm(&self) -> bool {
        if !self.sscofpmf {
            return false;
        }
        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && self.virtualized;
        let inhibit_bit = match (self.privilege, v) {
            (PrivilegeMode::Machine, _) => mhpmevent::MINH,
            (PrivilegeMode::Supervisor, false) => mhpmevent::SINH,
            (PrivilegeMode::User, false) => mhpmevent::UINH,
            (PrivilegeMode::Supervisor, true) => mhpmevent::VSINH,
            (PrivilegeMode::User, true) => mhpmevent::VUINH,
        };
        for i in 0..29 {
            let counter_num = 3 + i;
            if ((self.csrs.mcountinhibit >> counter_num) & 1) != 0 {
                continue;
            }
            let ev = self.csrs.mhpmevent[i];
            if (ev & mhpmevent::EVENT_MASK) == mhpmevent::EVENT_FENCE && (ev & inhibit_bit) == 0 {
                return true;
            }
        }
        false
    }

    /// Record one architectural HPM event occurrence in `(privilege, virtualized)` for all
    /// matching uninhibited `mhpmcounter3..31` registers, latching `mhpmevent.OF`
    /// and `mip.LCOFIP` on a `0xFFFF_FFFF_FFFF_FFFF -> 0` wrap when `OF` was 0.
    pub(crate) fn record_hpm_event_in_mode(
        &mut self,
        event: u64,
        privilege: PrivilegeMode,
        virtualized: bool,
    ) {
        if !self.sscofpmf || event == mhpmevent::EVENT_NONE {
            return;
        }
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        let inhibit_bit = match (privilege, v) {
            (PrivilegeMode::Machine, _) => mhpmevent::MINH,
            (PrivilegeMode::Supervisor, false) => mhpmevent::SINH,
            (PrivilegeMode::User, false) => mhpmevent::UINH,
            (PrivilegeMode::Supervisor, true) => mhpmevent::VSINH,
            (PrivilegeMode::User, true) => mhpmevent::VUINH,
        };
        for i in 0..29 {
            let counter_num = 3 + i;
            if ((self.csrs.mcountinhibit >> counter_num) & 1) != 0 {
                continue;
            }
            let ev = self.csrs.mhpmevent[i];
            if (ev & mhpmevent::EVENT_MASK) != event || (ev & inhibit_bit) != 0 {
                continue;
            }
            let old_val = self.csrs.mhpmcounter[i];
            let (new_val, overflowed) = old_val.overflowing_add(1);
            self.csrs.mhpmcounter[i] = new_val;
            if let Some(writes) = &mut self.observed_writes {
                writes.push(CsrAccess {
                    addr: machine::MHPMCOUNTER3 + i as u16,
                    old_value: Some(old_val),
                    new_value: new_val,
                    wrote: true,
                });
            }
            if overflowed && (ev & mhpmevent::OF) == 0 {
                let new_ev = ev | mhpmevent::OF;
                self.csrs.mhpmevent[i] = new_ev;
                let old_mip = self.mip();
                self.csrs.mip |= LCOFI_BIT;
                let new_mip = self.mip();
                if let Some(writes) = &mut self.observed_writes {
                    writes.push(CsrAccess {
                        addr: machine::MHPMEVENT3 + i as u16,
                        old_value: Some(ev),
                        new_value: new_ev,
                        wrote: true,
                    });
                    writes.push(CsrAccess {
                        addr: machine::MIP,
                        old_value: Some(old_mip),
                        new_value: new_mip,
                        wrote: true,
                    });
                }
            }
        }
    }

    /// Compatibility wrapper recording an HPM event in `(privilege, false)`.
    #[allow(dead_code)]
    pub(crate) fn record_hpm_event(&mut self, event: u64, privilege: PrivilegeMode) {
        self.record_hpm_event_in_mode(event, privilege, false);
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for explicit data
    /// accesses at `data_priv` (Pointer Masking Spec §17.1.2.6 disables pointer
    /// masking whenever `mstatus.MXR = 1`, including in Bare mode).
    #[cfg(test)]
    #[inline]
    pub(crate) fn effective_data_pmlen(&self, data_priv: PrivilegeMode) -> u8 {
        self.effective_data_pmlen_in_mode(data_priv, self.virtualized)
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for `hlv.*`/`hlvx.*`/`hsv.*`
    /// executing at `current_priv` (Pointer Masking Spec §17.1.3 / Sail `0.17.1`:
    /// `SPVP=1` accesses as VS and always uses `henvcfg.PMM`; `SPVP=0` accesses as VU and
    /// uses `hstatus.HUPMM` in U-mode or `senvcfg.PMM` in M/HS-mode; disabled when
    /// `mstatus.MXR == 1 || vsstatus.MXR == 1`).
    #[inline]
    pub(crate) fn effective_hlv_pmlen(&self, current_priv: PrivilegeMode) -> u8 {
        if !self.pointer_masking
            || (self.csrs.mstatus & mstatus::MXR) != 0
            || (self.csrs.vsstatus & mstatus::MXR) != 0
        {
            return 0;
        }
        let spvp_priv = if (self.csrs.hstatus & hstatus::SPVP) != 0 {
            PrivilegeMode::Supervisor
        } else {
            PrivilegeMode::User
        };
        if current_priv == PrivilegeMode::User && spvp_priv == PrivilegeMode::User {
            let pmm = (self.csrs.hstatus & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT;
            return envcfg::pmm_to_pmlen(pmm);
        }
        self.effective_data_pmlen_in_mode(spvp_priv, true)
    }

    /// Effective pointer-masking `PMLEN` (`0`, `7`, or `16`) for explicit data
    /// accesses at `(data_priv, effective_v)`.
    #[inline]
    pub(crate) fn effective_data_pmlen_in_mode(
        &self,
        data_priv: PrivilegeMode,
        effective_v: bool,
    ) -> u8 {
        let v = self.hypervisor && effective_v;
        if !self.pointer_masking
            || (self.csrs.mstatus & mstatus::MXR) != 0
            || (v && (self.csrs.vsstatus & mstatus::MXR) != 0)
        {
            return 0;
        }
        let pmm = match (data_priv, v) {
            (PrivilegeMode::Machine, _) => return 0,
            (PrivilegeMode::Supervisor, false) => {
                (self.csrs.menvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT
            }
            (PrivilegeMode::Supervisor, true) => {
                (self.csrs.henvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT
            }
            (PrivilegeMode::User, _) => (self.csrs.senvcfg & envcfg::PMM) >> envcfg::PMM_SHIFT,
        };
        envcfg::pmm_to_pmlen(pmm)
    }

    /// `mstatus` fields software can change in the selected profile.
    fn writable_mstatus(&self) -> u64 {
        let mut mask = match (self.hypervisor, self.fp_enabled) {
            (true, true) => mstatus::WRITABLE_H_FP,
            (true, false) => mstatus::WRITABLE_H,
            (false, true) => mstatus::WRITABLE_FP,
            (false, false) => mstatus::WRITABLE,
        };
        if self.has_vector_vs() {
            mask |= mstatus::VS;
        }
        mask
    }

    /// `sstatus` fields software can change in the selected profile.
    fn writable_sstatus(&self) -> u64 {
        let mut mask = if self.fp_enabled {
            mstatus::SSTATUS_WRITABLE_FP
        } else {
            mstatus::SSTATUS_WRITABLE
        };
        if self.has_vector_vs() {
            mask |= mstatus::VS;
        }
        mask
    }

    /// The mask `mepc` and `sepc` apply to a written value (contract D5).
    fn epc_mask(&self) -> u64 {
        if self.epc_ialign32 {
            !0b11
        } else {
            !0b1
        }
    }

    /// Publish the platform `mtime` for this instruction's `time` read.
    pub(crate) fn set_time(&mut self, mtime: u64) {
        self.time = mtime;
    }

    #[inline]
    pub(crate) fn set_machine_interrupt_lines(&mut self, msip: bool, mtip: bool, meip: bool) {
        let lines = (u64::from(msip) << 3) | (u64::from(mtip) << 7) | (u64::from(meip) << 11);
        self.csrs.mip = (self.csrs.mip & !MACHINE_LINE_BITS) | lines;
    }

    /// Publish the supervisor context's presented line. A later `mip` read ORs
    /// this into SEIP without changing the software-writable bit.
    pub(crate) fn set_seip_external(&mut self, level: bool) {
        self.seip_external = level;
    }

    /// Return whether `addr` is a register that always reads zero and
    /// ignores writes in this configuration.
    fn is_read_only_zero(&self, addr: u16) -> bool {
        match addr {
            // Even pmpcfg0..pmpcfg14; odd numbers do not exist on RV64.
            0x3A0..=0x3AE if addr.is_multiple_of(2) => {
                !self.pmp_entries.is_enabled()
                    || (addr != machine::PMPCFG0 && addr != machine::PMPCFG2)
            }
            // pmpaddr0..pmpaddr63
            0x3B0..=0x3EF => !self.pmp_entries.is_enabled() || addr > machine::PMPADDR15,
            // mhpmcounter3..mhpmcounter31, mhpmevent3..mhpmevent31, mcountinhibit are
            // read-only zero unless `Sscofpmf` is enabled; machine IDs are always RO0.
            0xB03..=0xB1F | 0x323..=0x33F | machine::MCOUNTINHIBIT => !self.sscofpmf,
            hypervisor::HGEIE | hypervisor::HGEIP => self.hypervisor,
            machine::MVENDORID | machine::MARCHID | machine::MIMPID | machine::MCONFIGPTR => true,
            _ => false,
        }
    }

    #[inline]
    fn hs_supervisor_interrupt_mask(&self) -> u64 {
        if self.sscofpmf {
            SUPERVISOR_INTERRUPTS | LCOFI_BIT
        } else {
            SUPERVISOR_INTERRUPTS
        }
    }

    #[inline]
    fn writable_supervisor_interrupts(&self) -> u64 {
        let mut mask = self.hs_supervisor_interrupt_mask();
        if self.hypervisor {
            mask |= VIRTUAL_SUPERVISOR_INTERRUPTS;
        }
        mask
    }

    #[inline]
    fn writable_medeleg_mask(&self) -> u64 {
        if self.hypervisor {
            MEDELEG_MASK_HYPERVISOR
        } else {
            MEDELEG_MASK
        }
    }

    #[inline]
    fn writable_mhpmevent_mask(&self) -> u64 {
        if self.hypervisor {
            mhpmevent::WRITABLE_H
        } else {
            mhpmevent::WRITABLE
        }
    }

    #[inline]
    fn legal_mideleg(&self, value: u64) -> u64 {
        let mask = self.writable_supervisor_interrupts();
        if self.hypervisor {
            (value & mask) | VIRTUAL_SUPERVISOR_INTERRUPTS
        } else {
            value & mask
        }
    }

    #[inline]
    fn resolve_csr_addr(&self, virtualized: bool, addr: u16) -> u16 {
        if !virtualized {
            return addr;
        }
        match addr {
            supervisor::SSTATUS => virtualization::VSSTATUS,
            supervisor::SIE => virtualization::VSIE,
            supervisor::STVEC => virtualization::VSTVEC,
            supervisor::SSCRATCH => virtualization::VSSCRATCH,
            supervisor::SEPC => virtualization::VSEPC,
            supervisor::SCAUSE => virtualization::VSCAUSE,
            supervisor::STVAL => virtualization::VSTVAL,
            supervisor::SIP => virtualization::VSIP,
            supervisor::STIMECMP => virtualization::VSTIMECMP,
            supervisor::SATP => virtualization::VSATP,
            _ => addr,
        }
    }

    #[inline]
    fn is_implemented_hypervisor_or_vs_csr(&self, addr: u16) -> bool {
        if !self.hypervisor {
            return false;
        }
        matches!(
            addr,
            hypervisor::HSTATUS
                | hypervisor::HEDELEG
                | hypervisor::HIDELEG
                | hypervisor::HIE
                | hypervisor::HTIMEDELTA
                | hypervisor::HCOUNTEREN
                | hypervisor::HGEIE
                | hypervisor::HENVCFG
                | hypervisor::HTVAL
                | hypervisor::HIP
                | hypervisor::HVIP
                | hypervisor::HTINST
                | hypervisor::HGATP
                | hypervisor::HGEIP
                | virtualization::VSSTATUS
                | virtualization::VSIE
                | virtualization::VSTVEC
                | virtualization::VSSCRATCH
                | virtualization::VSEPC
                | virtualization::VSCAUSE
                | virtualization::VSTVAL
                | virtualization::VSIP
                | virtualization::VSTIMECMP
                | virtualization::VSATP
        ) || (self.ssstateen && (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr))
    }

    #[inline]
    fn is_implemented_s_csr(&self, addr: u16) -> bool {
        matches!(
            addr,
            supervisor::SSTATUS
                | supervisor::SIE
                | supervisor::STVEC
                | supervisor::SCOUNTEREN
                | supervisor::SENVCFG
                | supervisor::SSCRATCH
                | supervisor::SEPC
                | supervisor::SCAUSE
                | supervisor::STVAL
                | supervisor::SIP
                | supervisor::STIMECMP
                | supervisor::SATP
        ) || (self.ssstateen && (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr))
            || (self.sscofpmf && addr == supervisor::SCOUNTOVF)
    }

    #[inline]
    fn mip_software_bits(&self) -> u64 {
        if self.hypervisor {
            self.csrs.mip | (self.csrs.hvip & VSSI_BIT)
        } else {
            self.csrs.mip
        }
    }

    #[inline]
    fn writable_counteren_mask(&self) -> u64 {
        if self.sscofpmf {
            COUNTEREN_MASK_SSCOFPMF
        } else {
            COUNTEREN_MASK
        }
    }

    fn scountovf_of_mask(&self) -> u64 {
        let mut mask = 0u64;
        for (i, &ev) in self.csrs.mhpmevent.iter().enumerate() {
            if (ev & mhpmevent::OF) != 0 {
                mask |= 1u64 << (i + 3);
            }
        }
        mask
    }

    #[inline]
    fn is_pmp_csr(&self, addr: u16) -> bool {
        self.pmp_entries.is_enabled()
            && matches!(
                addr,
                machine::PMPCFG0 | machine::PMPCFG2 | machine::PMPADDR0..=machine::PMPADDR15
            )
    }

    #[inline]
    fn stored(&self, addr: u16) -> u64 {
        self.csrs.get(addr).unwrap_or(0)
    }

    /// Architectural value at `addr` observed from `(privilege, virtualized)`, or
    /// `None` when the address does not exist. Applies no privilege-trap check.
    fn view_at_mode(&self, privilege: PrivilegeMode, virtualized: bool, addr: u16) -> Option<u64> {
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        let resolved = self.resolve_csr_addr(v, addr);
        if ((resolved >> 8) & 0b11) == 0b10 && !self.is_implemented_hypervisor_or_vs_csr(resolved) {
            return None;
        }
        if !self.hypervisor && matches!(resolved, machine::MTINST | machine::MTVAL2) {
            return None;
        }
        match resolved {
            supervisor::SSTATUS => Some(self.csrs.mstatus & mstatus::SSTATUS_VIEW),
            virtualization::VSSTATUS => Some(self.csrs.vsstatus & mstatus::SSTATUS_VIEW),
            supervisor::SIE => {
                Some(self.csrs.mie & self.csrs.mideleg & self.hs_supervisor_interrupt_mask())
            }
            // The external SEIP line is part of `mip`.
            supervisor::SIP => {
                Some(self.mip() & self.csrs.mideleg & self.hs_supervisor_interrupt_mask())
            }
            hypervisor::HIE => Some(self.csrs.mie & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HIP => Some(self.mip() & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HVIP => Some(self.csrs.hvip & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HENVCFG => {
                let mask = !envcfg::HENVCFG_GATED | self.csrs.menvcfg;
                Some(self.csrs.henvcfg & mask)
            }
            hypervisor::HSTATEEN0 => self.ssstateen.then(|| {
                self.csrs.hstateen[0] & self.csrs.mstateen[0] & self.mstateen0_writable_mask()
            }),
            hypervisor::HSTATEEN1..=hypervisor::HSTATEEN3 => self.ssstateen.then(|| {
                let idx = (resolved - hypervisor::HSTATEEN0) as usize;
                self.csrs.hstateen[idx] & self.csrs.mstateen[idx] & stateen::SE_HIGH
            }),
            virtualization::VSIE => {
                Some((self.csrs.mie & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1)
            }
            virtualization::VSIP => {
                Some((self.mip() & self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS) >> 1)
            }
            machine::MIP => Some(self.mip()),
            unprivileged::CYCLE => Some(self.csrs.mcycle),
            unprivileged::TIME => Some(if v {
                self.time.wrapping_add(self.csrs.htimedelta)
            } else {
                self.time
            }),
            unprivileged::INSTRET => Some(self.csrs.minstret),
            unprivileged::HPMCOUNTER3..=unprivileged::HPMCOUNTER31 => self
                .sscofpmf
                .then(|| self.csrs.mhpmcounter[(resolved - unprivileged::HPMCOUNTER3) as usize]),
            supervisor::SCOUNTOVF => self.sscofpmf.then(|| {
                let of = self.scountovf_of_mask();
                match (privilege, v) {
                    (PrivilegeMode::Machine, _) => of,
                    (PrivilegeMode::Supervisor, false) => of & self.csrs.mcounteren,
                    (PrivilegeMode::Supervisor, true) => {
                        of & self.csrs.mcounteren & self.csrs.hcounteren
                    }
                    (PrivilegeMode::User, _) => 0,
                }
            }),
            machine::MSTATEEN0 => self.ssstateen.then_some(self.csrs.mstateen[0]),
            machine::MSTATEEN1..=machine::MSTATEEN3 => self.ssstateen.then(|| {
                if self.hypervisor {
                    self.csrs.mstateen[(resolved - machine::MSTATEEN0) as usize]
                } else {
                    0
                }
            }),
            supervisor::SSTATEEN0 => self.ssstateen.then(|| {
                let mut val =
                    self.csrs.sstateen[0] & self.csrs.mstateen[0] & self.sstateen0_writable_mask();
                if v {
                    val &= self.csrs.hstateen[0];
                }
                val
            }),
            supervisor::SSTATEEN1..=supervisor::SSTATEEN3 => self.ssstateen.then_some(0),
            _ if self.is_read_only_zero(resolved) => Some(0),
            _ => self.csrs.get(resolved),
        }
    }

    /// Architectural value at `addr` observed from `privilege`, or `None` when
    /// the address does not exist. Applies no privilege-trap check.
    #[allow(dead_code)]
    fn view_at(&self, privilege: PrivilegeMode, addr: u16) -> Option<u64> {
        self.view_at_mode(privilege, false, addr)
    }

    /// Architectural value at `addr`, or `None` when the address does not
    /// exist.  This applies no privilege check.
    fn view(&self, addr: u16) -> Option<u64> {
        self.view_at_mode(self.privilege, self.virtualized, addr)
    }

    fn legal_tvec(&self, old: u64, value: u64) -> u64 {
        let mode = if value & 0b11 <= 1 {
            value & 0b11
        } else {
            old & 0b11
        };
        (value & !0b11) | mode
    }

    fn legal_satp(&self, old: u64, value: u64) -> u64 {
        use crate::isa::MaxPagingMode;
        let supported = match value >> 60 {
            SATP_MODE_BARE | SATP_MODE_SV39 => true,
            SATP_MODE_SV48 => self.max_paging_mode >= MaxPagingMode::Sv48,
            SATP_MODE_SV57 => self.max_paging_mode >= MaxPagingMode::Sv57,
            _ => false,
        };
        if supported {
            value & !SATP_ASID_MASK
        } else {
            old
        }
    }

    fn legal_hgatp(&self, old: u64, value: u64) -> u64 {
        use crate::isa::MaxPagingMode;
        let supported = match value >> 60 {
            HGATP_MODE_BARE | HGATP_MODE_SV39X4 => true,
            HGATP_MODE_SV48X4 => self.max_paging_mode >= MaxPagingMode::Sv48,
            HGATP_MODE_SV57X4 => self.max_paging_mode >= MaxPagingMode::Sv57,
            _ => false,
        };
        let mode = if supported {
            value & (0xFu64 << 60)
        } else {
            old & (0xFu64 << 60)
        };
        let vmid = value & HGATP_VMID_MASK;
        let ppn = value & HGATP_PPN_ALIGN_MASK;
        mode | vmid | ppn
    }

    fn legal_hstatus(&self, old: u64, value: u64) -> u64 {
        let writable = if self.pointer_masking {
            hstatus::WRITABLE | hstatus::HUPMM
        } else {
            hstatus::WRITABLE
        };
        let mut next = (value & writable) | hstatus::RESET;
        if self.pointer_masking && ((value & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT) == 0b01 {
            let retained = if ((old & hstatus::HUPMM) >> hstatus::HUPMM_SHIFT) == 0b01 {
                0
            } else {
                old & hstatus::HUPMM
            };
            next = (next & !hstatus::HUPMM) | retained;
        }
        next
    }

    fn menvcfg_capability_mask(&self) -> u64 {
        let mut mask = if self.rva23_scalar {
            envcfg::MENVCFG_WRITABLE | envcfg::CBO_MASK | envcfg::PBMTE
        } else {
            envcfg::MENVCFG_WRITABLE
        };
        if self.pointer_masking {
            mask |= envcfg::PMM;
        }
        if self.svadu {
            mask |= envcfg::ADUE;
        }
        mask
    }

    fn sanitize_henvcfg(&self, value: u64) -> u64 {
        let mut next = value & self.menvcfg_capability_mask();
        if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
            next &= !envcfg::CBIE;
        }
        if self.pointer_masking && ((next & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
            next &= !envcfg::PMM;
        }
        next
    }

    fn legal_henvcfg(&self, old: u64, value: u64) -> u64 {
        // These fields are read-only zero while their corresponding menvcfg bits are zero.
        let mask = self.menvcfg_capability_mask() & (!envcfg::HENVCFG_GATED | self.csrs.menvcfg);
        let mut next = value & mask;
        if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
            next &= !envcfg::CBIE;
        }
        if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
            next = (next & !envcfg::PMM) | (old & envcfg::PMM);
        }
        next
    }

    fn legal_vsstatus(&self, _old: u64, value: u64) -> u64 {
        let next = value & self.writable_sstatus();
        let guest_xs = self.guest_xs_bits();
        let xs_bits = u64::from(guest_xs & 0b11) << mstatus::XS_SHIFT;
        next | mstatus::UXL_2
            | xs_bits
            | Self::sd_field(self.fp_enabled, self.has_vector_vs(), next, guest_xs)
    }

    /// Legalize a write of `value` through `addr` in `virtualized` context.
    /// Returns the backing register and the value it holds after the write.
    fn legalize_mode(&self, virtualized: bool, addr: u16, value: u64) -> (u16, u64) {
        let resolved = self.resolve_csr_addr(virtualized, addr);
        let old = self.stored(resolved);
        let sup_int_mask = self.writable_supervisor_interrupts();
        match resolved {
            machine::MSTATUS => (machine::MSTATUS, self.legal_mstatus(old, value)),
            supervisor::SSTATUS => {
                let current = self.stored(machine::MSTATUS);
                let writable = self.writable_sstatus();
                let merged = (current & !writable) | (value & writable);
                (machine::MSTATUS, self.legal_mstatus(current, merged))
            }
            virtualization::VSSTATUS => {
                let current = self.stored(virtualization::VSSTATUS);
                let writable = self.writable_sstatus();
                let merged = (current & !writable) | (value & writable);
                (
                    virtualization::VSSTATUS,
                    self.legal_vsstatus(current, merged),
                )
            }
            // No extension can be disabled, and none can be enabled.
            machine::MISA => (resolved, old),
            // Writable trap delegation (ADR-0004 2026-12-08 OS Boot amendment).
            machine::MEDELEG => (resolved, value & self.writable_medeleg_mask()),
            machine::MIDELEG => (resolved, self.legal_mideleg(value)),
            hypervisor::HSTATUS => (hypervisor::HSTATUS, self.legal_hstatus(old, value)),
            hypervisor::HEDELEG => (hypervisor::HEDELEG, value & HEDELEG_MASK),
            hypervisor::HIDELEG => (hypervisor::HIDELEG, value & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HIE => {
                let current = self.stored(machine::MIE);
                (
                    machine::MIE,
                    (current & !VIRTUAL_SUPERVISOR_INTERRUPTS)
                        | (value & VIRTUAL_SUPERVISOR_INTERRUPTS),
                )
            }
            hypervisor::HGEIE => (hypervisor::HGEIE, 0),
            hypervisor::HIP => {
                let current = self.stored(hypervisor::HVIP);
                (hypervisor::HVIP, (current & !VSSI_BIT) | (value & VSSI_BIT))
            }
            hypervisor::HVIP => (hypervisor::HVIP, value & VIRTUAL_SUPERVISOR_INTERRUPTS),
            hypervisor::HENVCFG => (hypervisor::HENVCFG, self.legal_henvcfg(old, value)),
            hypervisor::HGATP => (hypervisor::HGATP, self.legal_hgatp(old, value)),
            hypervisor::HSTATEEN0 => (
                hypervisor::HSTATEEN0,
                value & self.mstateen0_writable_mask() & self.csrs.mstateen[0],
            ),
            hypervisor::HSTATEEN1..=hypervisor::HSTATEEN3 => {
                let idx = (resolved - hypervisor::HSTATEEN0) as usize;
                (resolved, value & stateen::SE_HIGH & self.csrs.mstateen[idx])
            }
            virtualization::VSIE => {
                let deleg = self.csrs.hideleg & VIRTUAL_SUPERVISOR_INTERRUPTS;
                let current = self.stored(machine::MIE);
                (machine::MIE, (current & !deleg) | ((value << 1) & deleg))
            }
            virtualization::VSIP => {
                let deleg = self.csrs.hideleg & VSSI_BIT;
                let current = self.stored(hypervisor::HVIP);
                (
                    hypervisor::HVIP,
                    (current & !deleg) | ((value << 1) & deleg),
                )
            }
            // Writable counter-enable bits (`CY`, `TM`, `IR`, plus `HPM3..31` with `Sscofpmf`).
            machine::MCOUNTEREN | supervisor::SCOUNTEREN | hypervisor::HCOUNTEREN => {
                (resolved, value & self.writable_counteren_mask())
            }
            machine::MCOUNTINHIBIT => (resolved, value & MCOUNTINHIBIT_MASK),
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                (resolved, value & self.writable_mhpmevent_mask())
            }
            machine::MSTATEEN0 => (resolved, value & self.mstateen0_writable_mask()),
            machine::MSTATEEN1..=machine::MSTATEEN3 => (
                resolved,
                value
                    & if self.hypervisor {
                        stateen::SE_HIGH
                    } else {
                        stateen::MSTATEEN_HIGH_WRITABLE
                    },
            ),
            supervisor::SSTATEEN0 => {
                let mut mask = self.sstateen0_writable_mask() & self.csrs.mstateen[0];
                if virtualized {
                    mask &= self.csrs.hstateen[0];
                }
                (resolved, value & mask)
            }
            supervisor::SSTATEEN1..=supervisor::SSTATEEN3 => (resolved, 0),
            machine::MIE => (resolved, value & (sup_int_mask | MACHINE_LINE_BITS)),
            machine::MIP => {
                // While Sstc is active (`menvcfg.STCE == 1`), `mip.STIP` is
                // read-only and driven solely by `time >= stimecmp` (Sstc §2.1).
                // `mip.VSTIP` and `mip.VSEIP` are also read-only in `mip`.
                let mut writable = if self.sstc_enabled() {
                    sup_int_mask & !STIP_BIT
                } else {
                    sup_int_mask
                };
                if self.hypervisor {
                    writable &= !(VSTI_BIT | VSEI_BIT);
                }
                let prev = self.mip_software_bits();
                (resolved, (value & writable) | (prev & !writable))
            }
            supervisor::SIE => {
                let delegated = self.stored(machine::MIDELEG) & self.hs_supervisor_interrupt_mask();
                let current = self.stored(machine::MIE);
                (machine::MIE, (current & !delegated) | (value & delegated))
            }
            supervisor::SIP => {
                // Privileged Spec §4.1.3 & Sscofpmf: `SSIP` (bit 1) and (when Sscofpmf is
                // enabled) `LCOFIP` (bit 13) are writable via `sip` when delegated in `mideleg`.
                let sip_writable = if self.sscofpmf {
                    SSIP_BIT | LCOFI_BIT
                } else {
                    SSIP_BIT
                };
                let writable = self.stored(machine::MIDELEG) & sip_writable;
                let current = self.mip_software_bits();
                (machine::MIP, (current & !writable) | (value & writable))
            }
            // xepc clears bit 0 always, and bit 1 only under IALIGN=32
            // (contract D5).
            machine::MEPC | supervisor::SEPC | virtualization::VSEPC => {
                (resolved, value & self.epc_mask())
            }
            machine::MTVEC | supervisor::STVEC | virtualization::VSTVEC => {
                (resolved, self.legal_tvec(old, value))
            }
            supervisor::SATP | virtualization::VSATP => (resolved, self.legal_satp(old, value)),
            machine::MENVCFG => {
                let mut next = value & self.menvcfg_capability_mask();
                // CBIE = 0b10 is reserved (WARL); legalize to 0b00.
                if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
                    next &= !envcfg::CBIE;
                }
                // PMM = 0b01 is reserved (WARL): retain prior PMM field (matches Sail 0.17.1).
                if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
                    next = (next & !envcfg::PMM) | (old & envcfg::PMM);
                }
                (resolved, next)
            }
            supervisor::SENVCFG => {
                let mut mask = if self.rva23_scalar {
                    envcfg::SENVCFG_WRITABLE | envcfg::CBO_MASK
                } else {
                    envcfg::SENVCFG_WRITABLE
                };
                if self.pointer_masking {
                    mask |= envcfg::PMM;
                }
                let mut next = value & mask;
                if ((next & envcfg::CBIE) >> envcfg::CBIE_SHIFT) == 0b10 {
                    next &= !envcfg::CBIE;
                }
                // PMM = 0b01 is reserved (WARL): retain prior PMM field (matches Sail 0.17.1).
                if self.pointer_masking && ((value & envcfg::PMM) >> envcfg::PMM_SHIFT) == 0b01 {
                    next = (next & !envcfg::PMM) | (old & envcfg::PMM);
                }
                (resolved, next)
            }
            machine::PMPCFG0 | machine::PMPCFG2 if self.pmp_entries.is_enabled() => {
                let mut next_cfg = 0u64;
                for lane in 0..8u32 {
                    let shift = lane * 8;
                    let old_byte = ((old >> shift) & 0xFF) as u8;
                    let new_byte = if (old_byte & pmpcfg::L) != 0 {
                        old_byte
                    } else {
                        let mut candidate = ((value >> shift) & 0xFF) as u8;
                        candidate &= !pmpcfg::RESERVED;
                        // Reserved R=0, W=1: WARL clear W to 0 (Privileged Spec §3.7.1).
                        if (candidate & (pmpcfg::R | pmpcfg::W)) == pmpcfg::W {
                            candidate &= !pmpcfg::W;
                        }
                        candidate
                    };
                    next_cfg |= u64::from(new_byte) << shift;
                }
                (resolved, next_cfg)
            }
            machine::PMPADDR0..=machine::PMPADDR15 if self.pmp_entries.is_enabled() => {
                let idx = (resolved - machine::PMPADDR0) as usize;
                let locked_self = (self.csrs.pmp.entry_cfg(idx) & pmpcfg::L) != 0;
                let locked_next_tor = idx + 1 < 16 && {
                    let next_cfg = self.csrs.pmp.entry_cfg(idx + 1);
                    (next_cfg & (pmpcfg::L | pmpcfg::A_MASK)) == (pmpcfg::L | pmpcfg::A_TOR)
                };
                if locked_self || locked_next_tor {
                    (resolved, old)
                } else {
                    (resolved, value & PMPADDR_MASK)
                }
            }
            _ => (resolved, value),
        }
    }

    /// Apply the `mstatus` WARL rules to a candidate value.
    ///
    /// Without floating-point state `FS` is not writable and stays 0.
    /// Under an FP profile `FS` is a writable two-bit field. `XS` is a
    /// read-only aggregate synthesized from registered stateful extensions,
    /// and `SD` is recomputed as `(fp_enabled && FS == Dirty) || XS == Dirty`;
    /// neither `XS` nor `SD` is directly writable by software (ADR-0005 §2.2.3).
    fn legal_mstatus(&self, old: u64, value: u64) -> u64 {
        let mut next = value & self.writable_mstatus();
        // MPP holds U (0), S (1), or M (3); 2 is reserved and keeps the
        // previous legal value.
        if (value & mstatus::MPP) >> mstatus::MPP_SHIFT == 2 {
            next = (next & !mstatus::MPP) | (old & mstatus::MPP);
        }
        let host_xs = self.xs_bits();
        let xs_bits = u64::from(host_xs & 0b11) << mstatus::XS_SHIFT;
        next | mstatus::XLEN_FIELDS
            | xs_bits
            | Self::sd_field(self.fp_enabled, self.has_vector_vs(), next, host_xs)
    }

    /// The read-only `SD` bit implied by `FS`, Hart-owned `VS`, and synthesized `XS`.
    fn sd_field(fp_enabled: bool, vs_enabled: bool, value: u64, xs_bits: u8) -> u64 {
        let fs_dirty = fp_enabled && value & mstatus::FS == mstatus::FS_DIRTY;
        let vs_dirty = vs_enabled && value & mstatus::VS == mstatus::VS_DIRTY;
        let xs_dirty = (xs_bits & 0b11) == 0b11;
        if fs_dirty || vs_dirty || xs_dirty {
            mstatus::SD
        } else {
            0
        }
    }

    /// Get current privilege mode
    pub fn get_privilege(&self) -> PrivilegeMode {
        self.privilege
    }

    /// Set privilege mode (entering M-mode always clears virtualization `V`).
    pub fn set_privilege(&mut self, mode: PrivilegeMode) {
        self.privilege = mode;
        if mode == PrivilegeMode::Machine {
            self.virtualized = false;
        }
    }

    /// Get minimum required privilege for CSR access (bits [9:8])
    pub(crate) fn get_required_privilege(addr: u16) -> PrivilegeMode {
        match (addr >> 8) & 0b11 {
            0 => PrivilegeMode::User,
            1 => PrivilegeMode::Supervisor,
            3 => PrivilegeMode::Machine,
            _ => PrivilegeMode::Machine, // Reserved, default to Machine
        }
    }

    /// Check if `(privilege, virtualized)` can access CSR `addr` (centralized
    /// architectural gate, ADR-0005 §2.3.2 & Hypervisor §18.1 / §18.6).
    pub(crate) fn check_privilege_at_mode(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode_with_ext(privilege, virtualized, addr, is_write, false)
    }

    /// Check if `(privilege, virtualized)` can access CSR `addr`, optionally treating
    /// `addr` as an implemented extension CSR owned by `ExtensionRegistry`.
    pub(crate) fn check_privilege_at_mode_with_ext(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
        is_write: bool,
        is_implemented_ext_csr: bool,
    ) -> Result<(), CsrError> {
        let v = self.hypervisor && privilege != PrivilegeMode::Machine && virtualized;
        // Hypervisor/VS CSR space (addr[9:8] == 0b10) exists only for implemented CSRs when H is enabled.
        if self.hypervisor
            && ((addr >> 8) & 0b11) == 0b10
            && !self.is_implemented_hypervisor_or_vs_csr(addr)
        {
            return Err(CsrError::InvalidAddress(addr));
        }
        // In V=1, writing a read-only CSR is never HS-qualified -> IllegalInstruction (ReadOnly).
        if v && is_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }

        if ((addr >> 8) & 0b11) == 0b10 {
            if self.hypervisor
                && addr == virtualization::VSTIMECMP
                && privilege != PrivilegeMode::Machine
            {
                const TM_BIT: u64 = 1 << 1;
                if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
            }
            if !v {
                if privilege == PrivilegeMode::User {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if privilege == PrivilegeMode::Supervisor {
                    if self.ssstateen {
                        if addr == hypervisor::HENVCFG
                            && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                        {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                        if (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr) {
                            let idx = (addr - hypervisor::HSTATEEN0) as usize;
                            if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                                return Err(CsrError::PrivilegeViolation(addr));
                            }
                        }
                    }
                    if addr == hypervisor::HGATP && (self.mstatus() & mstatus::TVM) != 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                return Ok(());
            } else {
                // V=1 (VS or VU): M-mode stateen blocks raise IllegalInstruction (2);
                // all other H/VS CSR accesses are HS-qualified and raise VirtualInstruction (22).
                if self.ssstateen {
                    if addr == hypervisor::HENVCFG && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3).contains(&addr) {
                        let idx = (addr - hypervisor::HSTATEEN0) as usize;
                        if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                    }
                }
                return Err(CsrError::VirtualInstruction(addr));
            }
        }

        let required = Self::get_required_privilege(addr);
        if (privilege as u8) < (required as u8) {
            if v && required == PrivilegeMode::Supervisor {
                if !self.is_implemented_s_csr(addr) && !is_implemented_ext_csr {
                    return Err(CsrError::InvalidAddress(addr));
                }
                if self.ssstateen {
                    if addr == supervisor::SENVCFG && (self.csrs.mstateen[0] & stateen::ENVCFG) == 0
                    {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr) {
                        let idx = (addr - supervisor::SSTATEEN0) as usize;
                        if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                            return Err(CsrError::PrivilegeViolation(addr));
                        }
                    }
                }
                if addr == supervisor::STIMECMP {
                    const TM_BIT: u64 = 1 << 1;
                    if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                return Err(CsrError::VirtualInstruction(addr));
            }
            return Err(CsrError::PrivilegeViolation(addr));
        }

        // Zicntr / HPM counter gating (Privileged §3.1.11, §4.1.7, §18.2.8):
        if matches!(
            addr,
            unprivileged::CYCLE | unprivileged::TIME | unprivileged::INSTRET
        ) || (self.sscofpmf
            && (unprivileged::HPMCOUNTER3..=unprivileged::HPMCOUNTER31).contains(&addr))
        {
            let bit = 1u64 << (addr - unprivileged::CYCLE);
            match (privilege, v) {
                (PrivilegeMode::Machine, _) => {}
                (PrivilegeMode::Supervisor, false) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                (PrivilegeMode::User, false) => {
                    if (self.csrs.mcounteren & self.csrs.scounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                }
                (PrivilegeMode::Supervisor, true) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (self.csrs.hcounteren & bit) == 0 {
                        return Err(CsrError::VirtualInstruction(addr));
                    }
                }
                (PrivilegeMode::User, true) => {
                    if (self.csrs.mcounteren & bit) == 0 {
                        return Err(CsrError::PrivilegeViolation(addr));
                    }
                    if (self.csrs.hcounteren & self.csrs.scounteren & bit) == 0 {
                        return Err(CsrError::VirtualInstruction(addr));
                    }
                }
            }
        }

        // Smstateen/Ssstateen gating when enabled:
        if self.ssstateen && privilege == PrivilegeMode::Supervisor {
            if addr == supervisor::SENVCFG {
                if (self.csrs.mstateen[0] & stateen::ENVCFG) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if v && (self.csrs.hstateen[0] & stateen::ENVCFG) == 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            }
            if (supervisor::SSTATEEN0..=supervisor::SSTATEEN3).contains(&addr) {
                let idx = (addr - supervisor::SSTATEEN0) as usize;
                if (self.csrs.mstateen[idx] & stateen::SE0) == 0 {
                    return Err(CsrError::PrivilegeViolation(addr));
                }
                if v && (self.csrs.hstateen[idx] & stateen::SE0) == 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            }
        }

        // Sstc §2.1 & Hypervisor §18.2.9:
        if addr == supervisor::STIMECMP && privilege == PrivilegeMode::Supervisor {
            const TM_BIT: u64 = 1 << 1;
            if !self.sstc_enabled() || (self.csrs.mcounteren & TM_BIT) == 0 {
                return Err(CsrError::PrivilegeViolation(addr));
            }
            if v && ((self.csrs.henvcfg & envcfg::STCE) == 0
                || (self.csrs.hcounteren & TM_BIT) == 0)
            {
                return Err(CsrError::VirtualInstruction(addr));
            }
        }

        // TVM / VTVM gating on satp / vsatp:
        if addr == supervisor::SATP && privilege == PrivilegeMode::Supervisor {
            if v {
                if (self.csrs.hstatus & hstatus::VTVM) != 0 {
                    return Err(CsrError::VirtualInstruction(addr));
                }
            } else if (self.mstatus() & mstatus::TVM) != 0 {
                return Err(CsrError::PrivilegeViolation(addr));
            }
        }
        Ok(())
    }

    /// Check if `privilege` can access CSR (centralized architectural gate, ADR-0005 §2.3.2).
    #[allow(dead_code)]
    pub(crate) fn check_privilege_at(
        &self,
        privilege: PrivilegeMode,
        addr: u16,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode(privilege, false, addr, false)
    }

    /// Check if current `(privilege, virtualized)` can access CSR.
    pub(crate) fn check_privilege(&self, addr: u16) -> Result<(), CsrError> {
        self.check_privilege_at_mode(self.privilege, self.virtualized, addr, false)
    }

    /// Check if current `(privilege, virtualized)` can read/write CSR.
    pub(crate) fn check_privilege_with_write(
        &self,
        addr: u16,
        is_write: bool,
    ) -> Result<(), CsrError> {
        self.check_privilege_at_mode(self.privilege, self.virtualized, addr, is_write)
    }

    /// The whole `mstatus` register, independent of the current privilege.
    ///
    /// The Hart reads TVM, TSR, TW, and the trap-return fields through this
    /// path because those checks apply in modes that cannot read `mstatus`.
    #[inline]
    pub(crate) fn mstatus(&self) -> u64 {
        self.csrs.mstatus
    }

    /// The whole `mip` register, independent of the current privilege.
    ///
    /// Interrupt sampling runs in S and U, which cannot read `mip`.
    #[inline]
    pub(crate) fn mip(&self) -> u64 {
        let mut value = self.csrs.mip | (u64::from(self.seip_external) * SEIP_BIT);
        if self.sstc_enabled() {
            value = (value & !STIP_BIT) | (u64::from(self.time >= self.csrs.stimecmp) * STIP_BIT);
        }
        if self.hypervisor {
            value = (value & !VIRTUAL_SUPERVISOR_INTERRUPTS)
                | (self.csrs.hvip & VIRTUAL_SUPERVISOR_INTERRUPTS);
            if self.vsstc_enabled() {
                let vtime = self.time.wrapping_add(self.csrs.htimedelta);
                if vtime >= self.csrs.vstimecmp {
                    value |= VSTI_BIT;
                }
            }
        }
        value
    }

    /// True when Sstc is enabled (`menvcfg.STCE == 1`).
    #[inline]
    pub(crate) fn sstc_enabled(&self) -> bool {
        (self.csrs.menvcfg & envcfg::STCE) != 0
    }

    /// True when the selected ISA profile enables RVA23 scalar extensions.
    #[inline]
    pub(crate) const fn is_rva23_scalar(&self) -> bool {
        self.rva23_scalar
    }

    /// True when `Svpbmt` is active (`menvcfg.PBMTE == 1`, and `henvcfg.PBMTE == 1` under `V=1`).
    #[inline]
    pub(crate) fn svpbmt_enabled(&self) -> bool {
        self.svpbmt_enabled_for_virtualized(self.virtualized)
    }

    /// True when host/G-stage `Svpbmt` is active (`rva23_scalar && menvcfg.PBMTE == 1`),
    /// independent of `henvcfg.PBMTE`.
    #[inline]
    pub(crate) fn svpbmt_host_enabled(&self) -> bool {
        self.rva23_scalar && (self.csrs.menvcfg & envcfg::PBMTE) != 0
    }

    /// True when `Svpbmt` is active for the supplied effective virtualization state
    /// (`VS`-stage checks `menvcfg.PBMTE && henvcfg.PBMTE`).
    #[inline]
    pub(crate) fn svpbmt_enabled_for_virtualized(&self, virtualized: bool) -> bool {
        self.svpbmt_host_enabled() && (!virtualized || (self.csrs.henvcfg & envcfg::PBMTE) != 0)
    }

    /// True when VS-stage Sstc is enabled (`hypervisor && menvcfg.STCE == 1 && henvcfg.STCE == 1`).
    #[inline]
    pub(crate) fn vsstc_enabled(&self) -> bool {
        self.hypervisor && self.sstc_enabled() && (self.csrs.henvcfg & envcfg::STCE) != 0
    }

    /// The `hstatus` register value.
    #[inline]
    pub(crate) fn hstatus(&self) -> u64 {
        self.csrs.hstatus
    }

    /// The `hedeleg` register value.
    #[inline]
    pub(crate) fn hedeleg(&self) -> u64 {
        self.csrs.hedeleg
    }

    /// The `hideleg` register value.
    #[inline]
    pub(crate) fn hideleg(&self) -> u64 {
        self.csrs.hideleg
    }

    /// The `htimedelta` register value.
    #[inline]
    pub(crate) fn htimedelta(&self) -> u64 {
        self.csrs.htimedelta
    }

    /// The `vstimecmp` register value.
    #[inline]
    pub(crate) fn vstimecmp(&self) -> u64 {
        self.csrs.vstimecmp
    }

    /// The `vsstatus` register value.
    #[inline]
    pub(crate) fn vsstatus(&self) -> u64 {
        self.csrs.vsstatus
    }

    /// Checks whether `cbo.zero` (`Zicboz`) is permitted in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_zero(&self, addr_tval: u16) -> Result<(), CsrError> {
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.menvcfg & envcfg::CBZE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.menvcfg & self.csrs.senvcfg & envcfg::CBZE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.menvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.menvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & self.csrs.senvcfg & envcfg::CBZE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Checks whether `cbo.clean`/`cbo.flush` (`Zicbom`) is permitted in the current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_clean_flush(&self, addr_tval: u16) -> Result<(), CsrError> {
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(()),
            (PrivilegeMode::Supervisor, false) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::User, false) => {
                if (self.csrs.menvcfg & self.csrs.senvcfg & envcfg::CBCFE) != 0 {
                    Ok(())
                } else {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
            }
            (PrivilegeMode::Supervisor, true) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
            (PrivilegeMode::User, true) => {
                if (self.csrs.menvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                } else if (self.csrs.henvcfg & self.csrs.senvcfg & envcfg::CBCFE) == 0 {
                    Err(CsrError::VirtualInstruction(addr_tval))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Resolves `cbo.inval` (`Zicbom`) permission and flush-vs-invalidate mode for the
    /// current `(privilege, virtualized)` mode.
    #[inline]
    pub(crate) fn check_cbo_inval(&self, addr_tval: u16) -> Result<CboInvalMode, CsrError> {
        let m_cbie = (self.csrs.menvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        let h_cbie = (self.csrs.henvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        let s_cbie = (self.csrs.senvcfg & envcfg::CBIE) >> envcfg::CBIE_SHIFT;
        match (self.privilege, self.virtualized) {
            (PrivilegeMode::Machine, _) => Ok(CboInvalMode::Inval),
            (PrivilegeMode::Supervisor, false) => match m_cbie {
                0b01 => Ok(CboInvalMode::Flush),
                0b11 => Ok(CboInvalMode::Inval),
                _ => Err(CsrError::PrivilegeViolation(addr_tval)),
            },
            (PrivilegeMode::User, false) => match (m_cbie, s_cbie) {
                (0b00, _) | (_, 0b00) | (0b10, _) | (_, 0b10) => {
                    Err(CsrError::PrivilegeViolation(addr_tval))
                }
                (0b01, _) | (_, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
            (PrivilegeMode::Supervisor, true) => match (m_cbie, h_cbie) {
                (0b00, _) | (0b10, _) => Err(CsrError::PrivilegeViolation(addr_tval)),
                (_, 0b00) | (_, 0b10) => Err(CsrError::VirtualInstruction(addr_tval)),
                (0b01, _) | (_, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
            (PrivilegeMode::User, true) => match (m_cbie, h_cbie, s_cbie) {
                (0b00, _, _) | (0b10, _, _) => Err(CsrError::PrivilegeViolation(addr_tval)),
                (_, 0b00, _) | (_, 0b10, _) | (_, _, 0b00) | (_, _, 0b10) => {
                    Err(CsrError::VirtualInstruction(addr_tval))
                }
                (0b01, _, _) | (_, 0b01, _) | (_, _, 0b01) => Ok(CboInvalMode::Flush),
                _ => Ok(CboInvalMode::Inval),
            },
        }
    }

    /// The `stimecmp` register value (Sstc).
    #[inline]
    pub(crate) fn stimecmp(&self) -> u64 {
        self.csrs.stimecmp
    }

    /// The `medeleg` register value.
    #[inline]
    pub(crate) fn medeleg(&self) -> u64 {
        self.csrs.medeleg
    }

    /// The `mideleg` register value.
    #[inline]
    pub(crate) fn mideleg(&self) -> u64 {
        self.csrs.mideleg
    }

    /// Value a CSRRS or CSRRC merges. `mip` merges the stored software bit,
    /// not the SEIP value a read returns (privileged §3.1.9).
    fn rmw_base(&self, addr: u16, observed: u64) -> u64 {
        if addr == machine::MIP {
            self.mip_software_bits()
        } else {
            observed
        }
    }

    /// The whole `mie` register, independent of the current privilege.
    #[inline]
    pub(crate) fn mie(&self) -> u64 {
        self.csrs.mie
    }

    /// The active `satp` (when `V == false`) or `vsatp` (when `V == true`).
    #[inline]
    pub(crate) fn satp(&self) -> u64 {
        self.satp_for_virtualized(self.virtualized)
    }

    /// Returns `vsatp` when `hypervisor && virtualized`, otherwise `satp`.
    #[inline]
    pub(crate) fn satp_for_virtualized(&self, virtualized: bool) -> u64 {
        if self.hypervisor && virtualized {
            self.csrs.vsatp
        } else {
            self.csrs.satp
        }
    }

    /// The `hgatp` register value.
    #[inline]
    pub(crate) fn hgatp(&self) -> u64 {
        self.csrs.hgatp
    }

    /// The `vsatp` register value.
    #[inline]
    pub(crate) fn vsatp(&self) -> u64 {
        self.csrs.vsatp
    }

    /// Active 14-bit `hgatp.VMID` (`0` when `H` is disabled).
    #[inline]
    pub(crate) fn hgatp_vmid(&self) -> u16 {
        if self.hypervisor {
            ((self.csrs.hgatp & HGATP_VMID_MASK) >> 44) as u16
        } else {
            0
        }
    }

    /// Monotonic translation-control CSR epoch, incremented on `satp` writes
    /// and on `mstatus`/`sstatus` changes to `SUM`, `MXR`, `MPRV`, or `MPP`.
    #[inline]
    pub(crate) fn translation_epoch(&self) -> u64 {
        self.translation_epoch
    }

    /// Per-scope software-TLB epochs `(global, host, vs, vs_vmid, hgatp, hgatp_vmid)`.
    #[inline]
    pub(crate) fn tlb_epochs(&self) -> (u64, u64, u64, u16, u64, u16) {
        (
            self.tlb_global_epoch,
            self.tlb_host_epoch,
            self.tlb_vs_epoch,
            self.tlb_vs_vmid,
            self.tlb_hgatp_epoch,
            self.tlb_hgatp_vmid,
        )
    }

    /// Write `mstatus` as a Hart-owned transition (trap entry or return),
    /// applying the field rules but not the current privilege view.
    pub(crate) fn set_mstatus(&mut self, value: u64) {
        let old_value = self.csrs.mstatus;
        let new_value = self.legal_mstatus(old_value, value);
        if (old_value ^ new_value) & (mstatus::TRANSLATION_CONTROL_MASK | mstatus::MPV) != 0 {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        self.csrs.mstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Write `vsstatus` as a Hart-owned transition (VS trap entry or `V=1` `sret`).
    pub(crate) fn set_vsstatus(&mut self, value: u64) {
        let old_value = self.csrs.vsstatus;
        let new_value = self.legal_vsstatus(old_value, value);
        if (old_value ^ new_value) & (mstatus::SUM | mstatus::MXR) != 0 {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        self.csrs.vsstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: virtualization::VSSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Write `hstatus` as a Hart-owned transition (HS trap entry or `sret`).
    pub(crate) fn set_hstatus(&mut self, value: u64) {
        let old_value = self.csrs.hstatus;
        let new_value = self.legal_hstatus(old_value, value);
        self.csrs.hstatus = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: hypervisor::HSTATUS,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
    }

    /// Restores `mstatus` directly during in-place extension rollback without
    /// recording an observed CSR write or altering `translation_epoch`.
    #[inline]
    pub(crate) fn restore_mstatus_raw(&mut self, value: u64) {
        self.csrs.mstatus = value;
    }

    /// Restores `vsstatus` directly during in-place extension rollback without
    /// recording an observed CSR write or altering `translation_epoch`.
    #[inline]
    pub(crate) fn restore_vsstatus_raw(&mut self, value: u64) {
        self.csrs.vsstatus = value;
    }

    /// Read base architectural CSR value (non-mutating inspection for standard CSRs).
    pub fn read(&self, addr: u16) -> Result<u64, CsrError> {
        self.check_privilege(addr)?;
        self.view(addr).ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR as an M-mode abstract access.
    ///
    /// Debug Spec 1.0 §3.7.1.1: the transfer has the side effects of an
    /// M-mode CSR read. The halted hart's privilege is not consulted, and
    /// this path does not trap.
    pub fn read_as_machine(&self, addr: u16) -> Result<u64, CsrError> {
        self.view_at_mode(PrivilegeMode::Machine, false, addr)
            .ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR at `(privilege, virtualized)` after privilege checking (internal helper).
    pub(crate) fn read_at_unchecked_mode(
        &self,
        privilege: PrivilegeMode,
        virtualized: bool,
        addr: u16,
    ) -> Result<u64, CsrError> {
        self.view_at_mode(privilege, virtualized, addr)
            .ok_or(CsrError::InvalidAddress(addr))
    }

    /// Read a base CSR at `privilege` after privilege checking.
    #[allow(dead_code)]
    pub(crate) fn read_at_unchecked(
        &self,
        privilege: PrivilegeMode,
        addr: u16,
    ) -> Result<u64, CsrError> {
        self.read_at_unchecked_mode(privilege, false, addr)
    }

    /// Architectural CSR read for base CSRs (for Zicsr instructions).
    fn read_arch(&mut self, addr: u16) -> Result<u64, CsrError> {
        self.check_privilege_with_write(addr, false)?;
        self.view(addr).ok_or(CsrError::InvalidAddress(addr))
    }

    /// Write CSR value
    pub fn write(&mut self, addr: u16, value: u64) -> Result<(), CsrError> {
        self.check_privilege_with_write(addr, true)?;
        self.write_inner_mode(self.virtualized, addr, value, true)
            .map(|_| ())
    }

    /// Write a CSR as an M-mode abstract access.
    ///
    /// Debug Spec 1.0 §3.7.1.1. Skips the privilege check, keeps the
    /// read-only and unimplemented-address failures, and legalizes a write
    /// that M-mode could retire. Does not trap and does not change privilege.
    pub fn write_as_machine(&mut self, addr: u16, value: u64) -> Result<(), CsrError> {
        self.write_inner_mode(false, addr, value, true).map(|_| ())
    }

    /// Records translation/fast-cache invalidation epochs triggered by a standard CSR write.
    fn record_csr_write_side_effects(&mut self, target: u16, legal: u64) {
        let pmp_changed = self.is_pmp_csr(target) && self.csrs.get(target) != Some(legal);
        let pmm_changed = (target == machine::MENVCFG
            && (self.csrs.menvcfg ^ legal) & envcfg::PMM != 0)
            || (target == supervisor::SENVCFG && (self.csrs.senvcfg ^ legal) & envcfg::PMM != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::PMM != 0);
        let adue_changed = (target == machine::MENVCFG
            && (self.csrs.menvcfg ^ legal) & envcfg::ADUE != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::ADUE != 0);
        if target == supervisor::SATP {
            self.tlb_host_epoch = self.tlb_host_epoch.wrapping_add(1);
        } else if target == virtualization::VSATP {
            self.tlb_vs_epoch = self.tlb_vs_epoch.wrapping_add(1);
            self.tlb_vs_vmid = self.hgatp_vmid();
        } else if target == hypervisor::HGATP {
            let old_vmid = ((self.csrs.hgatp & HGATP_VMID_MASK) >> 44) as u16;
            let new_vmid = ((legal & HGATP_VMID_MASK) >> 44) as u16;
            if old_vmid == new_vmid {
                self.tlb_hgatp_epoch = self.tlb_hgatp_epoch.wrapping_add(1);
                self.tlb_hgatp_vmid = new_vmid;
            }
        }
        let global_changed = pmp_changed
            || pmm_changed
            || adue_changed
            || (target == machine::MENVCFG && (self.csrs.menvcfg ^ legal) & envcfg::PBMTE != 0)
            || (target == hypervisor::HENVCFG && (self.csrs.henvcfg ^ legal) & envcfg::PBMTE != 0);
        if global_changed {
            self.tlb_global_epoch = self.tlb_global_epoch.wrapping_add(1);
        }
        if target == supervisor::SATP
            || target == virtualization::VSATP
            || target == hypervisor::HGATP
            || (target == machine::MSTATUS
                && (self.csrs.mstatus ^ legal) & (mstatus::TRANSLATION_CONTROL_MASK | mstatus::MPV)
                    != 0)
            || (target == virtualization::VSSTATUS
                && (self.csrs.vsstatus ^ legal) & (mstatus::SUM | mstatus::MXR) != 0)
            || global_changed
        {
            self.translation_epoch = self.translation_epoch.wrapping_add(1);
        }
        if pmp_changed {
            self.pmp_epoch = self.pmp_epoch.wrapping_add(1);
        }
        if pmp_changed || pmm_changed || adue_changed {
            self.pending_fast_cache_invalidation = true;
        }
    }

    fn commit_standard_csr_write(
        &mut self,
        virtualized: bool,
        addr: u16,
        value: u64,
        observed_old: Option<u64>,
    ) -> u64 {
        let resolved = self.resolve_csr_addr(virtualized, addr);
        let mut resync_vsstatus_xs = false;
        if !self.is_read_only_zero(resolved) {
            let (target, legal) = self.legalize_mode(virtualized, addr, value);
            self.record_csr_write_side_effects(target, legal);
            self.csrs.set(target, legal);
            resync_vsstatus_xs =
                self.hypervisor && matches!(target, machine::MSTATEEN0 | hypervisor::HSTATEEN0);
        }
        let new_value = self
            .view_at_mode(self.privilege, virtualized, addr)
            .unwrap_or(0);
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr,
                old_value: observed_old,
                new_value,
                wrote: true,
            });
        }
        if resync_vsstatus_xs {
            self.sync_xs_sd();
        }
        new_value
    }

    /// Internal write path returning the WARL-legalized `new_value` directly without a post-write
    /// re-read (ADR-0005 §2.3.3).
    fn write_inner_mode(
        &mut self,
        virtualized: bool,
        addr: u16,
        value: u64,
        record_old: bool,
    ) -> Result<u64, CsrError> {
        // Check if CSR is read-only before looking up its storage.
        if CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }

        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && virtualized;
        let old_val = self
            .view_at_mode(self.privilege, v, addr)
            .ok_or(CsrError::InvalidAddress(addr))?;
        Ok(self.commit_standard_csr_write(v, addr, value, record_old.then_some(old_val)))
    }

    pub(crate) fn begin_observation(&mut self, enabled: bool) {
        self.observed_writes = enabled.then(Vec::new);
    }

    pub(crate) fn ensure_observation(&mut self, enabled: bool) {
        if enabled {
            if self.observed_writes.is_none() {
                self.observed_writes = Some(Vec::new());
            }
        } else {
            self.observed_writes = None;
        }
    }

    pub(crate) fn record_observed_write(&mut self, access: CsrAccess) {
        if let Some(writes) = &mut self.observed_writes {
            writes.push(access);
        }
    }

    pub(crate) fn take_observed_writes(&mut self) -> Vec<CsrAccess> {
        self.observed_writes.take().unwrap_or_default()
    }

    /// Start or stop collecting the aliased FP-CSR writes of the current
    /// instruction (contract D9).
    pub(crate) fn begin_fp_csr_observation(&mut self, enabled: bool) {
        self.observed_fp_csr_writes = enabled.then(Vec::new);
    }

    /// Take this instruction's aliased FP-CSR writes.
    pub(crate) fn take_observed_fp_csr_writes(&mut self) -> Vec<FpCsrWrite> {
        self.observed_fp_csr_writes.take().unwrap_or_default()
    }

    /// Record one alias write with its resulting CSR value.
    pub(crate) fn observe_fp_csr_write(&mut self, alias: FpCsrAlias, value: u64) {
        if let Some(writes) = &mut self.observed_fp_csr_writes {
            writes.push(FpCsrWrite { alias, value });
        }
    }

    pub(crate) fn hart_id(&self) -> u64 {
        self.hart_id
    }

    /// Re-applies the owning Hart's immutable `mhartid` outside `CoreState`
    /// (used when replacing `CoreState` via host APIs).
    pub(crate) fn enforce_hart_id(&mut self, hart_id: u64) {
        self.hart_id = hart_id;
        self.csrs.mhartid = hart_id;
    }

    pub(crate) fn architectural_value(&self, addr: u16) -> u64 {
        self.view(addr).unwrap_or(0)
    }

    /// Return the authoritative Machine-mode retirement counter without
    /// applying the current privilege view.
    ///
    /// Retirement is a Hart-owned architectural transition.  A User or
    /// Supervisor instruction may retire and increment `minstret` even though
    /// it cannot read or write the Machine CSR through a CSR instruction, so
    /// the core uses this narrow internal inspection path rather than changing
    /// the CSR privilege view around a retirement update.
    #[inline]
    pub(crate) fn minstret_value(&self) -> u64 {
        self.csrs.minstret
    }

    /// Increment `mcycle` for one completed Hart turn using the supplied
    /// pre-instruction `mcountinhibit` mask (writes to `mcountinhibit` take
    /// effect starting with the following instruction).
    #[inline]
    pub(crate) fn increment_mcycle_with_inhibit(&mut self, inhibit_mask: u64) -> u64 {
        if self.sscofpmf && (inhibit_mask & 1) != 0 {
            return self.csrs.mcycle;
        }
        let old_value = self.csrs.mcycle;
        let new_value = old_value.wrapping_add(1);
        self.csrs.mcycle = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MCYCLE,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
        new_value
    }

    /// Increment `mcycle` for one completed Hart turn (trap entry or non-terminal slice).
    #[inline]
    pub(crate) fn increment_mcycle(&mut self) -> u64 {
        let inhibit = self.csrs.mcountinhibit;
        self.increment_mcycle_with_inhibit(inhibit)
    }

    /// Increment the single authoritative `minstret` storage for one retired
    /// instruction using the supplied pre-instruction `mcountinhibit` mask.
    #[inline]
    pub(crate) fn increment_minstret_with_inhibit(&mut self, inhibit_mask: u64) -> u64 {
        if self.sscofpmf && (inhibit_mask & (1 << 2)) != 0 {
            return self.csrs.minstret;
        }
        let old_value = self.csrs.minstret;
        let new_value = old_value.wrapping_add(1);
        self.csrs.minstret = new_value;
        if let Some(writes) = &mut self.observed_writes {
            writes.push(CsrAccess {
                addr: machine::MINSTRET,
                old_value: Some(old_value),
                new_value,
                wrote: true,
            });
        }
        new_value
    }

    /// Increment the single authoritative `minstret` storage for one retired
    /// instruction using the current `mcountinhibit` mask (retained for Stage 6
    /// mutation patch compatibility).
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn increment_minstret(&mut self) -> u64 {
        let inhibit = self.csrs.mcountinhibit;
        self.increment_minstret_with_inhibit(inhibit)
    }

    /// Advance `mcycle` and `minstret` by `delta` retired instructions in a
    /// fast-path batch (no observation subscriber active).
    #[inline]
    pub(crate) fn add_retired_counters(&mut self, delta: u64) {
        if !self.sscofpmf || (self.csrs.mcountinhibit & 1) == 0 {
            self.csrs.mcycle = self.csrs.mcycle.wrapping_add(delta);
        }
        if !self.sscofpmf || (self.csrs.mcountinhibit & (1 << 2)) == 0 {
            self.csrs.minstret = self.csrs.minstret.wrapping_add(delta);
        }
    }

    /// Write a CSR without performing an architectural read (`CSRRW[I] rd == x0`,
    /// ADR-0005 §2.3.3). Performs zero bank reads and one bank write, returning
    /// `CsrAccess { addr, old_value: None, new_value, wrote: true }`.
    pub fn write_without_read(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, true)?;
        let new_value = self.write_inner_mode(self.virtualized, addr, value, false)?;
        Ok(CsrAccess {
            addr,
            old_value: None,
            new_value,
            wrote: true,
        })
    }

    /// Write a CSR after reading its old value (`CSRRW[I] rd != x0`, ADR-0005 §2.3.3).
    /// Checks privilege and read-only permission BEFORE invoking any bank read or write,
    /// performs exactly one read followed by one write, and returns the WARL-legalized
    /// `new_value` directly without a post-write re-read.
    pub fn write_with_access(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, true)?;
        if CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = self.write_after_read(addr, value, old_value)?;
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: true,
        })
    }

    /// Performs the write half of a read-modify-write CSR operation after `old_value` was
    /// already read, recording `old_value: Some(old_value)` in `observed_writes` without
    /// issuing any extra read.
    fn write_after_read(&mut self, addr: u16, value: u64, old_value: u64) -> Result<u64, CsrError> {
        let _standard = self.view(addr).ok_or(CsrError::InvalidAddress(addr))?;
        let v = self.hypervisor && self.privilege != PrivilegeMode::Machine && self.virtualized;
        Ok(self.commit_standard_csr_write(v, addr, value, Some(old_value)))
    }

    /// CSR read and set bits with an explicit write classification.
    ///
    /// `perform_write` is intentionally separate from `mask != 0`: CSRRS
    /// determines write intent from the source-register identity, so a
    /// non-zero `rs1` whose value is zero still performs an explicit write.
    pub fn read_set_classified(
        &mut self,
        addr: u16,
        mask: u64,
        perform_write: bool,
    ) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, perform_write)?;
        if perform_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = if perform_write {
            let next = self.rmw_base(addr, old_value) | mask;
            self.write_after_read(addr, next, old_value)?
        } else {
            old_value
        };
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: perform_write,
        })
    }

    /// CSR read and clear bits with an explicit write classification.
    pub fn read_clear_classified(
        &mut self,
        addr: u16,
        mask: u64,
        perform_write: bool,
    ) -> Result<CsrAccess, CsrError> {
        self.check_privilege_with_write(addr, perform_write)?;
        if perform_write && CsrPermission::from_address(addr) == CsrPermission::ReadOnly {
            return Err(CsrError::ReadOnly(addr));
        }
        let old_value = self.read_arch(addr)?;
        let new_value = if perform_write {
            let next = self.rmw_base(addr, old_value) & !mask;
            self.write_after_read(addr, next, old_value)?
        } else {
            old_value
        };
        Ok(CsrAccess {
            addr,
            old_value: Some(old_value),
            new_value,
            wrote: perform_write,
        })
    }

    /// CSR read and set bits (atomic).
    pub fn read_set(&mut self, addr: u16, mask: u64) -> Result<u64, CsrError> {
        Ok(self
            .read_set_classified(addr, mask, mask != 0)?
            .old_value
            .unwrap_or(0))
    }

    /// CSR read and clear bits (atomic).
    pub fn read_clear(&mut self, addr: u16, mask: u64) -> Result<u64, CsrError> {
        Ok(self
            .read_clear_classified(addr, mask, mask != 0)?
            .old_value
            .unwrap_or(0))
    }

    /// CSR read and write (atomic swap).
    pub fn read_write(&mut self, addr: u16, value: u64) -> Result<u64, CsrError> {
        Ok(self.write_with_access(addr, value)?.old_value.unwrap_or(0))
    }

    /// CSR read and set bits, returning the write classification.
    pub fn read_set_with_access(&mut self, addr: u16, mask: u64) -> Result<CsrAccess, CsrError> {
        self.read_set_classified(addr, mask, mask != 0)
    }

    /// CSR read and clear bits, returning the write classification.
    pub fn read_clear_with_access(&mut self, addr: u16, mask: u64) -> Result<CsrAccess, CsrError> {
        self.read_clear_classified(addr, mask, mask != 0)
    }

    /// CSR read and write, returning the write classification.
    pub fn read_write_with_access(&mut self, addr: u16, value: u64) -> Result<CsrAccess, CsrError> {
        self.write_with_access(addr, value)
    }
}

impl Default for CsrFile {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sip_includes_external_seip_only_under_the_delegation_mask() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::Machine);
        csr.set_seip_external(true);
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);
        csr.csrs.mideleg = 1 << 9;
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 1 << 9);
        csr.set_seip_external(false);
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);
        csr.csrs.mip = 1 << 9;
        assert_eq!(csr.read(supervisor::SIP).unwrap(), 1 << 9);
    }

    #[test]
    fn test_csr_file_creation() {
        let csr = CsrFile::new(0);
        assert_eq!(csr.get_privilege(), PrivilegeMode::Machine);
        assert_eq!(csr.hart_id, 0);
    }

    #[test]
    fn test_csr_read_mhartid() {
        let csr = CsrFile::new(42);
        let value = csr.read(machine::MHARTID).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn test_csr_write_mstatus() {
        let mut csr = CsrFile::new(0);
        csr.write(machine::MSTATUS, 0x1234_5678).unwrap();
        let value = csr.read(machine::MSTATUS).unwrap();
        // 0x1234_5678 sets MIE, SPIE, MPP = 2 (reserved, so MPP stays 0),
        // SUM, TVM, TW, and bits outside the writable set.  SXL and UXL
        // read 2.
        assert_eq!(value, 0x0000_000A_0034_0028);
    }

    #[test]
    fn test_csr_read_only() {
        let mut csr = CsrFile::new(0);
        let result = csr.write(machine::MHARTID, 100);
        assert!(matches!(result, Err(CsrError::ReadOnly(_))));
    }

    #[test]
    fn test_csr_privilege_violation() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::User);

        // Try to read machine mode CSR from user mode
        let result = csr.read(machine::MSTATUS);
        assert!(matches!(result, Err(CsrError::PrivilegeViolation(_))));
    }

    #[test]
    fn test_csr_read_set() {
        let mut csr = CsrFile::new(0);
        // Use MEPC instead of MSTATUS to avoid masking issues
        csr.write(machine::MEPC, 0x1000).unwrap();

        let old = csr.read_set(machine::MEPC, 0x0100).unwrap();
        assert_eq!(old, 0x1000);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x1100);
    }

    #[test]
    fn test_csr_read_clear() {
        let mut csr = CsrFile::new(0);
        // Use MEPC instead of MSTATUS to avoid masking issues
        csr.write(machine::MEPC, 0x1111).unwrap();

        let old = csr.read_clear(machine::MEPC, 0x0101).unwrap();
        assert_eq!(old, 0x1110);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x1010);
    }

    #[test]
    fn test_csr_read_write() {
        let mut csr = CsrFile::new(0);
        csr.write(machine::MEPC, 0x1234).unwrap();

        let old = csr.read_write(machine::MEPC, 0x5678).unwrap();
        assert_eq!(old, 0x1234);

        let new = csr.read(machine::MEPC).unwrap();
        assert_eq!(new, 0x5678);
    }

    #[test]
    fn test_supervisor_csr_access() {
        let mut csr = CsrFile::new(0);
        csr.set_privilege(PrivilegeMode::Supervisor);

        // Supervisor can access supervisor CSRs
        // Bits 2, 4, 12 are not sstatus fields and VS is read-only 0; SPIE
        // sticks and UXL reads 2.
        csr.write(supervisor::SSTATUS, 0x1234).unwrap();
        let value = csr.read(supervisor::SSTATUS).unwrap();
        assert_eq!(value, 0x0000_0002_0000_0020);

        // But not machine CSRs
        let result = csr.read(machine::MSTATUS);
        assert!(matches!(result, Err(CsrError::PrivilegeViolation(_))));
    }

    #[test]
    fn test_csr_permission_from_address() {
        // Machine mode read-write CSRs (0x300-0x3FF with bits [11:10] != 11)
        assert_eq!(
            CsrPermission::from_address(machine::MSTATUS),
            CsrPermission::ReadWrite
        );

        // Machine mode read-only CSRs (0xF00-0xFFF with bits [11:10] == 11)
        assert_eq!(
            CsrPermission::from_address(machine::MHARTID),
            CsrPermission::ReadOnly
        );
    }

    #[test]
    fn adue_warl_and_translation_epochs_follow_stage_controls() {
        use envcfg::ADUE;
        let mut csr = CsrFile::new(0);
        csr.set_isa(crate::isa::IsaProfile::Rva23S64);
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        assert!(!csr.hardware_ad_update(false));

        let mut csr = csr.with_svadu(true);
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        let epoch = csr.translation_epoch();
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 1);
        assert!(csr.hardware_ad_update(false));
        assert!(!csr.hardware_ad_update(true));

        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 2);
        assert!(csr.hardware_ad_update(true));
        csr.write(machine::MENVCFG, 0).unwrap();
        assert_eq!(csr.translation_epoch(), epoch + 3);
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        assert!(!csr.hardware_ad_update(true));

        csr.write(machine::MENVCFG, ADUE).unwrap();
        csr.write(hypervisor::HENVCFG, ADUE).unwrap();
        csr.reset();
        assert_eq!(csr.read(machine::MENVCFG).unwrap(), 0);
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
        csr.write(machine::MENVCFG, ADUE).unwrap();
        assert_eq!(csr.read(hypervisor::HENVCFG).unwrap(), 0);
    }

    #[test]
    fn menvcfg_pbmte_is_writable_only_under_rva23_scalar_and_bumps_translation_epoch() {
        let mut base = CsrFile::new(0);
        base.set_isa(crate::isa::IsaProfile::Rv64ima);
        base.write(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert_eq!(base.read(machine::MENVCFG).unwrap() & envcfg::PBMTE, 0);
        assert!(!base.svpbmt_enabled());

        let mut rva23 = CsrFile::new(0);
        rva23.set_isa(crate::isa::IsaProfile::Rva23Scalar);
        let epoch0 = rva23.translation_epoch();
        rva23.write(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert_eq!(
            rva23.read(machine::MENVCFG).unwrap() & envcfg::PBMTE,
            envcfg::PBMTE
        );
        assert!(rva23.svpbmt_enabled());
        let epoch1 = rva23.translation_epoch();
        assert!(epoch1 > epoch0);

        rva23.read_clear(machine::MENVCFG, envcfg::PBMTE).unwrap();
        assert!(!rva23.svpbmt_enabled());
        assert!(rva23.translation_epoch() > epoch1);
    }
}

#[cfg(test)]
#[path = "stateen_sscofpmf_tests.rs"]
mod stateen_sscofpmf_tests;

#[cfg(test)]
#[path = "hypervisor_tests.rs"]
mod hypervisor_tests;
