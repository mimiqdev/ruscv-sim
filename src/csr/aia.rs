//! RISC-V Advanced Interrupt Architecture (AIA) Hart state.
//!
//! The AIA selection and `GEILEN` are Machine construction configuration; with
//! AIA off no state here is allocated and every existing observable is
//! unchanged (ADR-0008 §3).

/// Machine-level selection of the Advanced Interrupt Architecture.
///
/// `None` is the default and keeps the PLIC and the pre-AIA CSR/checkpoint
/// surface byte-for-byte. `Aplic` enables the `Smaia`/`Ssaia` CSRs and an
/// APLIC in direct mode without an IMSIC; `AplicImsic` adds the IMSIC Hart
/// interrupt files. The rule that the Hart capabilities and the Platform
/// controller derive from the same selection is enforced at construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiaMode {
    /// AIA off: PLIC, no AIA CSRs, no IMSIC (the default).
    #[default]
    None,
    /// `Smaia`/`Ssaia` CSRs with an APLIC in direct-delivery mode, no IMSIC.
    Aplic,
    /// `Smaia`/`Ssaia` CSRs with an APLIC in MSI mode and a per-Hart IMSIC.
    AplicImsic,
}

impl AiaMode {
    /// True when the AIA CSRs exist for this selection.
    #[inline]
    pub const fn has_csrs(self) -> bool {
        !matches!(self, Self::None)
    }

    /// True when a per-Hart IMSIC is present for this selection.
    #[inline]
    pub const fn has_imsic(self) -> bool {
        matches!(self, Self::AplicImsic)
    }

    /// Canonical lowercase name used by the checkpoint configuration record.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Aplic => "aplic",
            Self::AplicImsic => "aplic-imsic",
        }
    }

    /// Parses the checkpoint configuration-record name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "aplic" => Some(Self::Aplic),
            "aplic-imsic" => Some(Self::AplicImsic),
            _ => None,
        }
    }
}
