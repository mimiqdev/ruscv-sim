//! Quantum time-accounting ledger (`O`, `E`, `device_marked`, sync counter).
//!
//! Encapsulates the Hart's local offset and boundary-sync state beside the
//! Platform CLINT, cleanly separated from device routing.

use crate::peripherals::Clint;

/// Quantum time-accounting state for [`crate::platform::SystemBus`].
#[derive(Debug, Clone)]
pub struct QuantumLedger {
    /// quantum D3: the Hart's local offset `O` in Platform ticks and the
    /// cumulative boundary-sync count, beside the CLINT under the bus lock, so
    /// a device access can flush the offset (quantum F1) and a fresh Platform
    /// cannot inherit any of them.
    local_offset: u64,
    quantum_syncs: u64,
    /// quantum D3: the anchor `E`, committed time at the last sync, idle jump,
    /// `mtime` store or direct `Q` = 0 advance. A flush moves `C` without
    /// moving it, so `L - E` is the whole accumulated offset (quantum D11).
    anchor: u64,
    /// quantum F1: a Hart device access flushed the offset during the current
    /// turn, so that turn's boundary syncs even when the flush found `O` zero.
    device_marked: bool,
    /// quantum D3: a flush moved committed time during the current turn, so the
    /// boundary counts its sync even when its own commit is a no-op.
    flush_moved: bool,
    /// quantum D3/D9: the value of the last guest or debug store to `mtime`.
    /// A store re-anchors `E` and rebases the contract's in-crate ledger.
    #[cfg(test)]
    mtime_store: Option<u64>,
}

impl Default for QuantumLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl QuantumLedger {
    /// Creates a fresh zero-initialized quantum ledger (`O = 0`, `E = 0`, `syncs = 0`).
    pub const fn new() -> Self {
        Self {
            // quantum D3/F9: a fresh Platform starts with no local offset, no
            // counted syncs and `E` = `C` = 0, so no prior generation can
            // inherit an offset or an anchor.
            local_offset: 0,
            quantum_syncs: 0,
            anchor: 0,
            device_marked: false,
            flush_moved: false,
            #[cfg(test)]
            mtime_store: None,
        }
    }

    /// quantum D3: the Hart's local offset `O` in Platform ticks.
    pub const fn local_offset(&self) -> u64 {
        self.local_offset
    }

    /// quantum D3: the Hart's local time `L` = `C + O`, wrapping.
    pub const fn local_time(&self, committed_mtime: u64) -> u64 {
        committed_mtime.wrapping_add(self.local_offset)
    }

    /// quantum D11: this turn's local time measured from the anchor `E`.
    ///
    /// `L - E` with wrapping subtraction.  A flush moves `C` and `O` without
    /// moving `E`, so measuring from the anchor keeps the whole accumulated
    /// offset after one; the RAM adapter adds this turn's already-charged
    /// ticks to publish the transaction's local time.
    pub fn turn_local_base(&self, committed_mtime: u64) -> u64 {
        self.local_time(committed_mtime).wrapping_sub(self.anchor)
    }

    /// quantum D3: the anchor `E` in Platform ticks, `C` at the last sync,
    /// idle jump, `mtime` store or direct `Q` = 0 advance.
    #[cfg(test)]
    pub(crate) const fn anchor(&self) -> u64 {
        self.anchor
    }

    /// Re-anchors `E` to the current committed `mtime`.
    pub(crate) fn reanchor(&mut self, committed_mtime: u64) {
        self.anchor = committed_mtime;
    }

    /// quantum F1: open a guest turn. A Hart device access by debug work marks
    /// with no turn in progress, so no mark and no flush crosses into the next
    /// guest turn.
    pub(crate) fn begin_transport_turn(&mut self) {
        self.device_marked = false;
        self.flush_moved = false;
    }

    /// quantum F1: whether this turn's Hart device access marked it for a
    /// boundary sync.
    pub(crate) const fn device_marked(&self) -> bool {
        self.device_marked
    }

    /// quantum F1: flush `O` into `C` under this same bus lock, before a Hart
    /// device access sees it, and mark the turn.
    ///
    /// The current turn's delay is still pending, so the device observes the
    /// parity `mtime`. A flush is not a boundary: it makes no target call,
    /// charges no delay, changes no counter, republishes nothing, is not
    /// counted and leaves `E` unchanged (quantum D3). It marks the turn even
    /// when it found `O` zero, because that turn ends in a sync either way.
    pub(crate) fn flush_local_time(&mut self, clint: &mut Clint) {
        if self.local_offset != 0 {
            let committed = clint.read_mtime().wrapping_add(self.local_offset);
            clint.write_mtime(committed);
            self.local_offset = 0;
            self.flush_moved = true;
        }
        self.device_marked = true;
    }

    /// quantum D3/D9: one guest or debug store to `mtime` re-anchors `E` and
    /// records the rebase the contract's ledger checks.
    pub(crate) fn store_anchors_mtime(&mut self, committed: u64) {
        self.anchor = committed;
        #[cfg(test)]
        {
            self.mtime_store = Some(committed);
        }
    }

    /// quantum D3/D9: the last guest or debug store to `mtime`, for the
    /// in-crate rebase of the conservation ledger.
    #[cfg(test)]
    pub(crate) fn take_mtime_store(&mut self) -> Option<u64> {
        self.mtime_store.take()
    }

    /// Seed a local offset without moving committed time or the anchor. Only a
    /// test seeds a boundary with `O` non-zero, because every production
    /// boundary syncs (quantum D6/F7).
    #[cfg(test)]
    pub(crate) fn seed_local_offset(&mut self, offset: u64) {
        self.local_offset = offset;
    }

    /// Seed an F1 turn mark with no device access behind it, so a test can
    /// check that a turn start clears it (quantum F1).
    #[cfg(test)]
    pub(crate) fn seed_turn_mark(&mut self) {
        self.device_marked = true;
    }

    /// quantum D3/D10: the cumulative count of counted boundary syncs in this
    /// Platform generation.
    pub(crate) const fn quantum_syncs(&self) -> u64 {
        self.quantum_syncs
    }

    /// quantum D4: one turn's `advance` enters the local offset `O` in place of
    /// committed time.  A turn with delay ticks checks that local time
    /// `L = C + O + advance` stays representable and a refused advance enters
    /// neither `C` nor `O`; a turn with no delay ticks wraps, like the native
    /// one-tick path (quantum F10).
    pub(crate) fn accumulate_local_offset(
        &mut self,
        clint: &Clint,
        virtual_time: u64,
        virtual_time_bias: u64,
        advance: u64,
        checked: bool,
    ) -> Result<(), String> {
        if checked {
            let fits = clint
                .read_mtime()
                .checked_add(self.local_offset)
                .and_then(|local| local.checked_add(advance));
            let vfits = virtual_time
                .checked_add(self.local_offset)
                .and_then(|local| local.checked_add(advance));
            if (virtual_time_bias == 0 && fits.is_none()) || vfits.is_none() {
                return Err(format!(
                    "Platform local time overflow advancing by {advance} ticks"
                ));
            }
        }
        self.local_offset = self.local_offset.wrapping_add(advance);
        Ok(())
    }

    /// quantum D3: one boundary sync.  Committed time takes the local offset
    /// (wrapping, quantum F10) and the offset returns to zero.  Every sync
    /// re-anchors `E` and clears the F1 turn mark.
    ///
    /// A boundary counts its sync once when it moved committed time or an F1
    /// flush moved it during that turn, so `count` is true only for the
    /// exchange's first moving sync; a second moving sync in the same boundary
    /// commits time without counting again, and a boundary whose sync and flush
    /// both found `O` zero is a no-op and is not counted.  It makes no target
    /// call and charges no delay.
    ///
    /// The result is whether committed time moved during this boundary at all,
    /// by this commit or by an earlier flush in the same turn, so a flush-only
    /// failing turn still republishes `time` and the machine lines from the new
    /// committed time (quantum D3, F1, F6).
    pub(crate) fn commit_local_time(&mut self, clint: &mut Clint, count: bool) -> bool {
        let moved = self.local_offset != 0;
        if moved {
            let committed = clint.read_mtime().wrapping_add(self.local_offset);
            clint.write_mtime(committed);
            self.local_offset = 0;
        }
        self.anchor = clint.read_mtime();
        let flushed = self.flush_moved;
        if count && (moved || flushed) {
            self.quantum_syncs += 1;
        }
        self.device_marked = false;
        self.flush_moved = false;
        moved || flushed
    }
}
