//! Per-Hart architectural state for the RVV 1.0 (`V`) extension.

use std::any::Any;

use crate::core::observation::VectorRegisterWrite;
use crate::csr::CsrAccess;
use crate::ext::ExtensionState;
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};

/// Architectural `ELEN` in bits for RVV 1.0 (`V`) on RV64.
pub const RVV_ELEN: u16 = 64;

/// Default vector register width `VLEN` in bits.
pub const RVV_DEFAULT_VLEN: u32 = 128;

/// Minimum supported `VLEN` in bits (`128`).
pub const RVV_MIN_VLEN: u32 = 128;

/// Maximum supported `VLEN` in bits (`65536`, RVV 1.0 §2).
pub const RVV_MAX_VLEN: u32 = 65536;

/// Value of `vtype` when `vill` (bit 63) is set and all other bits are zero (RVV 1.0 §3.4).
pub const VTYPE_VILL: u64 = 1u64 << 63;

/// Returns `true` iff `vlen` is a valid RVV `VLEN` (power of two in `128..=65536`).
#[inline]
pub const fn is_valid_vlen(vlen: u32) -> bool {
    vlen >= RVV_MIN_VLEN && vlen <= RVV_MAX_VLEN && vlen.is_power_of_two()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RvvCsrSnapshot {
    vstart: u64,
    vxsat: bool,
    vxrm: u8,
    vl: u64,
    vtype: u64,
}

/// Per-Hart RVV 1.0 architectural state (`v0..v31`, `vstart`, `vxsat`, `vxrm`, `vl`, `vtype`).
#[derive(Debug)]
pub struct RvvState {
    vlen: u32,
    vregs: Vec<u8>,
    vstart: u64,
    vxsat: bool,
    vxrm: u8,
    vl: u64,
    vtype: u64,
    undo_active: bool,
    undo_dirty_mask: u32,
    undo_csrs: RvvCsrSnapshot,
    undo_vregs: Vec<u8>,
}

impl Clone for RvvState {
    fn clone(&self) -> Self {
        Self {
            vlen: self.vlen,
            vregs: self.vregs.clone(),
            vstart: self.vstart,
            vxsat: self.vxsat,
            vxrm: self.vxrm,
            vl: self.vl,
            vtype: self.vtype,
            undo_active: false,
            undo_dirty_mask: 0,
            undo_csrs: RvvCsrSnapshot::default(),
            undo_vregs: Vec::new(),
        }
    }
}

impl PartialEq for RvvState {
    fn eq(&self, other: &Self) -> bool {
        self.vlen == other.vlen
            && self.vregs == other.vregs
            && self.vstart == other.vstart
            && self.vxsat == other.vxsat
            && self.vxrm == other.vxrm
            && self.vl == other.vl
            && self.vtype == other.vtype
    }
}

impl Eq for RvvState {}

impl RvvState {
    /// Creates fresh reset RVV state for a validated `vlen` (power of two in `128..=65536`).
    ///
    /// # Panics
    ///
    /// Panics if `vlen` is not a power of two in `128..=65536`.
    pub(crate) fn new_validated(vlen: u32) -> Self {
        assert!(is_valid_vlen(vlen), "invalid RVV VLEN {vlen}");
        let vlenb = (vlen / 8) as usize;
        Self {
            vlen,
            vregs: vec![0u8; 32 * vlenb],
            vstart: 0,
            vxsat: false,
            vxrm: 0,
            vl: 0,
            vtype: VTYPE_VILL,
            undo_active: false,
            undo_dirty_mask: 0,
            undo_csrs: RvvCsrSnapshot::default(),
            undo_vregs: Vec::new(),
        }
    }

    /// Resets all RVV architectural state to architectural reset defaults (`vtype = vill`, `vl = 0`).
    pub fn reset(&mut self) {
        self.vregs.fill(0);
        self.vstart = 0;
        self.vxsat = false;
        self.vxrm = 0;
        self.vl = 0;
        self.vtype = VTYPE_VILL;
        self.undo_active = false;
        self.undo_dirty_mask = 0;
    }

    /// Configured `VLEN` in bits (`128..=65536`).
    #[inline]
    pub const fn vlen(&self) -> u32 {
        self.vlen
    }

    /// Vector register length in bytes (`VLEN / 8`, CSR `vlenb`).
    #[inline]
    pub const fn vlenb(&self) -> u64 {
        (self.vlen / 8) as u64
    }

    /// Current `vstart` CSR value (masked to `0..VLEN`).
    #[inline]
    pub const fn vstart(&self) -> u64 {
        self.vstart
    }

    /// Sets `vstart`, WARL-masked to `(VLEN - 1)` per RVV 1.0 §3.7.
    #[inline]
    pub fn set_vstart(&mut self, value: u64) {
        self.vstart = value & (u64::from(self.vlen) - 1);
    }

    /// Current `vxsat` fixed-point saturation flag (bit 0).
    #[inline]
    pub const fn vxsat(&self) -> bool {
        self.vxsat
    }

    /// Sets `vxsat` (bit 0).
    #[inline]
    pub fn set_vxsat(&mut self, value: bool) {
        self.vxsat = value;
    }

    /// Current `vxrm` fixed-point rounding mode (bits `1:0`).
    #[inline]
    pub const fn vxrm(&self) -> u8 {
        self.vxrm
    }

    /// Sets `vxrm`, WARL-masked to bits `1:0`.
    #[inline]
    pub fn set_vxrm(&mut self, value: u8) {
        self.vxrm = value & 0x3;
    }

    /// Combined `vcsr` view (`(vxrm << 1) | vxsat`, bits `2:0`).
    #[inline]
    pub const fn vcsr(&self) -> u64 {
        ((self.vxrm as u64) << 1) | (self.vxsat as u64)
    }

    /// Writes `vcsr`, updating `vxsat` (bit 0) and `vxrm` (bits `2:1`).
    #[inline]
    pub fn set_vcsr(&mut self, value: u64) {
        self.vxsat = (value & 1) != 0;
        self.vxrm = ((value >> 1) & 0x3) as u8;
    }

    /// Current vector length `vl`.
    #[inline]
    pub const fn vl(&self) -> u64 {
        self.vl
    }

    /// Current `vtype` CSR value.
    #[inline]
    pub const fn vtype(&self) -> u64 {
        self.vtype
    }

    /// Updates `vl` and `vtype` together.
    #[inline]
    pub(crate) fn set_vl_vtype(&mut self, vl: u64, vtype: u64) {
        self.vl = vl;
        self.vtype = vtype;
    }

    /// Updates `vl` alone (used by fault-only-first loads when shortening `vl`).
    #[inline]
    pub(crate) fn set_vl(&mut self, vl: u64) {
        self.vl = vl;
    }

    /// Returns `true` when `vtype.vill` (bit 63) is set.
    #[inline]
    pub const fn vill(&self) -> bool {
        (self.vtype & VTYPE_VILL) != 0
    }

    /// Returns `true` when `vtype` is legal and `vma` (bit 7) is set (mask-agnostic).
    #[inline]
    pub const fn vma(&self) -> bool {
        !self.vill() && ((self.vtype >> 7) & 1) != 0
    }

    /// Returns `true` when `vtype` is legal and `vta` (bit 6) is set (tail-agnostic).
    #[inline]
    pub const fn vta(&self) -> bool {
        !self.vill() && ((self.vtype >> 6) & 1) != 0
    }

    /// Decoded `SEW` in bits (`8`, `16`, `32`, or `64`), or `None` when `vill` or reserved.
    #[inline]
    pub const fn sew_bits(&self) -> Option<u16> {
        if self.vill() {
            return None;
        }
        match (self.vtype >> 3) & 0b111 {
            0 => Some(8),
            1 => Some(16),
            2 => Some(32),
            3 => Some(64),
            _ => None,
        }
    }

    /// Decoded `LMUL * 8` (`1`, `2`, `4`, `8`, `16`, `32`, `64`), or `None` when `vill` or reserved.
    #[inline]
    pub const fn lmul_eighths(&self) -> Option<u8> {
        if self.vill() {
            return None;
        }
        match self.vtype & 0b111 {
            0 => Some(8),
            1 => Some(16),
            2 => Some(32),
            3 => Some(64),
            5 => Some(1),
            6 => Some(2),
            7 => Some(4),
            _ => None,
        }
    }

    /// Computed `VLMAX = (VLEN * LMUL) / SEW`, or `None` when `vtype` has `vill` or is illegal.
    #[inline]
    pub fn vlmax(&self) -> Option<u64> {
        let sew = u64::from(self.sew_bits()?);
        let lmul_eighths = u64::from(self.lmul_eighths()?);
        if sew > 8 * lmul_eighths {
            return None;
        }
        Some((u64::from(self.vlen) * lmul_eighths) / (8 * sew))
    }

    /// Borrows the raw byte slice of architectural vector register `reg` (`0..32`).
    ///
    /// # Panics
    ///
    /// Panics if `reg >= 32`.
    #[inline]
    pub fn vreg(&self, reg: u8) -> &[u8] {
        assert!(reg < 32, "vector register index {reg} out of range");
        let vlenb = (self.vlen / 8) as usize;
        let start = usize::from(reg) * vlenb;
        &self.vregs[start..start + vlenb]
    }

    /// Mutably borrows the raw byte slice of architectural vector register `reg` (`0..32`).
    ///
    /// # Panics
    ///
    /// Panics if `reg >= 32`.
    #[inline]
    pub fn vreg_mut(&mut self, reg: u8) -> &mut [u8] {
        assert!(reg < 32, "vector register index {reg} out of range");
        self.save_undo_vreg(reg);
        let vlenb = (self.vlen / 8) as usize;
        let start = usize::from(reg) * vlenb;
        &mut self.vregs[start..start + vlenb]
    }

    /// Reads raw little-endian bytes from vector register `reg` (`dst.len() == vlenb`).
    ///
    /// # Panics
    ///
    /// Panics if `reg >= 32` or `dst.len() != vlenb`.
    #[inline]
    pub fn read_vreg(&self, reg: u8, dst: &mut [u8]) {
        let src = self.vreg(reg);
        assert_eq!(dst.len(), src.len(), "destination slice must match vlenb");
        dst.copy_from_slice(src);
    }

    /// Writes raw little-endian bytes into vector register `reg` (`src.len() == vlenb`).
    ///
    /// # Panics
    ///
    /// Panics if `reg >= 32` or `src.len() != vlenb`.
    #[inline]
    pub fn write_vreg(&mut self, reg: u8, src: &[u8]) {
        let dst = self.vreg_mut(reg);
        assert_eq!(src.len(), dst.len(), "source slice must match vlenb");
        dst.copy_from_slice(src);
    }

    /// Reads an 8-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn read_elem_u8(&self, base_reg: u8, elem: usize) -> u8 {
        let offset = self.elem_byte_offset(base_reg, elem, 1);
        self.vregs[offset]
    }

    /// Reads a little-endian 16-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn read_elem_u16(&self, base_reg: u8, elem: usize) -> u16 {
        let offset = self.elem_byte_offset(base_reg, elem, 2);
        u16::from_le_bytes(self.vregs[offset..offset + 2].try_into().unwrap())
    }

    /// Reads a little-endian 32-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn read_elem_u32(&self, base_reg: u8, elem: usize) -> u32 {
        let offset = self.elem_byte_offset(base_reg, elem, 4);
        u32::from_le_bytes(self.vregs[offset..offset + 4].try_into().unwrap())
    }

    /// Reads a little-endian 64-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn read_elem_u64(&self, base_reg: u8, elem: usize) -> u64 {
        let offset = self.elem_byte_offset(base_reg, elem, 8);
        u64::from_le_bytes(self.vregs[offset..offset + 8].try_into().unwrap())
    }

    /// Writes an 8-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn write_elem_u8(&mut self, base_reg: u8, elem: usize, val: u8) {
        let offset = self.elem_write_offset(base_reg, elem, 1);
        self.vregs[offset] = val;
    }

    /// Writes a little-endian 16-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn write_elem_u16(&mut self, base_reg: u8, elem: usize, val: u16) {
        let offset = self.elem_write_offset(base_reg, elem, 2);
        self.vregs[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
    }

    /// Writes a little-endian 32-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn write_elem_u32(&mut self, base_reg: u8, elem: usize, val: u32) {
        let offset = self.elem_write_offset(base_reg, elem, 4);
        self.vregs[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    /// Writes a little-endian 64-bit element starting from register group base `base_reg`.
    #[inline]
    pub fn write_elem_u64(&mut self, base_reg: u8, elem: usize, val: u64) {
        let offset = self.elem_write_offset(base_reg, elem, 8);
        self.vregs[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    /// Reads `width_bytes` (`1`, `2`, `4`, or `8`) from element `elem` in register group `base_reg`.
    #[inline]
    pub(crate) fn read_elem_bytes(
        &self,
        base_reg: u8,
        elem: usize,
        width_bytes: usize,
        out: &mut [u8],
    ) {
        let offset = self.elem_byte_offset(base_reg, elem, width_bytes);
        out[..width_bytes].copy_from_slice(&self.vregs[offset..offset + width_bytes]);
    }

    /// Writes `width_bytes` (`1`, `2`, `4`, or `8`) into element `elem` in register group `base_reg`.
    #[inline]
    pub(crate) fn write_elem_bytes(
        &mut self,
        base_reg: u8,
        elem: usize,
        width_bytes: usize,
        data: &[u8],
    ) {
        let offset = self.elem_write_offset(base_reg, elem, width_bytes);
        self.vregs[offset..offset + width_bytes].copy_from_slice(&data[..width_bytes]);
    }

    /// Reads an unsigned `index_bytes` (`1`, `2`, `4`, or `8`) element from `vs2` and zero-extends to `u64`.
    #[inline]
    pub(crate) fn read_index_u64(&self, vs2: u8, elem: usize, index_bytes: usize) -> u64 {
        let offset = self.elem_byte_offset(vs2, elem, index_bytes);
        let mut padded = [0u8; 8];
        padded[..index_bytes].copy_from_slice(&self.vregs[offset..offset + index_bytes]);
        u64::from_le_bytes(padded)
    }

    #[inline]
    fn save_undo_vreg(&mut self, reg: u8) {
        if !self.undo_active {
            return;
        }
        let bit = 1u32 << reg;
        if (self.undo_dirty_mask & bit) != 0 {
            return;
        }
        self.save_undo_vreg_copy(reg, bit);
    }

    #[inline(never)]
    fn save_undo_vreg_copy(&mut self, reg: u8, bit: u32) {
        self.undo_dirty_mask |= bit;
        let vlenb = (self.vlen / 8) as usize;
        let total = 32 * vlenb;
        if self.undo_vregs.len() != total {
            self.undo_vregs.resize(total, 0);
        }
        let start = usize::from(reg) * vlenb;
        let end = start + vlenb;
        self.undo_vregs[start..end].copy_from_slice(&self.vregs[start..end]);
    }

    #[inline]
    fn elem_write_offset(&mut self, base_reg: u8, elem: usize, width_bytes: usize) -> usize {
        let offset = self.elem_byte_offset(base_reg, elem, width_bytes);
        if self.undo_active && width_bytes > 0 {
            let vlenb = (self.vlen / 8) as usize;
            let first_reg = (offset / vlenb) as u8;
            self.save_undo_vreg(first_reg);
            let last_reg = ((offset + width_bytes - 1) / vlenb) as u8;
            if last_reg != first_reg {
                self.save_undo_vreg(last_reg);
            }
        }
        offset
    }

    #[inline]
    fn elem_byte_offset(&self, base_reg: u8, elem: usize, width_bytes: usize) -> usize {
        assert!(
            base_reg < 32,
            "vector register index {base_reg} out of range"
        );
        let vlenb = (self.vlen / 8) as usize;
        let offset = usize::from(base_reg) * vlenb + elem * width_bytes;
        assert!(
            offset + width_bytes <= self.vregs.len(),
            "vector element byte range {offset}..{} exceeds register file",
            offset + width_bytes
        );
        offset
    }
}

impl Default for RvvState {
    fn default() -> Self {
        Self::new_validated(RVV_DEFAULT_VLEN)
    }
}

impl ExtensionState for RvvState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn observe_delta(
        &self,
        before: &dyn ExtensionState,
        csr_writes: &mut Vec<CsrAccess>,
        vrf_writes: &mut Vec<VectorRegisterWrite>,
    ) {
        let Some(before) = before.as_any().downcast_ref::<RvvState>() else {
            return;
        };
        if before.vlen != self.vlen {
            return;
        }
        let csr_deltas = [
            (super::CSR_VSTART, before.vstart, self.vstart),
            (
                super::CSR_VXSAT,
                u64::from(before.vxsat),
                u64::from(self.vxsat),
            ),
            (
                super::CSR_VXRM,
                u64::from(before.vxrm),
                u64::from(self.vxrm),
            ),
            (super::CSR_VL, before.vl, self.vl),
            (super::CSR_VTYPE, before.vtype, self.vtype),
        ];
        for (addr, old_value, new_value) in csr_deltas {
            if old_value != new_value && !csr_writes.iter().any(|c| c.addr == addr) {
                csr_writes.push(CsrAccess {
                    addr,
                    old_value: Some(old_value),
                    new_value,
                    wrote: true,
                });
            }
        }
        for index in 0u8..32 {
            let before_bytes = before.vreg(index);
            let after_bytes = self.vreg(index);
            if before_bytes != after_bytes {
                vrf_writes.push(VectorRegisterWrite {
                    index,
                    before: before_bytes.to_vec(),
                    after: after_bytes.to_vec(),
                });
            }
        }
    }

    #[inline]
    fn supports_in_place_undo(&self) -> bool {
        true
    }

    #[inline]
    fn begin_undo(&mut self) {
        self.undo_active = true;
        self.undo_dirty_mask = 0;
        self.undo_csrs = RvvCsrSnapshot {
            vstart: self.vstart,
            vxsat: self.vxsat,
            vxrm: self.vxrm,
            vl: self.vl,
            vtype: self.vtype,
        };
    }

    #[inline]
    fn commit_undo(&mut self) {
        self.undo_active = false;
        self.undo_dirty_mask = 0;
    }

    #[inline]
    fn rollback_undo(&mut self) -> bool {
        if !self.undo_active {
            return false;
        }
        self.vstart = self.undo_csrs.vstart;
        self.vxsat = self.undo_csrs.vxsat;
        self.vxrm = self.undo_csrs.vxrm;
        self.vl = self.undo_csrs.vl;
        self.vtype = self.undo_csrs.vtype;
        let vlenb = (self.vlen / 8) as usize;
        let mut mask = self.undo_dirty_mask;
        while mask != 0 {
            let reg = mask.trailing_zeros() as usize;
            let start = reg * vlenb;
            let end = start + vlenb;
            self.vregs[start..end].copy_from_slice(&self.undo_vregs[start..end]);
            mask &= mask - 1;
        }
        self.undo_dirty_mask = 0;
        self.undo_active = false;
        true
    }

    fn snapshot_state(&self) -> Result<SnapshotSection, SnapshotError> {
        let Self {
            vlen,
            vregs,
            vstart,
            vxsat,
            vxrm,
            vl,
            vtype,
            undo_active,
            undo_dirty_mask,
            undo_csrs,
            undo_vregs,
        } = self;
        // The transaction-only undo snapshot is step-transient and is never
        // captured; an active undo transaction is illegal at a boundary.
        if *undo_active || *undo_dirty_mask != 0 {
            return Err(SnapshotError::malformed(
                "RVV undo transaction is active at checkpoint boundary",
            ));
        }
        let _ = (undo_csrs, undo_vregs);
        let vlenb = (*vlen / 8) as usize;
        if vregs.len() != 32 * vlenb {
            return Err(SnapshotError::malformed(
                "RVV register file length does not match VLEN",
            ));
        }
        let mut w = SnapshotWriter::new();
        w.write_u32(*vlen);
        w.write_u64(vregs.len() as u64);
        w.write_bytes(vregs);
        w.write_u64(*vstart);
        w.write_bool(*vxsat);
        w.write_u8(*vxrm);
        w.write_u64(*vl);
        w.write_u64(*vtype);
        Ok(SnapshotSection::new(1, w.into_bytes()))
    }

    fn restore_state(&mut self, schema_version: u32, bytes: &[u8]) -> Result<(), SnapshotError> {
        if schema_version != 1 {
            return Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: schema_version,
            });
        }
        let mut r = SnapshotReader::new(bytes);
        let vlen = r.read_u32()?;
        if vlen != self.vlen {
            return Err(SnapshotError::malformed(format!(
                "RVV section VLEN {vlen} does not match configured VLEN {}",
                self.vlen
            )));
        }
        let vregs_len = usize::try_from(r.read_u64()?)
            .map_err(|_| SnapshotError::malformed("RVV register length exceeds usize"))?;
        let expected_vregs_len = 32usize
            .checked_mul((vlen / 8) as usize)
            .ok_or_else(|| SnapshotError::malformed("RVV register length overflow"))?;
        if vregs_len != expected_vregs_len {
            return Err(SnapshotError::malformed(format!(
                "RVV register file length {vregs_len} does not match VLEN {vlen}"
            )));
        }
        let vregs = r.read_bytes(vregs_len)?.to_vec();
        let vstart = r.read_u64()?;
        if vstart >= u64::from(vlen) {
            return Err(SnapshotError::malformed(format!(
                "RVV vstart {vstart} is outside VLEN {vlen}"
            )));
        }
        let vxsat = r.read_bool()?;
        let vxrm = r.read_u8()?;
        if vxrm > 3 {
            return Err(SnapshotError::malformed(format!(
                "RVV vxrm {vxrm} is outside 0..=3"
            )));
        }
        let vl = r.read_u64()?;
        let vtype = r.read_u64()?;
        r.finish()?;
        let Self {
            vlen: self_vlen,
            vregs: self_vregs,
            vstart: self_vstart,
            vxsat: self_vxsat,
            vxrm: self_vxrm,
            vl: self_vl,
            vtype: self_vtype,
            undo_active,
            undo_dirty_mask,
            undo_csrs,
            undo_vregs,
        } = self;
        if *self_vlen != vlen {
            return Err(SnapshotError::malformed("RVV VLEN changed during restore"));
        }
        *self_vregs = vregs;
        *self_vstart = vstart;
        *self_vxsat = vxsat;
        *self_vxrm = vxrm;
        *self_vl = vl;
        *self_vtype = vtype;
        *undo_active = false;
        *undo_dirty_mask = 0;
        *undo_csrs = RvvCsrSnapshot::default();
        undo_vregs.clear();
        Ok(())
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::ext::ExtensionState;

    #[test]
    fn rvv_state_snapshot_round_trips_and_rejects_bad_version() {
        let mut state = RvvState::new_validated(256);
        state.set_vstart(3);
        state.set_vxsat(true);
        state.set_vxrm(2);
        state.set_vl_vtype(5, 0x5);
        state.write_vreg(7, &[0x5a; 32]);
        state.begin_undo();
        state.commit_undo();
        let section = state.snapshot_state().unwrap();
        assert_eq!(section.schema_version, 1);
        let mut fresh = RvvState::new_validated(256);
        fresh
            .restore_state(section.schema_version, &section.bytes)
            .unwrap();
        assert_eq!(fresh, state);
        let again = fresh.snapshot_state().unwrap();
        assert_eq!(again, section);
        let mut wrong = RvvState::new_validated(128);
        assert!(wrong.restore_state(1, &section.bytes).is_err());
        let mut bad_version = RvvState::new_validated(256);
        assert!(matches!(
            bad_version.restore_state(2, &section.bytes),
            Err(SnapshotError::UnsupportedVersion {
                expected: 1,
                found: 2
            })
        ));
    }

    #[test]
    fn rvv_active_undo_transaction_is_refused_at_boundary() {
        let mut state = RvvState::new_validated(128);
        state.begin_undo();
        assert!(state.snapshot_state().is_err());
    }
}
