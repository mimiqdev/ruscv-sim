//! Memory Interface Module
//!
//! Defines a generic interface for memory access and a simple implementation.
//! `SimpleMemory` also carries the storage-level committed-write bookkeeping
//! and the atomic critical-section primitives required by dev-plan §5.2 M1
//! and §5.5 (approved P2a-precise).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use thiserror::Error;

/// Memory errors
#[derive(Error, Debug)]
pub enum MemoryError {
    #[error("Invalid memory address: 0x{0:016x}")]
    InvalidAddress(u64),
    #[error("Misaligned access: addr 0x{0:016x}, requires {1}-byte alignment")]
    Misaligned(u64, u32),
    #[error("Memory access out of bounds")]
    OutOfBounds,
    /// The target/backend rejected the request because the host-side adapter
    /// could not complete it.  This is distinct from a guest-visible target
    /// rejection and must not be guessed from an error string.
    #[error("Memory backend failure: {0}")]
    Backend(String),
    /// The physical-access adapter violated its transport/protocol contract.
    #[error("Memory protocol failure: {0}")]
    Protocol(String),
    /// The physical-access adapter cannot establish whether the target effect
    /// completed.  This is terminal simulator state, never a guest trap.
    #[error("Memory completion is unknown: {0}")]
    Unknown(String),
}

/// Memory interface trait (supports RV64I with 64-bit addresses)
pub trait MemoryInterface {
    /// Read double word (8 bytes) - RV64I
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read word (4 bytes)
    fn read_word(&self, addr: u64) -> Result<u32, MemoryError>;
    /// Read half word (2 bytes)
    fn read_half(&self, addr: u64) -> Result<u16, MemoryError>;
    /// Read byte (1 byte)
    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError>;
    /// Read word (zero-extended to 64 bits)
    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read half word (zero-extended to 64 bits)
    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read byte (zero-extended to 64 bits)
    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read word (sign-extended to 64 bits)
    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read half word (sign-extended to 64 bits)
    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError>;
    /// Read byte (sign-extended to 64 bits)
    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError>;

    /// Write double word (8 bytes) - RV64I
    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError>;
    /// Write word (4 bytes)
    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError>;
    /// Write half word (2 bytes)
    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError>;
    /// Write byte (1 byte)
    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError>;

    /// Get memory size
    fn size(&self) -> usize;
}

/// Sentinel token reserved for invalid/never-issued reservation snapshots.
const INVALID_RESERVATION_TOKEN: u64 = 0;

/// Number of 1-byte saturating buckets in the 4,096-slot counting bloom filter
/// (4 KiB, O(1) insert/check/remove with zero rebuild unless a bucket saturates).
const WATCH_BLOOM_SLOTS: usize = 4096;

#[inline(always)]
const fn watch_bloom_index(line: u64) -> usize {
    (line.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52) as usize
}

/// Per-span watch metadata tracked inside [`CommittedWriteBookkeeping`].
#[derive(Debug, Clone, Copy)]
struct WatchEntry {
    token: u64,
    epoch: u64,
    refs: u64,
    overflowed: bool,
}

/// Byte-precise committed-write reservation bookkeeping for `SimpleMemory`
/// (dev-plan §5.2 M1, §5.5 P2a-precise).
///
/// Tracks only the currently live (not-yet-overwritten) `LR` watched spans in a
/// `BTreeMap<(start, end), WatchEntry>`, fronted by a lazily allocated
/// 4,096-bucket (4 KiB) counting 64-byte-line bloom filter:
///
/// * When no reservation is active (`active.is_empty()`), ordinary stores do
///   zero bookkeeping work (`has_active_watches() == false`).
/// * When reservations are active, a store checks one byte in `watch_bloom` in
///   O(1) (~1 ns) and only queries `active` on a non-zero bucket, removing
///   overlapped spans via a bounded range query `[offset - (max_watch_len - 1), end)`
///   and decrementing their bloom buckets in O(1) (rebuilding only on the
///   vanishingly rare `u8::MAX` bucket saturation).
/// * Duplicate `LR` snapshots on the same span before an overlapping write
///   reuse the existing `(token, wrap_epoch)` with a reference count, and
///   superseded/discarded Hart reservations release their watches immediately.
/// * Tokens use a deterministic 128-bit `(token, wrap_epoch)` counter per
///   storage instance: identical runs produce byte-identical snapshots (as
///   required by observation-off/on parity) while `u64::MAX` wraparound
///   advances `wrap_epoch` so pre-wrap snapshots never alias post-wrap watches.
/// * This preserves exact P2a byte-level precision: a `SC` fails iff a
///   committed write overlapped its reserved byte span, with zero false
///   invalidations from non-overlapping writes.
///
/// The structure lives under the same `RwLock` as the bytes themselves, so a
/// commit and its bookkeeping update are one lock-held sequence with no
/// observable gap.
#[derive(Debug, Default)]
struct CommittedWriteBookkeeping {
    /// Active (not-yet-overwritten) watched spans `(start, end) -> WatchEntry`.
    active: BTreeMap<(u64, u64), WatchEntry>,
    /// 4,096-bucket counting bloom filter over 64-byte line indices `(addr >> 6)`
    /// covered by `active`. Lazily allocated on first `snapshot`.
    watch_bloom: Option<Box<[u8; WATCH_BLOOM_SLOTS]>>,
    /// Maximum byte length among entries in `active` (0 when `active` is empty).
    max_watch_len: u64,
    /// High 64 bits of the deterministic per-storage monotonic token counter
    /// (incremented when `next_token` wraps `u64::MAX`).
    wrap_epoch: u64,
    /// Low 64 bits of the monotonic token counter (`INVALID_RESERVATION_TOKEN` = 0 is never issued).
    next_token: u64,
}

impl CommittedWriteBookkeeping {
    #[inline(always)]
    fn has_active_watches(&self) -> bool {
        !self.active.is_empty()
    }

    fn rebuild_bloom(&mut self) {
        let mut max_len = 0u64;
        if let Some(bloom) = self.watch_bloom.as_deref_mut() {
            bloom.fill(0);
            for &(start, end) in self.active.keys() {
                max_len = max_len.max(end - start);
                let line0 = start >> 6;
                let line1 = (end - 1) >> 6;
                for line in line0..=line1 {
                    let idx = watch_bloom_index(line);
                    bloom[idx] = bloom[idx].saturating_add(1);
                }
            }
        }
        self.max_watch_len = max_len;
    }

    /// Records one committed byte span `[offset, offset + len)` and invalidates
    /// every active watched span overlapping it.
    ///
    /// An empty or wrapping span commits no bytes and invalidates nothing.
    #[inline(always)]
    fn commit(&mut self, offset: u64, len: usize) {
        if self.active.is_empty() || len == 0 {
            return;
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return;
        };
        let line0 = offset >> 6;
        let line1 = (end - 1) >> 6;
        if line0 == line1 {
            if let Some(bloom) = self.watch_bloom.as_deref() {
                if bloom[watch_bloom_index(line0)] == 0 {
                    return;
                }
            }
        }
        self.commit_slow(offset, end);
    }

    #[cold]
    #[inline(never)]
    fn commit_slow(&mut self, offset: u64, end: u64) {
        let lo = offset.saturating_sub(self.max_watch_len.saturating_sub(1));
        let mut stack_keys = [(0u64, 0u64); 8];
        let mut stack_len = 0usize;
        let mut overflow_keys: Vec<(u64, u64)> = Vec::new();
        for (&(start, span_end), _) in self.active.range((lo, 0)..(end, 0)) {
            if offset < span_end && end > start {
                if stack_len < stack_keys.len() {
                    stack_keys[stack_len] = (start, span_end);
                    stack_len += 1;
                } else {
                    overflow_keys.push((start, span_end));
                }
            }
        }
        if stack_len == 0 {
            return;
        }
        let mut need_rebuild = false;
        let mut removed_max_len = false;
        let mut remove_span = |(start, span_end): (u64, u64)| {
            if self.active.remove(&(start, span_end)).is_some() {
                if span_end - start == self.max_watch_len {
                    removed_max_len = true;
                }
                if let Some(bloom) = self.watch_bloom.as_deref_mut() {
                    let line0 = start >> 6;
                    let line1 = (span_end - 1) >> 6;
                    for line in line0..=line1 {
                        let idx = watch_bloom_index(line);
                        if bloom[idx] == u8::MAX {
                            need_rebuild = true;
                        } else {
                            bloom[idx] -= 1;
                        }
                    }
                }
            }
        };
        for &key in &stack_keys[..stack_len] {
            remove_span(key);
        }
        for key in overflow_keys {
            remove_span(key);
        }
        if self.active.is_empty() {
            if let Some(bloom) = self.watch_bloom.as_deref_mut() {
                if need_rebuild {
                    bloom.fill(0);
                }
            }
            self.max_watch_len = 0;
        } else if need_rebuild {
            self.rebuild_bloom();
        } else if removed_max_len {
            // Recompute `max_watch_len` only when an entry equal to the
            // previous maximum was removed (for RISC-V LR.W/LR.D all spans are
            // 4 or 8 bytes; keeping an upper bound is also safe, so cap the
            // recomputation only when `active` is small).
            if self.active.len() <= 16 {
                self.max_watch_len = self.active.keys().map(|&(s, e)| e - s).max().unwrap_or(0);
            }
        }
    }

    #[inline(always)]
    const fn snapshot_byte_len(len: usize) -> usize {
        if len == 0 {
            0
        } else if len == 1 {
            16
        } else {
            len * 8
        }
    }

    /// Registers a watched span `[offset, offset + len)` and returns an opaque
    /// `max(len, 2) * 8`-byte snapshot encoding the full 128-bit `(token, wrap_epoch)`.
    fn snapshot(&mut self, offset: u64, len: usize) -> Vec<u8> {
        let end = offset.checked_add(len as u64).unwrap_or(offset);
        let (token, epoch) = if len == 0 || end == offset {
            (INVALID_RESERVATION_TOKEN, 0)
        } else if let Some(existing) = self.active.get_mut(&(offset, end)) {
            if let Some(next) = existing.refs.checked_add(1) {
                existing.refs = next;
            } else {
                existing.overflowed = true;
            }
            (existing.token, existing.epoch)
        } else {
            match self.next_token.checked_add(1) {
                Some(next) => self.next_token = next,
                None => {
                    // Advance wrap_epoch on u64::MAX wrap so no pre-wrap
                    // snapshot can ever alias a post-wrap watch.
                    self.wrap_epoch = self.wrap_epoch.wrapping_add(1);
                    self.next_token = 1;
                }
            }
            let pair = (self.next_token, self.wrap_epoch);
            let bloom = self
                .watch_bloom
                .get_or_insert_with(|| Box::new([0u8; WATCH_BLOOM_SLOTS]));
            let line0 = offset >> 6;
            let line1 = (end - 1) >> 6;
            for line in line0..=line1 {
                let idx = watch_bloom_index(line);
                bloom[idx] = bloom[idx].saturating_add(1);
            }
            self.max_watch_len = self.max_watch_len.max(end - offset);
            self.active.insert(
                (offset, end),
                WatchEntry {
                    token: pair.0,
                    epoch: pair.1,
                    refs: 1,
                    overflowed: false,
                },
            );
            pair
        };
        let byte_len = Self::snapshot_byte_len(len);
        let mut bytes = Vec::with_capacity(byte_len);
        if byte_len >= 16 {
            let mixed = token ^ epoch;
            bytes.extend_from_slice(&token.to_le_bytes());
            bytes.extend_from_slice(&epoch.to_le_bytes());
            let mixed_bytes = mixed.to_le_bytes();
            let lanes = byte_len / 8;
            for _ in 2..lanes {
                bytes.extend_from_slice(&mixed_bytes);
            }
        }
        bytes
    }

    fn snapshot_matches(len: usize, snapshot: &[u8], live_token: u64, live_epoch: u64) -> bool {
        let expected_len = Self::snapshot_byte_len(len);
        if live_token == INVALID_RESERVATION_TOKEN
            || expected_len < 16
            || snapshot.len() != expected_len
        {
            return false;
        }
        let lane0 = u64::from_le_bytes(
            snapshot[0..8]
                .try_into()
                .expect("snapshot is at least sixteen bytes"),
        );
        let lane1 = u64::from_le_bytes(
            snapshot[8..16]
                .try_into()
                .expect("snapshot is at least sixteen bytes"),
        );
        if lane0 != live_token || lane1 != live_epoch {
            return false;
        }
        let expected_mixed = live_token ^ live_epoch;
        let lanes = expected_len / 8;
        for i in 2..lanes {
            let lane = u64::from_le_bytes(
                snapshot[i * 8..i * 8 + 8]
                    .try_into()
                    .expect("snapshot is a multiple of eight bytes"),
            );
            if lane != expected_mixed {
                return false;
            }
        }
        true
    }

    /// Releases one caller's hold on a previously issued reservation snapshot
    /// (for example when the Hart replaces an `LR` with a new `LR` or discards
    /// its reservation on a failed `SC`/reset). Only decrements/removes the
    /// exact matching `(token, wrap_epoch)` watch so other callers' watches
    /// remain intact.
    fn release_snapshot(&mut self, offset: u64, len: usize, snapshot: &[u8]) {
        if len == 0 || snapshot.len() != Self::snapshot_byte_len(len) {
            return;
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return;
        };
        let should_remove = match self.active.get_mut(&(offset, end)) {
            Some(entry) if Self::snapshot_matches(len, snapshot, entry.token, entry.epoch) => {
                if entry.overflowed {
                    false
                } else {
                    entry.refs -= 1;
                    entry.refs == 0
                }
            }
            _ => false,
        };
        if !should_remove {
            return;
        }
        self.active.remove(&(offset, end));
        let mut need_rebuild = false;
        if let Some(bloom) = self.watch_bloom.as_deref_mut() {
            let line0 = offset >> 6;
            let line1 = (end - 1) >> 6;
            for line in line0..=line1 {
                let idx = watch_bloom_index(line);
                if bloom[idx] == u8::MAX {
                    need_rebuild = true;
                } else {
                    bloom[idx] -= 1;
                }
            }
            if self.active.is_empty() && need_rebuild {
                bloom.fill(0);
                need_rebuild = false;
            }
        }
        if self.active.is_empty() {
            self.max_watch_len = 0;
        } else if need_rebuild {
            self.rebuild_bloom();
        } else if end - offset == self.max_watch_len && self.active.len() <= 16 {
            self.max_watch_len = self.active.keys().map(|&(s, e)| e - s).max().unwrap_or(0);
        }
    }

    /// Returns `Ok(true)` when any committed write overlapped `[offset, offset + len)`
    /// since `snapshot` was captured, `Ok(false)` when the span is still intact,
    /// or `Err` when `snapshot` cannot describe the span.
    fn span_overwritten(
        &self,
        offset: u64,
        len: usize,
        snapshot: &[u8],
    ) -> Result<bool, MemoryError> {
        if len == 0 || snapshot.len() != Self::snapshot_byte_len(len) {
            return Err(MemoryError::Protocol(
                "committed-write snapshot does not match the reserved span".into(),
            ));
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return Ok(true);
        };
        let Some(&entry) = self.active.get(&(offset, end)) else {
            return Ok(true);
        };
        Ok(!Self::snapshot_matches(
            len,
            snapshot,
            entry.token,
            entry.epoch,
        ))
    }
}

/// Concrete zero-vtable hook passed into fast-path batched execution so
/// `finish_store!` inlines the O(1) bloom check directly without `dyn FnMut`.
pub(crate) struct FastWriteRecorder<'a> {
    bookkeeping: &'a mut CommittedWriteBookkeeping,
}

impl FastWriteRecorder<'_> {
    #[inline(always)]
    pub(crate) fn record(&mut self, offset: u64, len: usize) {
        self.bookkeeping.commit(offset, len);
    }
}

/// The bytes and bookkeeping of one storage object under a single lock.
///
/// Keeping both fields inside one `RwLock` makes every committed write and
/// its bookkeeping bump one lock-held sequence: the bump is applied after
/// the bytes commit and before the lock is released, and an atomic critical
/// section holds the lock across its entire read → check/transform → write.
#[derive(Debug)]
struct MemoryStorage {
    /// Memory bytes.
    data: Vec<u8>,
    /// Committed-write bookkeeping covering the same byte offsets.
    bookkeeping: CommittedWriteBookkeeping,
}

/// The result of an atomic load-reserved critical section: the exact old span
/// bytes plus the committed-write snapshot of the covered span.
///
/// `old_bytes` is zero-padded beyond the span width; callers slice off the
/// first `width` bytes.  `snapshot` is opaque to the Hart and must be echoed
/// verbatim into a store-conditional covering the same span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadReservedOutcome {
    /// Old span bytes, zero-padded to eight bytes.
    pub old_bytes: [u8; 8],
    /// The committed-write version snapshot of the span.
    pub snapshot: Vec<u8>,
}

/// Simple memory implementation
pub struct SimpleMemory {
    /// Memory bytes and committed-write bookkeeping (one locking domain).
    storage: RwLock<MemoryStorage>,
    /// Memory size
    size: usize,
    /// Monotonic counter bumped on every committed write to this storage.
    write_generation: Arc<AtomicU64>,
}

/// Tests a nonempty span without constructing an exclusive endpoint.
///
/// Regions extending past u64::MAX expose only their addressable prefix.
/// The final byte is valid, but an access itself must never wrap through zero.
pub(crate) fn contains_range(base: u64, size: usize, addr: u64, width: usize) -> bool {
    let Some(last_delta) = width.checked_sub(1).and_then(|n| u64::try_from(n).ok()) else {
        return false;
    };
    if addr.checked_add(last_delta).is_none() {
        return false;
    }
    addr.checked_sub(base)
        .and_then(|offset| usize::try_from(offset).ok())
        .and_then(|offset| size.checked_sub(offset))
        .is_some_and(|remaining| width <= remaining)
}

impl SimpleMemory {
    /// Creates a new simple memory block, returning an error instead of
    /// panicking if the requested capacity cannot be allocated.
    pub fn try_new(size: usize) -> Result<Self, MemoryError> {
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(|err| {
            MemoryError::Backend(format!("cannot allocate {size} bytes of guest RAM: {err}"))
        })?;
        data.resize(size, 0);
        Ok(Self {
            storage: RwLock::new(MemoryStorage {
                data,
                bookkeeping: CommittedWriteBookkeeping::default(),
            }),
            size,
            write_generation: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Creates a new simple memory block.
    pub fn new(size: usize) -> Self {
        Self::try_new(size).expect("SimpleMemory allocation failed")
    }

    /// Initializes memory from existing data.
    pub fn from_data(data: Vec<u8>) -> Self {
        let size = data.len();
        Self {
            storage: RwLock::new(MemoryStorage {
                data,
                bookkeeping: CommittedWriteBookkeeping::default(),
            }),
            size,
            write_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns the monotonic committed-write generation counter.
    pub fn write_generation(&self) -> u64 {
        self.write_generation.load(Ordering::Acquire)
    }

    /// Returns a shared handle to the monotonic committed-write generation
    /// counter for lock-free coherence checks (e.g., Hart software TLB).
    pub(crate) fn write_generation_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.write_generation)
    }

    /// Runs `f` with exclusive access to the raw backing slice and a
    /// bookkeeping commit hook for fast-path batched execution.
    ///
    /// `f` returns `(result, wrote_ram)`. When `wrote_ram` is true, the
    /// storage's `write_generation` is incremented by exactly 1.
    pub(crate) fn with_fast_slice<R>(
        &self,
        f: impl FnOnce(&mut [u8], bool, u64, &mut FastWriteRecorder<'_>) -> (R, bool),
    ) -> R {
        let mut storage = self.storage.write().unwrap();
        let write_gen = self.write_generation.load(Ordering::Acquire);
        let MemoryStorage { data, bookkeeping } = &mut *storage;
        let track = bookkeeping.has_active_watches();
        let mut recorder = FastWriteRecorder { bookkeeping };
        let (result, wrote_ram) = f(data, track, write_gen, &mut recorder);
        if wrote_ram {
            self.write_generation.fetch_add(1, Ordering::Release);
        }
        result
    }

    #[inline]
    fn record_commit(&self, storage: &mut MemoryStorage, offset: u64, len: usize) {
        self.write_generation.fetch_add(1, Ordering::Release);
        storage.bookkeeping.commit(offset, len);
    }

    // Bounds precede alignment; retain the original guest offset in errors.
    fn checked_index(&self, addr: u64, width: usize) -> Result<usize, MemoryError> {
        if !contains_range(0, self.size, addr, width) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if !addr.is_multiple_of(width as u64) {
            return Err(MemoryError::Misaligned(addr, width as u32));
        }
        usize::try_from(addr).map_err(|_| MemoryError::InvalidAddress(addr))
    }

    /// Loads program data (little-endian).
    ///
    /// The data is loaded starting at a relative offset of 0.
    /// The `_base_addr` parameter is ignored and kept only for API compatibility.
    ///
    /// # BREAKING CHANGE
    ///
    /// This function previously used `base_addr` to determine the write offset.
    /// It now writes to the start of the memory block, ignoring the base address.
    /// This change was made to simplify memory loading, as the `SystemBus` now
    /// handles address mapping.
    ///
    /// The bytes that commit are recorded in committed-write bookkeeping
    /// (dev-plan §5.5 W6): a reservation overlapping a freshly loaded image
    /// must observe the image write.
    pub fn load_program(&self, data: &[u8], _base_addr: u64) {
        let mut storage = self.storage.write().unwrap();
        for (i, &byte) in data.iter().enumerate() {
            if i < self.size {
                storage.data[i] = byte;
            }
        }
        let committed = data.len().min(self.size);
        self.record_commit(&mut storage, 0, committed);
    }

    /// Read one contiguous raw byte span without applying typed-access
    /// alignment rules.
    ///
    /// This is used by the A7 native physical adapter.  The legacy
    /// [`MemoryInterface`] methods above deliberately retain their existing
    /// width/alignment behavior; this helper only supplies the raw-byte target
    /// operation needed by the new boundary.
    pub fn read_bytes(&self, addr: u64, width: usize) -> Result<Vec<u8>, MemoryError> {
        if !contains_range(0, self.size, addr, width) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        let mut bytes = vec![0; width];
        self.read_bytes_into(addr, &mut bytes)?;
        Ok(bytes)
    }

    /// Reads one contiguous raw span into caller-owned storage without applying
    /// typed-access alignment rules.
    pub fn read_bytes_into(&self, addr: u64, output: &mut [u8]) -> Result<(), MemoryError> {
        if !contains_range(0, self.size, addr, output.len()) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        let index = usize::try_from(addr).map_err(|_| MemoryError::InvalidAddress(addr))?;
        let end = index
            .checked_add(output.len())
            .ok_or(MemoryError::InvalidAddress(addr))?;
        let storage = self.storage.read().unwrap();
        output.copy_from_slice(&storage.data[index..end]);
        Ok(())
    }

    /// Write one contiguous raw byte span without applying typed-access
    /// alignment rules.
    ///
    /// Bounds are validated before the single slice copy, so a rejected native
    /// transaction cannot expose a byte-prefix write.  Empty host inspection
    /// semantics remain owned by the existing executor helpers and are not
    /// changed by this target operation.
    pub fn write_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if !contains_range(0, self.size, addr, bytes.len()) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        let index = usize::try_from(addr).map_err(|_| MemoryError::InvalidAddress(addr))?;
        let end = index
            .checked_add(bytes.len())
            .ok_or(MemoryError::InvalidAddress(addr))?;
        let mut storage = self.storage.write().unwrap();
        storage.data[index..end].copy_from_slice(bytes);
        self.record_commit(&mut storage, index as u64, bytes.len());
        Ok(())
    }

    /// Executes one atomic read-modify-write critical section over a span
    /// (dev-plan §5.2 M1): read the exact span, apply the caller-supplied
    /// pure transform, write the result, and return the exact old bytes.
    ///
    /// The complete span and operand are validated before any mutation, so a
    /// rejected section writes nothing.  The transform is opaque to the
    /// storage object — the Hart owns all ISA semantics; this method only
    /// applies it to the old and operand bytes.  The whole section holds the
    /// storage lock once, so no granted reader can observe a value between
    /// the old and the committed result, and the committed write bumps
    /// bookkeeping exactly once.
    ///
    /// `width` must be at most eight bytes and `operand` must be exactly
    /// `width` bytes; violations are [`MemoryError::Protocol`] failures.
    pub fn atomic_rmw(
        &mut self,
        offset: u64,
        width: usize,
        operand: &[u8],
        transform: impl Fn(&[u8], &[u8]) -> [u8; 8],
    ) -> Result<[u8; 8], MemoryError> {
        if width == 0 || width > 8 {
            return Err(MemoryError::Protocol(
                "atomic span width must be between one and eight bytes".into(),
            ));
        }
        if operand.len() != width {
            return Err(MemoryError::Protocol(
                "atomic operand does not match the span width".into(),
            ));
        }
        if !contains_range(0, self.size, offset, width) {
            return Err(MemoryError::InvalidAddress(offset));
        }
        let index = usize::try_from(offset).map_err(|_| MemoryError::InvalidAddress(offset))?;
        let end = index
            .checked_add(width)
            .ok_or(MemoryError::InvalidAddress(offset))?;

        let mut storage = self.storage.write().unwrap();
        let mut old = [0u8; 8];
        old[..width].copy_from_slice(&storage.data[index..end]);
        let new = transform(&old[..width], operand);
        storage.data[index..end].copy_from_slice(&new[..width]);
        self.record_commit(&mut storage, offset, width);
        Ok(old)
    }

    /// Executes one atomic load-reserved critical section (dev-plan §5.2 M1):
    /// read the exact span and capture the committed-write snapshot of the
    /// covered bytes in the same lock hold.
    ///
    /// The returned snapshot is opaque to the Hart; it must be echoed
    /// verbatim into the store-conditional that targets this span.  The span
    /// must be at most eight bytes so the snapshot fits the envelope's inline
    /// representation.
    pub fn atomic_load_reserved(
        &self,
        offset: u64,
        width: usize,
    ) -> Result<LoadReservedOutcome, MemoryError> {
        if width == 0 || width > 8 {
            return Err(MemoryError::Protocol(
                "atomic span width must be between one and eight bytes".into(),
            ));
        }
        if !contains_range(0, self.size, offset, width) {
            return Err(MemoryError::InvalidAddress(offset));
        }
        let index = usize::try_from(offset).map_err(|_| MemoryError::InvalidAddress(offset))?;
        let end = index
            .checked_add(width)
            .ok_or(MemoryError::InvalidAddress(offset))?;

        let mut storage = self.storage.write().unwrap();
        let mut old = [0u8; 8];
        old[..width].copy_from_slice(&storage.data[index..end]);
        let snapshot = storage.bookkeeping.snapshot(offset, width);
        Ok(LoadReservedOutcome {
            old_bytes: old,
            snapshot,
        })
    }

    /// Executes one atomic store-conditional critical section (dev-plan §5.2
    /// M1): re-check the echoed reservation snapshot inside the same lock
    /// hold and either commit the single write (bumping bookkeeping) or
    /// commit nothing.
    ///
    /// Returns `Ok(true)` when the conditional write committed and
    /// `Ok(false)` when the reserved span does not cover the write span or
    /// the snapshot shows an overlapping committed write. Conditional failure
    /// is a completed check, not an error. `reserved_offset`/`reserved_width`
    /// describe the Hart's reserved span; a snapshot that cannot describe a
    /// covered span is a [`MemoryError::Protocol`] failure, never a silent
    /// conditional outcome.
    pub fn atomic_store_conditional(
        &mut self,
        offset: u64,
        width: usize,
        payload: &[u8],
        reserved_offset: u64,
        reserved_width: usize,
        snapshot: &[u8],
    ) -> Result<bool, MemoryError> {
        if width == 0 || width > 8 {
            return Err(MemoryError::Protocol(
                "atomic span width must be between one and eight bytes".into(),
            ));
        }
        if payload.len() != width {
            return Err(MemoryError::Protocol(
                "conditional-store payload does not match the span width".into(),
            ));
        }
        if !contains_range(0, self.size, offset, width) {
            return Err(MemoryError::InvalidAddress(offset));
        }
        if !contains_range(0, self.size, reserved_offset, reserved_width) {
            return Err(MemoryError::Protocol(
                "reservation context describes a span outside this storage".into(),
            ));
        }
        let requested_end = offset
            .checked_add(width as u64)
            .ok_or(MemoryError::InvalidAddress(offset))?;
        let reserved_end = reserved_offset
            .checked_add(reserved_width as u64)
            .ok_or_else(|| MemoryError::Protocol("reservation span wraps address space".into()))?;
        if offset < reserved_offset || requested_end > reserved_end {
            return Ok(false);
        }
        let index = usize::try_from(offset).map_err(|_| MemoryError::InvalidAddress(offset))?;
        let end = index
            .checked_add(width)
            .ok_or(MemoryError::InvalidAddress(offset))?;

        let mut storage = self.storage.write().unwrap();
        if storage
            .bookkeeping
            .span_overwritten(reserved_offset, reserved_width, snapshot)?
        {
            return Ok(false);
        }
        storage.data[index..end].copy_from_slice(payload);
        self.record_commit(&mut storage, offset, width);
        Ok(true)
    }

    /// Releases one superseded or discarded reservation snapshot so its watch
    /// does not linger in `active` or keep fast-path store tracking enabled.
    pub(crate) fn release_reservation_snapshot(
        &self,
        reserved_offset: u64,
        reserved_width: usize,
        snapshot: &[u8],
    ) {
        let mut storage = self.storage.write().unwrap();
        storage
            .bookkeeping
            .release_snapshot(reserved_offset, reserved_width, snapshot);
    }

    /// Returns the number of live reservation watches currently tracked.
    #[cfg(test)]
    pub(crate) fn active_reservation_watch_count(&self) -> usize {
        self.storage.read().unwrap().bookkeeping.active.len()
    }

    /// Alias for [`Self::read_bytes`] for native raw-target callers.
    pub fn read_raw(&self, addr: u64, width: usize) -> Result<Vec<u8>, MemoryError> {
        self.read_bytes(addr, width)
    }

    /// Alias for [`Self::write_bytes`] for native raw-target callers.
    pub fn write_raw(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.write_bytes(addr, bytes)
    }
}

impl MemoryInterface for SimpleMemory {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        let addr = self.checked_index(addr, 8)?;

        let storage = self.storage.read().unwrap();
        Ok(u64::from_le_bytes([
            storage.data[addr],
            storage.data[addr + 1],
            storage.data[addr + 2],
            storage.data[addr + 3],
            storage.data[addr + 4],
            storage.data[addr + 5],
            storage.data[addr + 6],
            storage.data[addr + 7],
        ]))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        let addr = self.checked_index(addr, 4)?;

        let storage = self.storage.read().unwrap();
        Ok(u32::from_le_bytes([
            storage.data[addr],
            storage.data[addr + 1],
            storage.data[addr + 2],
            storage.data[addr + 3],
        ]))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        let addr = self.checked_index(addr, 2)?;

        let storage = self.storage.read().unwrap();
        Ok(u16::from_le_bytes([
            storage.data[addr],
            storage.data[addr + 1],
        ]))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        let addr = self.checked_index(addr, 1)?;
        let storage = self.storage.read().unwrap();
        Ok(storage.data[addr])
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_word(addr)?;
        Ok((val as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_half(addr)?;
        Ok((val as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_byte(addr)?;
        Ok((val as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        let addr = self.checked_index(addr, 8)?;

        let mut storage = self.storage.write().unwrap();
        let bytes = value.to_le_bytes();
        storage.data[addr..addr + 8].copy_from_slice(&bytes);
        self.record_commit(&mut storage, addr as u64, 8);
        Ok(())
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        let addr = self.checked_index(addr, 4)?;

        let mut storage = self.storage.write().unwrap();
        let bytes = value.to_le_bytes();
        storage.data[addr..addr + 4].copy_from_slice(&bytes);
        self.record_commit(&mut storage, addr as u64, 4);
        Ok(())
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        let addr = self.checked_index(addr, 2)?;

        let mut storage = self.storage.write().unwrap();
        let bytes = value.to_le_bytes();
        storage.data[addr..addr + 2].copy_from_slice(&bytes);
        self.record_commit(&mut storage, addr as u64, 2);
        Ok(())
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        let addr = self.checked_index(addr, 1)?;
        let mut storage = self.storage.write().unwrap();
        storage.data[addr] = value;
        self.record_commit(&mut storage, addr as u64, 1);
        Ok(())
    }

    fn size(&self) -> usize {
        self.size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memory_read_write() {
        let mut mem = SimpleMemory::new(1024);

        // Write and read word
        mem.write_word(0x100, 0x12345678).unwrap();
        assert_eq!(mem.read_word(0x100).unwrap(), 0x12345678);

        // Write and read half word
        mem.write_half(0x200, 0xABCD).unwrap();
        assert_eq!(mem.read_half(0x200).unwrap(), 0xABCD);

        // Write and read byte
        mem.write_byte(0x300, 0x42).unwrap();
        assert_eq!(mem.read_byte(0x300).unwrap(), 0x42);
    }

    #[test]
    fn test_memory_misaligned() {
        let mut mem = SimpleMemory::new(1024);

        // Misaligned word access
        assert!(mem.read_word(0x101).is_err());
        assert!(mem.write_word(0x101, 0).is_err());

        // Misaligned half word access
        assert!(mem.read_half(0x101).is_err());
        assert!(mem.write_half(0x101, 0).is_err());
    }

    #[test]
    fn test_load_program() {
        let mem = SimpleMemory::new(0x2000); // 8KB, enough for 0x1000 address
        let program = vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];

        mem.load_program(&program, 0x1000); // base_addr is ignored, uses relative offset

        assert_eq!(mem.read_byte(0).unwrap(), 0x01);
        assert_eq!(mem.read_byte(7).unwrap(), 0x08);
        assert_eq!(mem.read_word(0).unwrap(), 0x04030201); // little-endian
    }

    #[test]
    fn try_new_rejects_unallocatable_size_without_panicking() {
        assert!(SimpleMemory::try_new((isize::MAX as usize) + 1).is_err());
    }

    #[test]
    fn committed_write_bookkeeping_handles_overlaps_disjoint_and_wide_writes() {
        let mut bk = CommittedWriteBookkeeping::default();
        assert!(!bk.has_active_watches());

        // Watching [100, 108) registers one active span; duplicate snapshot
        // before any overlapping write shares it without growing `active`.
        let snap1 = bk.snapshot(100, 8);
        let snap1_dup = bk.snapshot(100, 8);
        assert_eq!(snap1, snap1_dup);
        assert!(bk.has_active_watches());
        assert_eq!(bk.active.len(), 1);

        // Adjacent non-overlapping writes [92, 100) and [108, 116) keep it intact.
        bk.commit(92, 8);
        bk.commit(108, 8);
        assert!(!bk.span_overwritten(100, 8, &snap1).unwrap());
        assert!(!bk.span_overwritten(100, 8, &snap1_dup).unwrap());

        // A second disjoint watched span [200, 204) is tracked independently.
        let snap2 = bk.snapshot(200, 4);
        assert_eq!(bk.active.len(), 2);

        // A 1-byte interior write to [104, 105) invalidates snap1 (and its
        // duplicate) while leaving snap2 intact.
        bk.commit(104, 1);
        assert!(bk.span_overwritten(100, 8, &snap1).unwrap());
        assert!(bk.span_overwritten(100, 8, &snap1_dup).unwrap());
        assert!(!bk.span_overwritten(200, 4, &snap2).unwrap());
        assert_eq!(bk.active.len(), 1);

        // A wide multi-line write [128, 256) invalidates snap2 and drains active.
        bk.commit(128, 128);
        assert!(bk.span_overwritten(200, 4, &snap2).unwrap());
        assert!(!bk.has_active_watches());
        assert!(bk
            .watch_bloom
            .as_deref()
            .is_none_or(|b| b.iter().all(|&w| w == 0)));

        // A cross-line 8-byte watch [60, 68) invalidates on either line.
        let snap_cross = bk.snapshot(60, 8);
        bk.commit(64, 4);
        assert!(bk.span_overwritten(60, 8, &snap_cross).unwrap());
        assert!(!bk.has_active_watches());

        // Malformed snapshot length returns Protocol error.
        assert!(matches!(
            bk.span_overwritten(100, 8, &[0u8; 8]),
            Err(MemoryError::Protocol(_))
        ));

        // Stress with 4,096 disjoint watched spans removed one by one:
        // counting bloom decrements in O(1) and drains cleanly to all zeros.
        let mut snaps = Vec::with_capacity(4096);
        for i in 0..4096u64 {
            let off = 0x1000 + i * 64;
            snaps.push((off, bk.snapshot(off, 8)));
        }
        assert_eq!(bk.active.len(), 4096);
        bk.commit(0x1000 + 250 * 64 + 7, 1);
        assert!(bk.span_overwritten(snaps[250].0, 8, &snaps[250].1).unwrap());
        assert!(!bk.span_overwritten(snaps[249].0, 8, &snaps[249].1).unwrap());
        assert!(!bk.span_overwritten(snaps[251].0, 8, &snaps[251].1).unwrap());
        assert_eq!(bk.active.len(), 4095);
        for &(off, _) in &snaps {
            bk.commit(off, 8);
        }
        assert!(!bk.has_active_watches());
        assert!(bk
            .watch_bloom
            .as_deref()
            .is_none_or(|b| b.iter().all(|&c| c == 0)));

        // Identical instances produce deterministic byte-identical snapshots,
        // while differing token sequences never alias.
        let mut fresh_a = CommittedWriteBookkeeping::default();
        let mut fresh_b = CommittedWriteBookkeeping::default();
        assert_eq!(fresh_a.snapshot(0x2000, 8), fresh_b.snapshot(0x2000, 8));
        let local_8 = bk.snapshot(0x2000, 8);
        let stale_8 = fresh_a.snapshot(0x2000, 8);
        assert!(!bk.span_overwritten(0x2000, 8, &local_8).unwrap());
        assert!(bk.span_overwritten(0x2000, 8, &stale_8).unwrap());
        let local_1 = bk.snapshot(0x2100, 1);
        let stale_1 = fresh_a.snapshot(0x2100, 1);
        assert!(!bk.span_overwritten(0x2100, 1, &local_1).unwrap());
        assert!(bk.span_overwritten(0x2100, 1, &stale_1).unwrap());

        // True rollover check for both width=8 and width=1: capture token 1 in
        // epoch 0 BEFORE rollover (plus token 0x1_0000_0001 in epoch 0 for
        // width=1), invalidate them, force u64::MAX rollover to (token=1, epoch=1),
        // and verify stale pre-rollover snapshots neither validate nor release
        // the live post-rollover watch.
        let mut roll8 = CommittedWriteBookkeeping::default();
        let pre_wrap_8 = roll8.snapshot(0x3000, 8); // (token=1, epoch=0)
        roll8.commit(0x3000, 8);
        assert!(roll8.span_overwritten(0x3000, 8, &pre_wrap_8).unwrap());
        roll8.next_token = u64::MAX;
        let post_wrap_8 = roll8.snapshot(0x3000, 8); // (token=1, epoch=1)
        assert!(!roll8.span_overwritten(0x3000, 8, &post_wrap_8).unwrap());
        assert!(roll8.span_overwritten(0x3000, 8, &pre_wrap_8).unwrap());
        roll8.release_snapshot(0x3000, 8, &pre_wrap_8); // wrong epoch: no-op
        assert!(!roll8.span_overwritten(0x3000, 8, &post_wrap_8).unwrap());

        let mut roll1 = CommittedWriteBookkeeping::default();
        let pre_wrap_1_tok1 = roll1.snapshot(0x3100, 1); // (token=1, epoch=0)
        roll1.commit(0x3100, 1);
        roll1.next_token = 0x1_0000_0000;
        let pre_wrap_1_hi = roll1.snapshot(0x3100, 1); // (token=0x1_0000_0001, epoch=0)
        roll1.commit(0x3100, 1);
        roll1.next_token = u64::MAX;
        let post_wrap_1 = roll1.snapshot(0x3100, 1); // (token=1, epoch=1)
        assert!(!roll1.span_overwritten(0x3100, 1, &post_wrap_1).unwrap());
        assert!(roll1.span_overwritten(0x3100, 1, &pre_wrap_1_tok1).unwrap());
        assert!(roll1.span_overwritten(0x3100, 1, &pre_wrap_1_hi).unwrap());
        roll1.release_snapshot(0x3100, 1, &pre_wrap_1_tok1);
        roll1.release_snapshot(0x3100, 1, &pre_wrap_1_hi);
        assert!(!roll1.span_overwritten(0x3100, 1, &post_wrap_1).unwrap());

        // Reaching exact `u64::MAX` holds without overflow still decrements on
        // release; only an actual overflow past `u64::MAX` latches fail-safe.
        let mut rc_bk = CommittedWriteBookkeeping::default();
        let rc_snap = rc_bk.snapshot(0x4000, 8);
        rc_bk.active.get_mut(&(0x4000, 0x4008)).unwrap().refs = u64::MAX - 1;
        let _ = rc_bk.snapshot(0x4000, 8); // exact u64::MAX, not overflowed
        assert_eq!(rc_bk.active.get(&(0x4000, 0x4008)).unwrap().refs, u64::MAX);
        assert!(!rc_bk.active.get(&(0x4000, 0x4008)).unwrap().overflowed);
        rc_bk.release_snapshot(0x4000, 8, &rc_snap);
        assert_eq!(
            rc_bk.active.get(&(0x4000, 0x4008)).unwrap().refs,
            u64::MAX - 1
        );
        // Overflow past u64::MAX stays sticky until an overlapping commit.
        let _ = rc_bk.snapshot(0x4000, 8);
        let _ = rc_bk.snapshot(0x4000, 8);
        assert!(rc_bk.active.get(&(0x4000, 0x4008)).unwrap().overflowed);
        rc_bk.release_snapshot(0x4000, 8, &rc_snap);
        assert!(!rc_bk.span_overwritten(0x4000, 8, &rc_snap).unwrap());
        rc_bk.commit(0x4000, 8);
        assert!(!rc_bk.has_active_watches());

        // Releasing a snapshot removes only its own refcount and leaves
        // mismatched/other-caller watches intact; once all holders release,
        // `has_active_watches()` drops back to false.
        let post_wrap = bk.snapshot(0x3000, 8);
        let dup_a = bk.snapshot(0x3000, 8);
        assert_eq!(dup_a, post_wrap);
        bk.release_snapshot(0x3000, 8, &stale_8); // wrong token: no-op
        assert!(!bk.span_overwritten(0x3000, 8, &post_wrap).unwrap());
        bk.release_snapshot(0x3000, 8, &dup_a); // refcount 2 -> 1
        assert!(!bk.span_overwritten(0x3000, 8, &post_wrap).unwrap());
        bk.release_snapshot(0x3000, 8, &post_wrap); // refcount 1 -> 0
        assert!(bk.span_overwritten(0x3000, 8, &post_wrap).unwrap());
        bk.release_snapshot(0x2000, 8, &local_8);
        bk.release_snapshot(0x2100, 1, &local_1);
        assert!(!bk.has_active_watches());
        assert!(bk
            .watch_bloom
            .as_deref()
            .is_none_or(|b| b.iter().all(|&c| c == 0)));
    }
}
