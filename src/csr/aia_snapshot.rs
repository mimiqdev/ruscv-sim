//! Canonical per-Hart AIA section encoding (ADR-0008 §8).
//!
//! Plain snapshot data types are separate from the live `AiaState`; the
//! destructuring is exhaustive without `..` in both directions.

use super::addrs::hvictl;
use super::aia::{AiaFile, AiaMode, AiaState, AIA_MAX_GEILEN, AIA_SELECT_MASK};
use super::CsrFile;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};

pub(crate) const AIA_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
struct AiaFileSnapshot {
    eidelivery: bool,
    eithreshold: u8,
    eip: [u64; 4],
    eie: [u64; 4],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AiaStateSnapshot {
    mode: AiaMode,
    geilen: u8,
    miselect: u64,
    siselect: u64,
    vsiselect: u64,
    mvien: u64,
    mvip_bit1: bool,
    mvip_seip: bool,
    mvip_lcofi: bool,
    sie_extra: u64,
    hvien: u64,
    hvip13: bool,
    hvictl: u64,
    vsie_extra: u64,
    hgeie: u64,
    m_file: AiaFileSnapshot,
    s_file: AiaFileSnapshot,
    guest_files: Vec<AiaFileSnapshot>,
}

fn encode_file(w: &mut SnapshotWriter, file: &AiaFileSnapshot) {
    w.write_bool(file.eidelivery);
    w.write_u8(file.eithreshold);
    for &word in &file.eip {
        w.write_u64(word);
    }
    for &word in &file.eie {
        w.write_u64(word);
    }
}

fn decode_file(r: &mut SnapshotReader<'_>) -> Result<AiaFileSnapshot, SnapshotError> {
    let eidelivery = r.read_bool()?;
    let eithreshold = r.read_u8()?;
    let mut eip = [0u64; 4];
    let mut eie = [0u64; 4];
    for word in &mut eip {
        *word = r.read_u64()?;
    }
    for word in &mut eie {
        *word = r.read_u64()?;
    }
    // Identity 0 is reserved and read-only zero in bit 0 of eip0/eie0.
    if eip[0] & 1 != 0 || eie[0] & 1 != 0 {
        return Err(SnapshotError::malformed(
            "IMSIC pending/enable bit for reserved identity 0 is set",
        ));
    }
    Ok(AiaFileSnapshot {
        eidelivery,
        eithreshold,
        eip,
        eie,
    })
}

fn mode_tag(mode: AiaMode) -> Option<u8> {
    match mode {
        AiaMode::None => None,
        AiaMode::Aplic => Some(1),
        AiaMode::AplicImsic => Some(2),
    }
}

fn mode_from_tag(tag: u8) -> Option<AiaMode> {
    match tag {
        1 => Some(AiaMode::Aplic),
        2 => Some(AiaMode::AplicImsic),
        _ => None,
    }
}

impl AiaFileSnapshot {
    fn from_live(file: &AiaFile) -> Self {
        let AiaFile {
            eidelivery,
            eithreshold,
            eip,
            eie,
        } = file;
        Self {
            eidelivery: *eidelivery,
            eithreshold: *eithreshold,
            eip: *eip,
            eie: *eie,
        }
    }

    fn to_live(&self) -> AiaFile {
        AiaFile {
            eidelivery: self.eidelivery,
            eithreshold: self.eithreshold,
            eip: self.eip,
            eie: self.eie,
        }
    }
}

impl AiaStateSnapshot {
    fn from_live(state: &AiaState) -> Result<Self, SnapshotError> {
        // Exhaustive classification of every AiaState field without `..`.
        let AiaState {
            mode,
            geilen,
            miselect,
            siselect,
            vsiselect,
            mvien,
            mvip_bit1,
            mvip_seip,
            mvip_lcofi,
            sie_extra,
            hvien,
            hvip13,
            hvictl,
            vsie_extra,
            hgeie,
            m_file,
            s_file,
            guest_files,
        } = state;
        let Some(tag) = mode_tag(*mode) else {
            return Err(SnapshotError::malformed(
                "AIA state exists with AIA selection none",
            ));
        };
        if *geilen > AIA_MAX_GEILEN {
            return Err(SnapshotError::malformed("GEILEN exceeds 7"));
        }
        for (index, file) in guest_files.iter().enumerate() {
            if index >= usize::from(*geilen) && *file != AiaFile::default() {
                return Err(SnapshotError::malformed(
                    "unimplemented guest interrupt file holds non-reset state",
                ));
            }
        }
        let _ = tag;
        let guest = guest_files[..usize::from(*geilen)]
            .iter()
            .map(AiaFileSnapshot::from_live)
            .collect();
        Ok(Self {
            mode: *mode,
            geilen: *geilen,
            miselect: *miselect,
            siselect: *siselect,
            vsiselect: *vsiselect,
            mvien: *mvien,
            mvip_bit1: *mvip_bit1,
            mvip_seip: *mvip_seip,
            mvip_lcofi: *mvip_lcofi,
            sie_extra: *sie_extra,
            hvien: *hvien,
            hvip13: *hvip13,
            hvictl: *hvictl,
            vsie_extra: *vsie_extra,
            hgeie: *hgeie,
            m_file: AiaFileSnapshot::from_live(m_file),
            s_file: AiaFileSnapshot::from_live(s_file),
            guest_files: guest,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(AIA_SNAPSHOT_SCHEMA_VERSION);
        w.write_u8(mode_tag(self.mode).expect("AIA snapshot mode is never none"));
        w.write_u8(self.geilen);
        w.write_u64(self.miselect);
        w.write_u64(self.siselect);
        w.write_u64(self.vsiselect);
        w.write_u64(self.mvien);
        w.write_bool(self.mvip_bit1);
        w.write_bool(self.mvip_seip);
        w.write_bool(self.mvip_lcofi);
        w.write_u64(self.sie_extra);
        w.write_u64(self.hvien);
        w.write_bool(self.hvip13);
        w.write_u64(self.hvictl);
        w.write_u64(self.vsie_extra);
        w.write_u64(self.hgeie);
        encode_file(&mut w, &self.m_file);
        encode_file(&mut w, &self.s_file);
        w.write_u64(self.guest_files.len() as u64);
        for file in &self.guest_files {
            encode_file(&mut w, file);
        }
        w.into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != AIA_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: AIA_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let mode = mode_from_tag(r.read_u8()?)
            .ok_or_else(|| SnapshotError::malformed("invalid AIA snapshot selection tag"))?;
        let geilen = r.read_u8()?;
        if geilen > AIA_MAX_GEILEN {
            return Err(SnapshotError::malformed("GEILEN exceeds 7 in AIA section"));
        }
        let miselect = r.read_u64()?;
        let siselect = r.read_u64()?;
        let vsiselect = r.read_u64()?;
        if miselect > AIA_SELECT_MASK || siselect > AIA_SELECT_MASK || vsiselect > AIA_SELECT_MASK {
            return Err(SnapshotError::malformed(
                "AI *iselect value exceeds the implemented 9-bit range",
            ));
        }
        let mvien = r.read_u64()?;
        let mvip_bit1 = r.read_bool()?;
        let mvip_seip = r.read_bool()?;
        let mvip_lcofi = r.read_bool()?;
        let sie_extra = r.read_u64()?;
        let hvien = r.read_u64()?;
        let hvip13 = r.read_bool()?;
        let hvictl = r.read_u64()?;
        let vsie_extra = r.read_u64()?;
        let hgeie = r.read_u64()?;
        let allowed_mvien = (1 << 1) | (1 << 9) | (1 << 13);
        if mvien & !allowed_mvien != 0
            || sie_extra & !allowed_mvien != 0
            || hvien & !(1 << 13) != 0
            || vsie_extra & !(1 << 13) != 0
            || hvictl & !hvictl::WRITABLE != 0
        {
            return Err(SnapshotError::malformed(
                "AIA CSR bits outside the implemented writable masks",
            ));
        }
        let hgeie_mask = if geilen == 0 {
            0
        } else {
            (1u64 << (geilen + 1)) - 2
        };
        if hgeie & !hgeie_mask != 0 {
            return Err(SnapshotError::malformed("hgeie enables bits beyond GEILEN"));
        }
        let m_file = decode_file(&mut r)?;
        let s_file = decode_file(&mut r)?;
        let guest_count = usize::try_from(r.read_u64()?)
            .map_err(|_| SnapshotError::malformed("guest file count exceeds usize"))?;
        if guest_count != usize::from(geilen) {
            return Err(SnapshotError::malformed(format!(
                "guest file count {guest_count} does not match GEILEN {geilen}"
            )));
        }
        let mut guest_files = Vec::with_capacity(guest_count);
        for _ in 0..guest_count {
            guest_files.push(decode_file(&mut r)?);
        }
        r.finish()?;
        Ok(Self {
            mode,
            geilen,
            miselect,
            siselect,
            vsiselect,
            mvien,
            mvip_bit1,
            mvip_seip,
            mvip_lcofi,
            sie_extra,
            hvien,
            hvip13,
            hvictl,
            vsie_extra,
            hgeie,
            m_file,
            s_file,
            guest_files,
        })
    }

    fn install_into(self, state: &mut AiaState) -> Result<(), SnapshotError> {
        if self.mode != state.mode || self.geilen != state.geilen {
            return Err(SnapshotError::malformed(format!(
                "AIA section selection/GEILEN {:?}/{} does not match configuration {:?}/{}",
                self.mode, self.geilen, state.mode, state.geilen
            )));
        }
        let mut guest_files = [AiaFile::default(); AIA_MAX_GEILEN as usize];
        for (slot, file) in guest_files
            .iter_mut()
            .take(usize::from(self.geilen))
            .zip(self.guest_files.iter())
        {
            *slot = file.to_live();
        }
        *state = AiaState {
            mode: self.mode,
            geilen: self.geilen,
            miselect: self.miselect,
            siselect: self.siselect,
            vsiselect: self.vsiselect,
            mvien: self.mvien,
            mvip_bit1: self.mvip_bit1,
            mvip_seip: self.mvip_seip,
            mvip_lcofi: self.mvip_lcofi,
            sie_extra: self.sie_extra,
            hvien: self.hvien,
            hvip13: self.hvip13,
            hvictl: self.hvictl,
            vsie_extra: self.vsie_extra,
            hgeie: self.hgeie,
            m_file: self.m_file.to_live(),
            s_file: self.s_file.to_live(),
            guest_files,
        };
        Ok(())
    }
}

impl CsrFile {
    /// Encode this Hart's AIA section, or `None` when AIA is off.
    pub(crate) fn snapshot_aia_bytes(&self) -> Result<Option<Vec<u8>>, SnapshotError> {
        let Some(aia) = self.aia.as_deref() else {
            return Ok(None);
        };
        Ok(Some(AiaStateSnapshot::from_live(aia)?.encode()))
    }

    /// Validate an AIA section against the reconstructed configuration.
    pub(crate) fn validate_aia_snapshot_bytes(
        schema_version: u32,
        bytes: &[u8],
        mode: AiaMode,
        geilen: u8,
    ) -> Result<(), SnapshotError> {
        if schema_version != AIA_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: AIA_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = AiaStateSnapshot::decode(bytes)?;
        if snapshot.mode != mode || snapshot.geilen != geilen {
            return Err(SnapshotError::malformed(format!(
                "AIA section selection/GEILEN {:?}/{} conflicts with configured {:?}/{}",
                snapshot.mode, snapshot.geilen, mode, geilen
            )));
        }
        Ok(())
    }

    /// Install a captured AIA section into this fresh AIA-enabled CSR file.
    pub(crate) fn restore_aia_snapshot_bytes(
        &mut self,
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(), SnapshotError> {
        if schema_version != AIA_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: AIA_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = AiaStateSnapshot::decode(bytes)?;
        let Some(state) = self.aia.as_deref_mut() else {
            return Err(SnapshotError::malformed(
                "AIA section present but reconstructed Hart has AIA off",
            ));
        };
        snapshot.install_into(state)
    }
}
