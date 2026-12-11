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
}

impl IsaProfile {
    /// Built-in extension modules enabled by default for this profile's composition recipe
    /// (ADR-0005 §2.1.1). `Rva23Scalar` mounts all 11 migrated ratified RVA23 scalar modules:
    /// `Zba`, `Zbb`, `Zbs`, `Zcb`, `Zcmop`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`, `Zicond`,
    /// `Zimop`, and `Zawrs`.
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

    /// True for the IALIGN=16 profiles (`rv64imac`, `rv64imafdc`, `rva23-scalar`).
    pub fn allows_compressed(self) -> bool {
        matches!(self, Self::Rv64imac | Self::Rv64imafdc | Self::Rva23Scalar)
    }

    /// True for the profiles with the F extension (contract D2/D3).
    ///
    /// This is an explicit capability check, not an inference from
    /// compression.
    pub fn has_f(self) -> bool {
        matches!(self, Self::Rv64imafd | Self::Rv64imafdc | Self::Rva23Scalar)
    }

    /// True for the profiles with the D extension (contract D2/D3).
    pub fn has_d(self) -> bool {
        matches!(self, Self::Rv64imafd | Self::Rv64imafdc | Self::Rva23Scalar)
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
        self == Self::Rva23Scalar
    }

    /// Parse the approved CLI/facade profile name (contract D3).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "rv64ima" => Some(Self::Rv64ima),
            "rv64imac" => Some(Self::Rv64imac),
            "rv64imafd" => Some(Self::Rv64imafd),
            "rv64imafdc" => Some(Self::Rv64imafdc),
            "rva23-scalar" => Some(Self::Rva23Scalar),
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
        }
    }
}
