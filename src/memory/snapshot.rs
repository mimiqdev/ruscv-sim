//! Canonical snapshots of native guest RAM and the Platform-side LR watch table.
//!
//! Snapshot types are plain data separate from the live `SimpleMemory` storage.
//! Derived write generations, dirty-page logs, and the bloom filter are rebuilt
//! cold rather than captured (ADR-0007 §3.2).

use super::{
    CommittedWriteBookkeeping, MemoryStorage, SimpleMemory, WatchEntry, MAX_SMP_HARTS,
    WATCH_BLOOM_SLOTS,
};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};
use std::collections::BTreeMap;

/// Schema version of the canonical RAM page section.
pub(crate) const RAM_SNAPSHOT_SCHEMA_VERSION: u32 = 1;
/// Schema version of the LR watch-table section.
pub(crate) const LR_WATCH_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchSnapshot {
    start: u64,
    end: u64,
    token: u64,
    epoch: u64,
    refs: u64,
    overflowed: bool,
    owner_hart_mask: u32,
    hart_refs: [u8; MAX_SMP_HARTS],
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LrWatchSnapshot {
    watches: Vec<WatchSnapshot>,
    next_token: u64,
    wrap_epoch: u64,
}

impl LrWatchSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(LR_WATCH_SNAPSHOT_SCHEMA_VERSION);
        w.write_u64(self.next_token);
        w.write_u64(self.wrap_epoch);
        w.write_u64(self.watches.len() as u64);
        for watch in &self.watches {
            w.write_u64(watch.start);
            w.write_u64(watch.end);
            w.write_u64(watch.token);
            w.write_u64(watch.epoch);
            w.write_u64(watch.refs);
            w.write_bool(watch.overflowed);
            w.write_u32(watch.owner_hart_mask);
            w.write_bytes(&watch.hart_refs);
        }
        w.into_bytes()
    }

    pub(crate) fn validate_ram_bounds(&self, ram_size: usize) -> Result<(), SnapshotError> {
        let max_size = ram_size as u64;
        let mut previous = None;
        for watch in &self.watches {
            if watch.start >= watch.end || watch.end > max_size {
                return Err(SnapshotError::malformed(format!(
                    "LR watch span [{:#x}, {:#x}) lies outside RAM size {max_size:#x}",
                    watch.start, watch.end
                )));
            }
            if let Some(prev) = previous {
                if (watch.start, watch.end) <= prev {
                    return Err(SnapshotError::malformed(
                        "LR watch spans are not in canonical sorted order",
                    ));
                }
            }
            previous = Some((watch.start, watch.end));
        }
        Ok(())
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != LR_WATCH_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: LR_WATCH_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let next_token = r.read_u64()?;
        let wrap_epoch = r.read_u64()?;
        let count = usize::try_from(r.read_u64()?)
            .map_err(|_| SnapshotError::malformed("LR watch count exceeds usize"))?;
        let mut watches = Vec::with_capacity(count.min(1024));
        let mut previous_key = None;
        for _ in 0..count {
            let start = r.read_u64()?;
            let end = r.read_u64()?;
            if start >= end {
                return Err(SnapshotError::malformed(format!(
                    "LR watch span [{start:#x}, {end:#x}) is empty or inverted"
                )));
            }
            if let Some(prev) = previous_key {
                if (start, end) <= prev {
                    return Err(SnapshotError::malformed(
                        "LR watch spans are not in canonical sorted order",
                    ));
                }
            }
            previous_key = Some((start, end));
            let token = r.read_u64()?;
            if token == 0 {
                return Err(SnapshotError::malformed("LR watch has invalid zero token"));
            }
            let epoch = r.read_u64()?;
            let refs = r.read_u64()?;
            let overflowed = r.read_bool()?;
            if refs == 0 && !overflowed {
                return Err(SnapshotError::malformed(
                    "LR watch has zero references but is not overflowed",
                ));
            }
            let owner_hart_mask = r.read_u32()?;
            let hart_byte_len = MAX_SMP_HARTS;
            let hart_bytes = r.read_bytes(hart_byte_len)?;
            let mut hart_refs = [0u8; MAX_SMP_HARTS];
            hart_refs.copy_from_slice(hart_bytes);
            for (h, &count) in hart_refs.iter().enumerate() {
                let bit = (owner_hart_mask >> h) & 1 != 0;
                if count > 0 && !bit {
                    return Err(SnapshotError::malformed(
                        "LR watch hart reference count lacks owner mask bit",
                    ));
                }
            }
            watches.push(WatchSnapshot {
                start,
                end,
                token,
                epoch,
                refs,
                overflowed,
                owner_hart_mask,
                hart_refs,
            });
        }
        r.finish()?;
        Ok(Self {
            watches,
            next_token,
            wrap_epoch,
        })
    }
}

impl SimpleMemory {
    /// Captures a coherent copy of the full RAM byte array.
    pub(crate) fn snapshot_ram_bytes(&self) -> Vec<u8> {
        let storage = self.storage.read().unwrap();
        storage.data.clone()
    }

    /// Captures the Platform-side LR watch table and its deterministic token
    /// counters.
    pub(crate) fn snapshot_lr_watch(&self) -> LrWatchSnapshot {
        let storage = self.storage.read().unwrap();
        let MemoryStorage {
            data: _,
            bookkeeping,
            dirty_log: _,
            remote_reservation_invalidated: _,
        } = &*storage;
        let CommittedWriteBookkeeping {
            active,
            watch_bloom: _,
            max_watch_len: _,
            wrap_epoch,
            next_token,
        } = bookkeeping;
        let watches = active
            .iter()
            .map(|(&(start, end), entry)| {
                let WatchEntry {
                    token,
                    epoch,
                    refs,
                    overflowed,
                    owner_hart_mask,
                    hart_refs,
                } = entry;
                WatchSnapshot {
                    start,
                    end,
                    token: *token,
                    epoch: *epoch,
                    refs: *refs,
                    overflowed: *overflowed,
                    owner_hart_mask: *owner_hart_mask,
                    hart_refs: *hart_refs,
                }
            })
            .collect();
        LrWatchSnapshot {
            watches,
            next_token: *next_token,
            wrap_epoch: *wrap_epoch,
        }
    }

    /// Installs captured RAM bytes and the LR watch table into this freshly
    /// constructed storage object, rebuilding the bloom filter cold.
    pub(crate) fn restore_state(
        &self,
        ram: &[u8],
        watch: &LrWatchSnapshot,
    ) -> Result<(), SnapshotError> {
        if ram.len() != self.size {
            return Err(SnapshotError::malformed(format!(
                "RAM section length {} does not match configured RAM size {}",
                ram.len(),
                self.size
            )));
        }
        watch.validate_ram_bounds(self.size)?;
        let mut active = BTreeMap::new();
        let mut max_len = 0u64;
        for entry in &watch.watches {
            active.insert(
                (entry.start, entry.end),
                WatchEntry {
                    token: entry.token,
                    epoch: entry.epoch,
                    refs: entry.refs,
                    overflowed: entry.overflowed,
                    owner_hart_mask: entry.owner_hart_mask,
                    hart_refs: entry.hart_refs,
                },
            );
            max_len = max_len.max(entry.end - entry.start);
        }
        let mut storage = self.storage.write().unwrap();
        storage.data.copy_from_slice(ram);
        let bookkeeping = &mut storage.bookkeeping;
        bookkeeping.active = active;
        bookkeeping.next_token = watch.next_token;
        bookkeeping.wrap_epoch = watch.wrap_epoch;
        bookkeeping.max_watch_len = max_len;
        if watch.watches.is_empty() {
            bookkeeping.watch_bloom = None;
        } else {
            bookkeeping.watch_bloom = Some(Box::new([0u8; WATCH_BLOOM_SLOTS]));
            bookkeeping.rebuild_bloom();
        }
        // Derived RAM coherence state is rebuilt cold.
        storage.remote_reservation_invalidated = false;
        storage.dirty_log.seq = 0;
        storage.dirty_log.bulk_invalidate_gen = 0;
        if let Some(ring) = storage.dirty_log.ring.as_deref_mut() {
            ring.fill(0);
        }
        // The fresh storage starts at write generation 0; keep it there.
        self.reset_write_generation();
        Ok(())
    }

    fn reset_write_generation(&self) {
        self.write_generation
            .store(0, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_and_lr_watch_snapshot_round_trip() {
        let mut memory = SimpleMemory::new(0x4000);
        memory
            .write_bytes(0x100, &[1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap();
        let reserved = memory.atomic_load_reserved(0x100, 8).unwrap();
        let ram = memory.snapshot_ram_bytes();
        let watch = memory.snapshot_lr_watch();
        assert_eq!(watch.watches.len(), 1);
        let encoded = watch.encode();
        let decoded = LrWatchSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, watch);

        let mut fresh = SimpleMemory::new(0x4000);
        fresh.restore_state(&ram, &decoded).unwrap();
        assert_eq!(fresh.snapshot_ram_bytes(), ram);
        assert_eq!(fresh.snapshot_lr_watch(), watch);
        // The restored reservation snapshot is live and still succeeds.
        assert!(fresh
            .atomic_store_conditional(0x100, 8, &[9; 8], 0x100, 8, &reserved.snapshot)
            .unwrap());
        // Non-zero RAM bytes longer than snapshot fail closed.
        let wrong = SimpleMemory::new(0x2000);
        assert!(wrong.restore_state(&ram, &watch).is_err());
        // An all-zero page is not emitted at all; encoded payload matches.
        let mut bytes = encoded.clone();
        bytes.push(0);
        assert!(LrWatchSnapshot::decode(&bytes).is_err());
        let _ = RAM_SNAPSHOT_SCHEMA_VERSION;
    }
}
