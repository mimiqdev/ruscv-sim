//! Selectable RISC-V ISA profiles and built-in composition recipes.

use std::sync::Arc;

/// Selectable Machine ISA profile (contract D3).
///
/// The profile is Machine composition configuration fixed for the Machine's
/// lifetime. The Hart applies every profile-dependent rule: parcel fetch,
/// IALIGN, `misa`, `xepc`/`dpc` legality, and the floating-point state and
/// CSR rules (contract D5/D6). The Machine-level default is `rv64imafdc`
/// (ADR-0003 2026-11-04 default-profile amendment, contract D2); the raw
/// `RiscvCore` compatibility constructors stay `rv64ima` by explicit
/// selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsaProfile {
    /// RV64IMA/Zicsr + Zifencei, IALIGN=32, `misa` `0x8000000000141101`.
    Rv64ima,
    /// The `rv64ima` profile plus Zca, IALIGN=16, `misa` `0x8000000000141105`.
    Rv64imac,
    /// RV64IMA + F + D, IALIGN=32, `misa` `0x8000000000141129`.
    Rv64imafd,
    /// `rv64imafd` plus Zca and Zcd, IALIGN=16, `misa`
    /// `0x800000000014112D`. The Machine composition default (contract D2).
    #[default]
    Rv64imafdc,
    /// `rv64imafdc` plus the RVA23 non-vector mandatory scalar extensions
    /// (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`,
    /// `Zicboz`, `Zicbop`/`Zic64b`, `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`,
    /// `Zihintntl`, `Zicclsm`), IALIGN=16, `misa` `0x800000000014112D`.
    Rva23Scalar,
    /// Full `RVA23U64` preset recipe: `Rva23Scalar` plus `RVV 1.0 (VLEN=128)` +
    /// `Zvbb` + `Zvfhmin` + `Supm` (`pointer_masking = true`) + `Sv57`,
    /// IALIGN=16, `misa` `0x800000000034112D`.
    Rva23U64,
    /// Full `RVA23S64` preset recipe: `Rva23U64` plus `Sv57`, `PMP(16)`,
    /// `Supm` (`Smnpm`/`Ssnpm`/`Supm`), `Svinval`, `Svnapot`,
    /// `Smstateen`/`Ssstateen`, `Sscofpmf`, and `H` (Hypervisor 1.0 + `Sha`),
    /// IALIGN=16, `misa` `0x80000000003411AD`.
    Rva23S64,
}

impl IsaProfile {
    /// Built-in extension modules enabled by default for this profile's composition recipe
    /// (ADR-0005 §2.1.1). `Rva23Scalar` mounts all 11 migrated ratified RVA23 scalar modules:
    /// `Zba`, `Zbb`, `Zbs`, `Zcb`, `Zcmop`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`, `Zicond`,
    /// `Zimop`, and `Zawrs`. `Rva23U64` adds `RVV 1.0 (VLEN=128)` + `Zvbb` + `Zvfhmin`.
    pub fn builtin_extensions(self) -> Vec<Arc<dyn crate::ext::IsaExtension>> {
        match self {
            Self::Rva23Scalar => vec![
                crate::ext::zba_extension(),
                crate::ext::zbb_extension(),
                crate::ext::zbs_extension(),
                crate::ext::zcb_extension(),
                crate::ext::zcmop_extension(),
                crate::ext::zfa_extension(),
                crate::ext::zfhmin_extension(),
                crate::ext::zicbom_extension(),
                crate::ext::zicond_extension(),
                crate::ext::zimop_extension(),
                crate::ext::zawrs_extension(),
            ],
            Self::Rva23U64 | Self::Rva23S64 => vec![
                crate::ext::zba_extension(),
                crate::ext::zbb_extension(),
                crate::ext::zbs_extension(),
                crate::ext::zcb_extension(),
                crate::ext::zcmop_extension(),
                crate::ext::zfa_extension(),
                crate::ext::zfhmin_extension(),
                crate::ext::zicbom_extension(),
                crate::ext::zicond_extension(),
                crate::ext::zimop_extension(),
                crate::ext::zawrs_extension(),
                crate::ext::rvv_rva23_extension(crate::ext::rvv::RVV_DEFAULT_VLEN)
                    .expect("default RVV VLEN=128 is valid"),
            ],
            _ => Vec::new(),
        }
    }

    /// Read-only `misa` for this profile (contract D3).
    pub fn misa_value(self) -> u64 {
        match self {
            Self::Rv64ima => crate::csr::MISA_VALUE,
            Self::Rv64imac => crate::csr::MISA_VALUE | crate::csr::MISA_C_BIT,
            Self::Rv64imafd => {
                crate::csr::MISA_VALUE | crate::csr::MISA_F_BIT | crate::csr::MISA_D_BIT
            }
            Self::Rv64imafdc | Self::Rva23Scalar => {
                crate::csr::MISA_VALUE
                    | crate::csr::MISA_F_BIT
                    | crate::csr::MISA_D_BIT
                    | crate::csr::MISA_C_BIT
            }
            Self::Rva23U64 => {
                crate::csr::MISA_VALUE
                    | crate::csr::MISA_F_BIT
                    | crate::csr::MISA_D_BIT
                    | crate::csr::MISA_C_BIT
                    | crate::csr::MISA_V_BIT
            }
            Self::Rva23S64 => {
                crate::csr::MISA_VALUE
                    | crate::csr::MISA_F_BIT
                    | crate::csr::MISA_D_BIT
                    | crate::csr::MISA_C_BIT
                    | crate::csr::MISA_V_BIT
                    | crate::csr::MISA_H_BIT
            }
        }
    }

    /// IALIGN in bytes: 4 for `rv64ima`/`rv64imafd`, 2 for the compressed
    /// profiles (contract D5).
    pub fn ialign_bytes(self) -> u64 {
        if self.allows_compressed() {
            2
        } else {
            4
        }
    }

    /// True for the IALIGN=16 profiles (`rv64imac`, `rv64imafdc`, `rva23-scalar`, `rva23u64`, `rva23s64`).
    pub fn allows_compressed(self) -> bool {
        matches!(
            self,
            Self::Rv64imac | Self::Rv64imafdc | Self::Rva23Scalar | Self::Rva23U64 | Self::Rva23S64
        )
    }

    /// True for the profiles with the F extension (contract D2/D3).
    ///
    /// This is an explicit capability check, not an inference from
    /// compression.
    pub fn has_f(self) -> bool {
        matches!(
            self,
            Self::Rv64imafd
                | Self::Rv64imafdc
                | Self::Rva23Scalar
                | Self::Rva23U64
                | Self::Rva23S64
        )
    }

    /// True for the profiles with the D extension (contract D2/D3).
    pub fn has_d(self) -> bool {
        matches!(
            self,
            Self::Rv64imafd
                | Self::Rv64imafdc
                | Self::Rva23Scalar
                | Self::Rva23U64
                | Self::Rva23S64
        )
    }

    /// True for the profiles with architectural floating-point state (D5/D6).
    pub fn has_fp(self) -> bool {
        self.has_f() && self.has_d()
    }

    /// True for the profiles with the compressed FP loads and stores of Zcd
    /// (contract D8).
    ///
    /// Zcd is Zca plus D, so `rv64imafdc` and `rva23-scalar` have it:
    /// `rv64imac` has the compressed encodings but no FP state, and `rv64imafd`
    /// has D but IALIGN=32.
    pub fn has_zcd(self) -> bool {
        self.allows_compressed() && self.has_d()
    }

    /// True when the RVA23 non-vector mandatory scalar extensions are enabled.
    pub fn has_rva23_scalar(self) -> bool {
        matches!(self, Self::Rva23Scalar | Self::Rva23U64 | Self::Rva23S64)
    }

    /// True when the profile bundles built-in RVA23 vector extensions (`RVV 1.0` + `Zvbb` + `Zvfhmin`).
    pub const fn has_rva23_vector(self) -> bool {
        matches!(self, Self::Rva23U64 | Self::Rva23S64)
    }

    /// Default maximum hardware virtual-memory paging mode for this profile.
    pub const fn default_max_paging_mode(self) -> MaxPagingMode {
        match self {
            Self::Rva23Scalar | Self::Rva23U64 | Self::Rva23S64 => MaxPagingMode::Sv57,
            Self::Rv64ima | Self::Rv64imac | Self::Rv64imafd | Self::Rv64imafdc => {
                MaxPagingMode::Sv39
            }
        }
    }

    /// Default hardware Physical Memory Protection (PMP) entry count for this profile.
    pub const fn default_pmp_entries(self) -> PmpEntries {
        match self {
            Self::Rva23S64 => PmpEntries::Sixteen,
            Self::Rv64ima
            | Self::Rv64imac
            | Self::Rv64imafd
            | Self::Rv64imafdc
            | Self::Rva23Scalar
            | Self::Rva23U64 => PmpEntries::Disabled,
        }
    }

    /// Default Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) enablement for this profile.
    pub const fn default_pointer_masking(self) -> bool {
        matches!(self, Self::Rva23U64 | Self::Rva23S64)
    }

    /// Default `Svinval` (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) enablement.
    pub const fn default_svinval(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// Default `Svnapot` (64 KiB contiguous NAPOT PTE) enablement.
    pub const fn default_svnapot(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// `Svade` A/D page faults are enabled by default on RVA23S64 only.
    pub const fn default_svade(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// `Svadu` hardware A/D update control is opt-in for every preset.
    pub const fn default_svadu(self) -> bool {
        false
    }

    /// Default `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`/`sstateen0..3`) enablement.
    pub const fn default_ssstateen(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// Default `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`, `LCOFI`) enablement.
    pub const fn default_sscofpmf(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// Default `H` Hypervisor 1.0 extension (`V` state, `h*`/`vs*` CSRs) enablement.
    pub const fn default_hypervisor(self) -> bool {
        matches!(self, Self::Rva23S64)
    }

    /// Parse the approved CLI/facade profile name (contract D3).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "rv64ima" => Some(Self::Rv64ima),
            "rv64imac" => Some(Self::Rv64imac),
            "rv64imafd" => Some(Self::Rv64imafd),
            "rv64imafdc" => Some(Self::Rv64imafdc),
            "rva23-scalar" => Some(Self::Rva23Scalar),
            "rva23u64" => Some(Self::Rva23U64),
            "rva23s64" => Some(Self::Rva23S64),
            _ => None,
        }
    }

    /// The profile's canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rv64ima => "rv64ima",
            Self::Rv64imac => "rv64imac",
            Self::Rv64imafd => "rv64imafd",
            Self::Rv64imafdc => "rv64imafdc",
            Self::Rva23Scalar => "rva23-scalar",
            Self::Rva23U64 => "rva23u64",
            Self::Rva23S64 => "rva23s64",
        }
    }
}

/// Highest virtual-memory paging mode permitted in `satp.MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum MaxPagingMode {
    #[default]
    Sv39,
    Sv48,
    Sv57,
}

impl MaxPagingMode {
    /// Parses a CLI or config paging mode name (`"sv39"`, `"sv48"`, `"sv57"`).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "sv39" => Some(Self::Sv39),
            "sv48" => Some(Self::Sv48),
            "sv57" => Some(Self::Sv57),
            _ => None,
        }
    }

    /// Returns the canonical lowercase name (`"sv39"`, `"sv48"`, `"sv57"`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sv39 => "sv39",
            Self::Sv48 => "sv48",
            Self::Sv57 => "sv57",
        }
    }

    /// Number of page-table walk levels for this mode (`3`, `4`, or `5`).
    pub const fn levels(self) -> u64 {
        match self {
            Self::Sv39 => 3,
            Self::Sv48 => 4,
            Self::Sv57 => 5,
        }
    }

    /// Worst-case physical transactions per single-stage page-table walk under ADR-0004 (`levels + 2`).
    pub const fn max_walk_transactions(self) -> u64 {
        self.levels() + 2
    }

    /// Worst-case physical transactions per page-table walk under `(self, hypervisor)`:
    /// single-stage `w1 = levels + 2` when `hypervisor == false`, or two-stage
    /// `w1 * (w1 + 1)` when `hypervisor == true` (`levels*(w1+1) + (w1+2) + w1`).
    pub const fn max_walk_transactions_for_hypervisor(self, hypervisor: bool) -> u64 {
        let w1 = self.max_walk_transactions();
        if hypervisor {
            w1 * (w1 + 1)
        } else {
            w1
        }
    }
}

/// Error returned when an unsupported PMP entry count is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unsupported PMP entry count {0}: expected 0 or 16")]
pub struct InvalidPmpEntriesError(pub u8);

/// Supported Physical Memory Protection (PMP) entry counts (granularity `G = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PmpEntries {
    /// PMP disabled (`0` entries): all `pmpcfg*` and `pmpaddr*` remain read-only zero.
    #[default]
    Disabled = 0,
    /// 16 PMP entries (`pmpcfg0`/`pmpcfg2`, `pmpaddr0..15`) at granularity `G = 0` (4-byte).
    Sixteen = 16,
}

impl PmpEntries {
    /// Parses a CLI or config PMP entry count (`"0"` or `"16"`).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "0" => Some(Self::Disabled),
            "16" => Some(Self::Sixteen),
            _ => None,
        }
    }

    /// Validates an integer PMP entry count (`0` or `16`).
    pub const fn from_count(count: u8) -> Result<Self, InvalidPmpEntriesError> {
        match count {
            0 => Ok(Self::Disabled),
            16 => Ok(Self::Sixteen),
            other => Err(InvalidPmpEntriesError(other)),
        }
    }

    /// Returns the number of architectural PMP entries (`0` or `16`).
    pub const fn count(self) -> u8 {
        self as u8
    }

    /// Returns `true` when hardware PMP enforcement and CSRs are enabled (`16` entries).
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Sixteen)
    }
}

impl TryFrom<u8> for PmpEntries {
    type Error = InvalidPmpEntriesError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_count(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rva23s64_declarative_defaults_and_legacy_profile_preservation() {
        assert_eq!(IsaProfile::parse("rva23s64"), Some(IsaProfile::Rva23S64));
        assert_eq!(IsaProfile::Rva23S64.name(), "rva23s64");
        assert_eq!(IsaProfile::Rva23S64.misa_value(), 0x8000_0000_0034_11AD);
        assert_eq!(IsaProfile::Rva23S64.ialign_bytes(), 2);
        assert!(IsaProfile::Rva23S64.allows_compressed());
        assert!(IsaProfile::Rva23S64.has_fp());
        assert!(IsaProfile::Rva23S64.has_zcd());
        assert!(IsaProfile::Rva23S64.has_rva23_scalar());
        assert!(IsaProfile::Rva23S64.has_rva23_vector());
        assert_eq!(
            IsaProfile::Rva23S64.default_max_paging_mode(),
            MaxPagingMode::Sv57
        );
        assert_eq!(
            IsaProfile::Rva23S64.default_pmp_entries(),
            PmpEntries::Sixteen
        );
        assert!(IsaProfile::Rva23S64.default_pointer_masking());
        assert!(IsaProfile::Rva23S64.default_svinval());
        assert!(IsaProfile::Rva23S64.default_svnapot());
        assert!(IsaProfile::Rva23S64.default_ssstateen());
        assert!(IsaProfile::Rva23S64.default_sscofpmf());
        assert!(IsaProfile::Rva23S64.default_hypervisor());
        assert_eq!(IsaProfile::Rva23S64.builtin_extensions().len(), 12);

        for (isa, expected_paging, expected_pm) in [
            (IsaProfile::Rv64ima, MaxPagingMode::Sv39, false),
            (IsaProfile::Rv64imac, MaxPagingMode::Sv39, false),
            (IsaProfile::Rv64imafd, MaxPagingMode::Sv39, false),
            (IsaProfile::Rv64imafdc, MaxPagingMode::Sv39, false),
            (IsaProfile::Rva23Scalar, MaxPagingMode::Sv57, false),
            (IsaProfile::Rva23U64, MaxPagingMode::Sv57, true),
        ] {
            assert_eq!(isa.default_max_paging_mode(), expected_paging);
            assert_eq!(isa.default_pmp_entries(), PmpEntries::Disabled);
            assert_eq!(isa.default_pointer_masking(), expected_pm);
            assert!(!isa.default_svinval());
            assert!(!isa.default_svnapot());
            assert!(!isa.default_ssstateen());
            assert!(!isa.default_sscofpmf());
            assert!(!isa.default_hypervisor());
        }
    }
}
