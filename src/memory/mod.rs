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

/// Number of 64-bit words in the 16,384-bit cache-line bloom filter (2 KiB).
const WATCH_BLOOM_WORDS: usize = 256;

#[inline(always)]
const fn watch_bloom_slot(line: u64) -> (usize, u64) {
    let h = (line.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 50) as usize;
    (h >> 6, 1u64 << (h & 63))
}

/// Byte-precise committed-write reservation bookkeeping for `SimpleMemory`
/// (dev-plan §5.2 M1, §5.5 P2a-precise).
///
/// Tracks only the currently live (not-yet-overwritten) `LR` watched spans in a
/// `BTreeMap<(start, end), token>`, fronted by a 16,384-bit (2 KiB) 64-byte-line
/// bloom filter:
///
/// * When no reservation is active (`active.is_empty()`), ordinary stores do
///   zero bookkeeping work (`has_active_watches() == false`).
/// * When reservations are active, a store checks one bit in `watch_bloom` in
///   O(1) (~1 ns) and only queries `active` on a bloom hit, removing every span
///   whose byte range overlaps `[offset, offset + len)` via a bounded range
///   query `[offset - (max_watch_len - 1), end)`.
/// * Duplicate `LR` snapshots on the same span before an overlapping write
///   reuse the existing token, so `active` stays bounded by distinct live
///   reserved spans.
/// * This preserves exact P2a byte-level precision: a `SC` fails iff a
///   committed write overlapped its reserved byte span, with zero false
///   invalidations from non-overlapping writes.
///
/// The structure lives under the same `RwLock` as the bytes themselves, so a
/// commit and its bookkeeping update are one lock-held sequence with no
/// observable gap.
#[derive(Debug, Default)]
struct CommittedWriteBookkeeping {
    /// Active (not-yet-overwritten) watched spans `(start, end) -> token`.
    active: BTreeMap<(u64, u64), u64>,
    /// 16,384-bit bloom filter over 64-byte line indices `(addr >> 6)` covered
    /// by `active`. Boxed so `SimpleMemory` stays small on the stack and
    /// allocated lazily on first `snapshot`.
    watch_bloom: Option<Box<[u64; WATCH_BLOOM_WORDS]>>,
    /// Maximum byte length among entries in `active` (0 when `active` is empty).
    max_watch_len: u64,
    /// Monotonic token counter (`INVALID_RESERVATION_TOKEN` = 0 is never issued).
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
                    let (word, bit) = watch_bloom_slot(line);
                    bloom[word] |= bit;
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
                let (word, bit) = watch_bloom_slot(line0);
                if (bloom[word] & bit) == 0 {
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
        for &key in &stack_keys[..stack_len] {
            self.active.remove(&key);
        }
        for key in overflow_keys {
            self.active.remove(&key);
        }
        self.rebuild_bloom();
    }

    /// Registers a watched span `[offset, offset + len)` and returns an opaque
    /// `len * 8`-byte snapshot token.
    fn snapshot(&mut self, offset: u64, len: usize) -> Vec<u8> {
        let end = offset.checked_add(len as u64).unwrap_or(offset);
        let token = if len == 0 || end == offset {
            INVALID_RESERVATION_TOKEN
        } else if let Some(&existing) = self.active.get(&(offset, end)) {
            existing
        } else {
            self.next_token = self.next_token.wrapping_add(1);
            if self.next_token == INVALID_RESERVATION_TOKEN {
                self.next_token = 1;
            }
            let token = self.next_token;
            let bloom = self
                .watch_bloom
                .get_or_insert_with(|| Box::new([0u64; WATCH_BLOOM_WORDS]));
            let line0 = offset >> 6;
            let line1 = (end - 1) >> 6;
            for line in line0..=line1 {
                let (word, bit) = watch_bloom_slot(line);
                bloom[word] |= bit;
            }
            self.max_watch_len = self.max_watch_len.max(end - offset);
            self.active.insert((offset, end), token);
            token
        };
        let token_bytes = token.to_le_bytes();
        let mut bytes = Vec::with_capacity(len * 8);
        for _ in 0..len {
            bytes.extend_from_slice(&token_bytes);
        }
        bytes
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
        if snapshot.is_empty() || snapshot.len() != len * 8 {
            return Err(MemoryError::Protocol(
                "committed-write snapshot does not match the reserved span".into(),
            ));
        }
        let token = u64::from_le_bytes(
            snapshot[0..8]
                .try_into()
                .expect("snapshot is a multiple of eight bytes"),
        );
        if token == INVALID_RESERVATION_TOKEN {
            return Ok(true);
        }
        for i in 1..len {
            let lane = u64::from_le_bytes(
                snapshot[i * 8..i * 8 + 8]
                    .try_into()
                    .expect("snapshot is a multiple of eight bytes"),
            );
            if lane != token {
                return Ok(true);
            }
        }
        let Some(end) = offset.checked_add(len as u64) else {
            return Ok(true);
        };
        let intact = self
            .active
            .get(&(offset, end))
            .is_some_and(|&live| live == token);
        Ok(!intact)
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

        // Stress with 500 disjoint watched spans: targeted write invalidates
        // only the overlapped span while leaving the other 499 intact.
        let mut snaps = Vec::with_capacity(500);
        for i in 0..500u64 {
            let off = 0x1000 + i * 64;
            snaps.push((off, bk.snapshot(off, 8)));
        }
        assert_eq!(bk.active.len(), 500);
        bk.commit(0x1000 + 250 * 64 + 7, 1);
        assert!(bk.span_overwritten(snaps[250].0, 8, &snaps[250].1).unwrap());
        assert!(!bk.span_overwritten(snaps[249].0, 8, &snaps[249].1).unwrap());
        assert!(!bk.span_overwritten(snaps[251].0, 8, &snaps[251].1).unwrap());
        assert_eq!(bk.active.len(), 499);
    }
}
