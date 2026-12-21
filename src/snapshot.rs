//! Shared canonical snapshot-hook vocabulary and little-endian codec helpers.
//!
//! This leaf module owns only plain-data encoding utilities reused by the
//! per-layer snapshot types.  It has no dependency on any simulator layer.

use std::fmt;

/// Versioned opaque state section returned by a snapshot hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSection {
    /// Schema version of `bytes` for the producing extension or device.
    pub schema_version: u32,
    /// Canonical little-endian section payload.
    pub bytes: Vec<u8>,
}

impl SnapshotSection {
    /// Creates a section with an explicit schema version and payload.
    pub const fn new(schema_version: u32, bytes: Vec<u8>) -> Self {
        Self {
            schema_version,
            bytes,
        }
    }
}

/// Failure reported by a snapshot hook or canonical codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    /// The state or device keeps its default hook and cannot be checkpointed.
    NotCheckpointable,
    /// A section used a schema version this build does not know.
    UnsupportedVersion {
        /// Version produced by this build.
        expected: u32,
        /// Version found in the checkpoint section.
        found: u32,
    },
    /// The section or container was malformed or failed canonical validation.
    Malformed(String),
}

impl SnapshotError {
    /// Convenience constructor for a malformed snapshot diagnostic.
    pub fn malformed(message: impl Into<String>) -> Self {
        Self::Malformed(message.into())
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotCheckpointable => f.write_str("state has no snapshot implementation"),
            Self::UnsupportedVersion { expected, found } => {
                write!(
                    f,
                    "unsupported snapshot schema version {found} (expected {expected})"
                )
            }
            Self::Malformed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// Deterministic little-endian writer for snapshot section payloads.
#[derive(Debug, Default)]
pub struct SnapshotWriter {
    bytes: Vec<u8>,
}

impl SnapshotWriter {
    /// Creates an empty writer.
    pub const fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Returns the canonical little-endian payload written so far.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn write_u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub fn write_bool(&mut self, value: bool) {
        self.bytes.push(u8::from(value));
    }

    pub fn write_u16(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_i32(&mut self, value: i32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// Writes a `u64` byte length followed by the bytes.
    pub fn write_len_prefixed(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        self.write_bytes(bytes);
    }

    pub fn write_option_u64(&mut self, value: Option<u64>) {
        match value {
            Some(value) => {
                self.write_u8(1);
                self.write_u64(value);
            }
            None => self.write_u8(0),
        }
    }

    /// Writes a fixed-length byte array without a length prefix.
    pub fn write_fixed(&mut self, bytes: &[u8]) {
        self.write_bytes(bytes);
    }
}

/// Bounded little-endian reader for snapshot section payloads.
#[derive(Debug, Clone)]
pub struct SnapshotReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SnapshotReader<'a> {
    /// Creates a reader over one section payload.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Remaining unread bytes.
    pub fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SnapshotError::malformed("snapshot length overflow"))?;
        if end > self.bytes.len() {
            return Err(SnapshotError::malformed(format!(
                "snapshot truncated: need {len} bytes at offset {}, have {}",
                self.pos,
                self.bytes.len().saturating_sub(self.pos)
            )));
        }
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    pub fn read_bool(&mut self) -> Result<bool, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SnapshotError::malformed(format!(
                "invalid boolean encoding {other}"
            ))),
        }
    }

    pub fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    pub fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    pub fn read_i32(&mut self) -> Result<i32, SnapshotError> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        self.take(len)
    }

    /// Reads a `u64` byte length and returns that many bytes, rejecting
    /// lengths that exceed the remaining payload before allocating.
    pub fn read_len_prefixed(&mut self) -> Result<&'a [u8], SnapshotError> {
        let len = self.read_u64()?;
        let len = usize::try_from(len)
            .map_err(|_| SnapshotError::malformed("snapshot byte length exceeds usize"))?;
        self.take(len)
    }

    pub fn read_option_u64(&mut self) -> Result<Option<u64>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            other => Err(SnapshotError::malformed(format!(
                "invalid option tag {other}"
            ))),
        }
    }

    /// Fails if any trailing bytes remain.
    pub fn finish(&self) -> Result<(), SnapshotError> {
        if self.pos != self.bytes.len() {
            return Err(SnapshotError::malformed(format!(
                "snapshot has {} trailing bytes",
                self.bytes.len() - self.pos
            )));
        }
        Ok(())
    }
}

/// Page size used for canonical RAM and VirtIO disk zero-page elision.
pub const SNAPSHOT_PAGE_SIZE: usize = 4096;

/// Encodes `data` as fixed-size little-endian pages with all-zero pages elided.
///
/// The last partial page is zero-padded to `page_size`.  Elision is canonical:
/// a page appears in the bitmap iff its complete padded content is non-zero.
pub fn encode_zero_elided_pages(data: &[u8], page_size: usize) -> Vec<u8> {
    assert!(page_size > 0, "page size must be positive");
    let page_count = data.len().div_ceil(page_size);
    let bitmap_len = page_count.div_ceil(8);
    let mut bitmap = vec![0u8; bitmap_len];
    let mut present = Vec::new();
    for index in 0..page_count {
        let start = index * page_size;
        let end = (start + page_size).min(data.len());
        let page = &data[start..end];
        let all_zero = page.iter().all(|&byte| byte == 0);
        if !all_zero {
            bitmap[index / 8] |= 1 << (index % 8);
            present.push(page);
        }
    }
    let mut out = Vec::with_capacity(16 + bitmap_len + present.len() * page_size);
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    out.extend_from_slice(&(page_count as u64).to_le_bytes());
    out.extend_from_slice(&bitmap);
    for page in present {
        out.extend_from_slice(page);
        if page.len() < page_size {
            out.resize(out.len() + (page_size - page.len()), 0);
        }
    }
    out
}

/// Decodes a canonical zero-elided page image and validates its exact length.
///
/// Validation runs before allocating the output buffer: all canonical rules
/// (total length, page count, bitmap tail bits, present-page non-zero content,
/// zero padding, and exact payload consumption) are checked first.
pub fn decode_zero_elided_pages(
    bytes: &[u8],
    page_size: usize,
    expected_len: usize,
) -> Result<Vec<u8>, SnapshotError> {
    if page_size == 0 {
        return Err(SnapshotError::malformed("page size must be positive"));
    }
    let mut reader = SnapshotReader::new(bytes);
    let total_len = usize::try_from(reader.read_u64()?)
        .map_err(|_| SnapshotError::malformed("page image length exceeds usize"))?;
    if total_len != expected_len {
        return Err(SnapshotError::malformed(format!(
            "page image length {total_len} does not match expected length {expected_len}"
        )));
    }
    let page_count = usize::try_from(reader.read_u64()?)
        .map_err(|_| SnapshotError::malformed("page count exceeds usize"))?;
    let expected_page_count = total_len.div_ceil(page_size);
    if page_count != expected_page_count {
        return Err(SnapshotError::malformed(format!(
            "page image page count {page_count} does not match {expected_page_count}"
        )));
    }
    let bitmap_len = page_count.div_ceil(8);
    let bitmap = reader.read_bytes(bitmap_len)?;
    if bitmap_len > 0 {
        let used_tail_bits = page_count % 8;
        if used_tail_bits != 0 {
            let tail_mask = !((1u8 << used_tail_bits) - 1);
            if bitmap[bitmap_len - 1] & tail_mask != 0 {
                return Err(SnapshotError::malformed(
                    "page bitmap has non-zero tail bits",
                ));
            }
        }
    }
    let present_count = bitmap
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum::<usize>();
    let present_bytes = present_count
        .checked_mul(page_size)
        .ok_or_else(|| SnapshotError::malformed("page payload length overflow"))?;
    if present_bytes != reader.remaining().len() {
        return Err(SnapshotError::malformed(format!(
            "page payload length {} does not match bitmap count {present_count} x {page_size}",
            reader.remaining().len()
        )));
    }
    // Validate each present page is non-zero and tail padding is zero before
    // allocating the output buffer.
    let mut scan = SnapshotReader::new(reader.remaining());
    for index in 0..page_count {
        let present = (bitmap[index / 8] >> (index % 8)) & 1 != 0;
        if !present {
            continue;
        }
        let page = scan.read_bytes(page_size)?;
        if page.iter().all(|&byte| byte == 0) {
            return Err(SnapshotError::malformed(format!(
                "page {index} is all zero and must be elided"
            )));
        }
        if index + 1 == page_count && total_len % page_size != 0 {
            let used = total_len % page_size;
            if page[used..].iter().any(|&byte| byte != 0) {
                return Err(SnapshotError::malformed(
                    "last present page has non-zero padding beyond image length",
                ));
            }
        }
    }
    scan.finish()?;
    let mut out = vec![0u8; total_len];
    let mut payload = SnapshotReader::new(reader.remaining());
    for index in 0..page_count {
        let present = (bitmap[index / 8] >> (index % 8)) & 1 != 0;
        if !present {
            continue;
        }
        let page = payload.read_bytes(page_size)?;
        let start = index * page_size;
        let end = (start + page_size).min(total_len);
        out[start..end].copy_from_slice(&page[..end - start]);
    }
    payload.finish()?;
    Ok(out)
}

/// Top-level module summary marker for `tests/repo_policy.rs`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_elided_pages_are_canonical_and_round_trip() {
        let page = 4096usize;
        let mut data = vec![0u8; page * 3 + 17];
        data[10] = 7;
        data[page * 2 + 3] = 9;
        let encoded = encode_zero_elided_pages(&data, page);
        let decoded = decode_zero_elided_pages(&encoded, page, data.len()).unwrap();
        assert_eq!(decoded, data);

        // All-zero data elides every page.
        let zeros = vec![0u8; page * 2];
        let encoded_zeros = encode_zero_elided_pages(&zeros, page);
        assert_eq!(
            decode_zero_elided_pages(&encoded_zeros, page, zeros.len()).unwrap(),
            zeros
        );

        // A present all-zero page is rejected as non-canonical.
        let mut candidate = Vec::new();
        candidate.extend_from_slice(&(page as u64).to_le_bytes());
        candidate.extend_from_slice(&1u64.to_le_bytes());
        candidate.push(1);
        candidate.extend_from_slice(&vec![0u8; page]);
        assert!(decode_zero_elided_pages(&candidate, page, page).is_err());
    }
}
