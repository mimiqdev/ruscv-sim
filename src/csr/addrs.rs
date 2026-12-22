//! CSR address constants, bit masks, and encoding helpers.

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
    // Machine Virtual Interrupt Enables/Pending (AIA)
    pub const MVIEN: u16 = 0x308;
    pub const MVIP: u16 = 0x309;
    // Machine Indirect Select/Alias and Top Interrupt CSRs (AIA)
    pub const MISELECT: u16 = 0x350;
    pub const MIREG: u16 = 0x351;
    pub const MTOPEI: u16 = 0x35C;
    pub const MTOPI: u16 = 0xFB0;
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
    // Supervisor Indirect Select/Alias and Top Interrupt CSRs (AIA)
    pub const SISELECT: u16 = 0x150;
    pub const SIREG: u16 = 0x151;
    pub const STOPEI: u16 = 0x15C;
    pub const STOPI: u16 = 0xDB0;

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
    pub(in crate::csr) const HENVCFG_GATED: u64 = ADUE | PBMTE | STCE;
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
    /// `IMSIC` (bit 58): gates lower-privilege access to AIA IMSIC state.
    pub const IMSIC: u64 = 1 << 58;
    /// `AIA` (bit 59): gates lower-privilege access to AIA non-IMSIC state.
    pub const AIA: u64 = 1 << 59;
    /// `CSRIND` (bit 60): gates lower-privilege access to `*iselect`/`*ireg`.
    pub const CSRIND: u64 = 1 << 60;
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
    pub const HVIEN: u16 = 0x608;
    pub const HVICTL: u16 = 0x609;
    pub const HSTATEEN0: u16 = 0x60C;
    pub const HSTATEEN1: u16 = 0x60D;
    pub const HSTATEEN2: u16 = 0x60E;
    pub const HSTATEEN3: u16 = 0x60F;
    pub const HTVAL: u16 = 0x643;
    pub const HIP: u16 = 0x644;
    pub const HVIP: u16 = 0x645;
    pub const HTINST: u16 = 0x64A;
    pub const HVIPRIO1: u16 = 0x646;
    pub const HVIPRIO2: u16 = 0x647;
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
    /// Virtual Guest External Interrupt Number (`VGEIN` field, bits 17:12).
    pub const VGEIN_MASK: u64 = 0x3F << 12;
    /// Virtual Guest External Interrupt Number field shift.
    pub const VGEIN_SHIFT: u32 = 12;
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
    pub const VSISELECT: u16 = 0x250;
    pub const VSIREG: u16 = 0x251;
    pub const VSTOPEI: u16 = 0x25C;
    pub const VSTOPI: u16 = 0xEB0;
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
pub(super) const SSIP_BIT: u64 = 1 << 1;
/// `mip`/`hip` bit for Supervisor Guest External Interrupt Pending (`SGEIP`, H + GEILEN > 0).
pub const SGEI_BIT: u64 = 1 << 12;
/// AIA `hvictl` field masks (AIA §VSLevel).
pub mod hvictl {
    /// Virtual Trap Interrupt control (bit 30).
    pub const VTI: u64 = 1 << 30;
    /// Interrupt Identity field (6 implemented bits, bits 21:16).
    pub const IID_MASK: u64 = 0x3F << 16;
    /// Interrupt Identity field shift.
    pub const IID_SHIFT: u32 = 16;
    /// Default Priority Rank (bit 9).
    pub const DPR: u64 = 1 << 9;
    /// Priority Mode (bit 8).
    pub const IPRIOM: u64 = 1 << 8;
    /// Interrupt Priority field (bits 7:0).
    pub const IPRIO_MASK: u64 = 0xFF;
    /// All writable `hvictl` bits.
    pub const WRITABLE: u64 = VTI | IID_MASK | DPR | IPRIOM | IPRIO_MASK;
}
/// `mip`/`sip` bit for Supervisor Timer Interrupt Pending (`STIP`).
pub(super) const STIP_BIT: u64 = 1 << 5;
/// `mip`/`sip` bit for Supervisor External Interrupt Pending (`SEIP`).
pub(super) const SEIP_BIT: u64 = 1 << 9;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor Software Interrupt Pending (`VSSIP`).
pub(super) const VSSI_BIT: u64 = 1 << 2;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor Timer Interrupt Pending (`VSTIP`).
pub(super) const VSTI_BIT: u64 = 1 << 6;
/// `mip`/`hip`/`hvip` bit for Virtual Supervisor External Interrupt Pending (`VSEIP`).
pub(super) const VSEI_BIT: u64 = 1 << 10;

/// Platform lines in `mip` and their enables in `mie`: MSIP/MSIE, MTIP/MTIE, MEIP/MEIE.
/// SEIP stays in [`SUPERVISOR_INTERRUPTS`]. Its software bit is writable, and the
/// supervisor PLIC line is ORed at read time (privileged §3.1.9).
pub(super) const MACHINE_LINE_BITS: u64 = (1 << 3) | (1 << 7) | (1 << 11);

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
pub(super) const SATP_ASID_MASK: u64 = 0xFFFF << 44;
/// Implemented ASID bit mask in `satp` and `SFENCE.VMA` `rs2` (0 for ASIDLEN = 0).
pub(crate) const SATP_ASID_IMPLEMENTED_MASK: u64 = 0;
