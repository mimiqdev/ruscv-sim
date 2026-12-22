//! Machine scheduler and `HartSlot` metadata snapshot (ADR-0007 §3.1).
//!
//! The snapshot type is plain data separate from the live `Installed` and
//! `HartSlot` structs; the destructuring is exhaustive without `..`.

use super::{HartLifecycle, HartSlot, Installed};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};

pub(crate) const MACHINE_SCHEDULER_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HartSlotSnapshot {
    pub(crate) lifecycle: HartLifecycle,
    pub(crate) reset_pc: u64,
    pub(crate) completed_turns: u64,
    pub(crate) retired_instructions: u64,
    pub(crate) dm_haltreq: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchedulerSnapshot {
    pub(crate) active_hart_cursor: u32,
    pub(crate) slice_turns_completed: u64,
    pub(crate) consecutive_idle_jumps_without_turn: u64,
    pub(crate) virtual_deadline: Option<u64>,
    pub(crate) harts: Vec<HartSlotSnapshot>,
}

impl SchedulerSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(MACHINE_SCHEDULER_SCHEMA_VERSION);
        w.write_u32(self.active_hart_cursor);
        w.write_u64(self.slice_turns_completed);
        w.write_u64(self.consecutive_idle_jumps_without_turn);
        w.write_option_u64(self.virtual_deadline);
        w.write_u64(self.harts.len() as u64);
        for hart in &self.harts {
            w.write_u8(match hart.lifecycle {
                HartLifecycle::Running => 0,
                HartLifecycle::Parked => 1,
            });
            w.write_u64(hart.reset_pc);
            w.write_u64(hart.completed_turns);
            w.write_u64(hart.retired_instructions);
            w.write_bool(hart.dm_haltreq);
        }
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != MACHINE_SCHEDULER_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: MACHINE_SCHEDULER_SCHEMA_VERSION,
                found: version,
            });
        }
        let active_hart_cursor = r.read_u32()?;
        let slice_turns_completed = r.read_u64()?;
        let consecutive_idle_jumps_without_turn = r.read_u64()?;
        let virtual_deadline = r.read_option_u64()?;
        let count = usize::try_from(r.read_u64()?)
            .map_err(|_| SnapshotError::malformed("hart count exceeds usize"))?;
        if count == 0 || count > crate::memory::MAX_SMP_HARTS {
            return Err(SnapshotError::malformed(format!(
                "scheduler snapshot hart count {count} is outside 1..={}",
                crate::memory::MAX_SMP_HARTS
            )));
        }
        if active_hart_cursor as usize >= count {
            return Err(SnapshotError::malformed(format!(
                "active hart cursor {active_hart_cursor} is outside 0..{count}"
            )));
        }
        let mut harts = Vec::with_capacity(count);
        for _ in 0..count {
            let lifecycle = match r.read_u8()? {
                0 => HartLifecycle::Running,
                1 => HartLifecycle::Parked,
                other => {
                    return Err(SnapshotError::malformed(format!(
                        "invalid HartLifecycle encoding {other}"
                    )))
                }
            };
            let reset_pc = r.read_u64()?;
            let completed_turns = r.read_u64()?;
            let retired_instructions = r.read_u64()?;
            let dm_haltreq = r.read_bool()?;
            if dm_haltreq {
                return Err(SnapshotError::malformed(
                    "pending debug halt request is not checkpointable",
                ));
            }
            harts.push(HartSlotSnapshot {
                lifecycle,
                reset_pc,
                completed_turns,
                retired_instructions,
                dm_haltreq,
            });
        }
        r.finish()?;
        Ok(Self {
            active_hart_cursor,
            slice_turns_completed,
            consecutive_idle_jumps_without_turn,
            virtual_deadline,
            harts,
        })
    }

    pub(crate) fn section(&self) -> SnapshotSection {
        SnapshotSection::new(MACHINE_SCHEDULER_SCHEMA_VERSION, self.encode())
    }
}

impl Installed {
    pub(crate) fn snapshot_scheduler(&self) -> Result<SchedulerSnapshot, SnapshotError> {
        // Exhaustive classification of every Installed field without `..`.
        let Installed {
            harts,
            num_harts,
            smp_slice_turns,
            active_hart_cursor,
            slice_turns_completed,
            secondary_hart_reset_policy,
            boot_a2,
            platform,
            image,
            quantum,
            virtual_deadline,
            pending_on_time_failure,
            pending_terminal_event,
            pending_platform_events,
            max_consecutive_idle_jumps,
            consecutive_idle_jumps_without_turn,
            diagnostics_enabled,
            imsic_present,
            has_custom_devices,
            warm_reboot_on_syscon_reset,
            reset_pc,
            boot_regs,
            replay_recorder,
            replay_player,
            #[cfg(test)]
            before_turn,
            #[cfg(test)]
            after_turn_start,
            #[cfg(test)]
            ledger,
        } = self;
        // Construction/config fields are checked against the effective record
        // at the machine layer.
        let _ = (
            smp_slice_turns,
            secondary_hart_reset_policy,
            boot_a2,
            platform,
            image,
            max_consecutive_idle_jumps,
            has_custom_devices,
            warm_reboot_on_syscon_reset,
            reset_pc,
            boot_regs,
            diagnostics_enabled,
            imsic_present,
        );
        #[cfg(test)]
        {
            let _ = (before_turn, after_turn_start, ledger);
        }
        if *quantum != 0 {
            return Err(SnapshotError::malformed(
                "non-zero quantum is not checkpointable",
            ));
        }
        if pending_on_time_failure.is_some()
            || *pending_terminal_event
            || !pending_platform_events.is_empty()
        {
            return Err(SnapshotError::malformed(
                "pending Platform event/terminal state must be drained before checkpoint",
            ));
        }
        if replay_recorder.is_some() || replay_player.is_some() {
            return Err(SnapshotError::malformed(
                "active record/replay run is not checkpointable",
            ));
        }
        if *num_harts as usize != harts.len() || harts.is_empty() {
            return Err(SnapshotError::malformed(
                "installed hart slots do not match num_harts",
            ));
        }
        if *active_hart_cursor >= *num_harts {
            return Err(SnapshotError::malformed(
                "active hart cursor lies outside installed hart slots",
            ));
        }
        let mut snapped_harts = Vec::with_capacity(harts.len());
        for (index, slot) in harts.iter().enumerate() {
            let HartSlot {
                core: _,
                lifecycle,
                reset_pc,
                completed_turns,
                retired_instructions,
                dm_haltreq,
            } = slot;
            if *dm_haltreq || index > u32::MAX as usize {
                return Err(SnapshotError::malformed(
                    "hart has a pending debug halt request",
                ));
            }
            snapped_harts.push(HartSlotSnapshot {
                lifecycle: *lifecycle,
                reset_pc: *reset_pc,
                completed_turns: *completed_turns,
                retired_instructions: *retired_instructions,
                dm_haltreq: *dm_haltreq,
            });
        }
        Ok(SchedulerSnapshot {
            active_hart_cursor: *active_hart_cursor,
            slice_turns_completed: *slice_turns_completed,
            consecutive_idle_jumps_without_turn: *consecutive_idle_jumps_without_turn,
            virtual_deadline: *virtual_deadline,
            harts: snapped_harts,
        })
    }

    pub(crate) fn restore_scheduler(
        &mut self,
        snapshot: &SchedulerSnapshot,
    ) -> Result<(), SnapshotError> {
        let Installed {
            harts,
            num_harts,
            smp_slice_turns: _,
            active_hart_cursor,
            slice_turns_completed,
            secondary_hart_reset_policy: _,
            boot_a2: _,
            platform: _,
            image: _,
            quantum: _,
            virtual_deadline,
            pending_on_time_failure,
            pending_terminal_event,
            pending_platform_events,
            max_consecutive_idle_jumps: _,
            consecutive_idle_jumps_without_turn,
            diagnostics_enabled: _,
            imsic_present: _,
            has_custom_devices: _,
            warm_reboot_on_syscon_reset: _,
            reset_pc: _,
            boot_regs: _,
            replay_recorder,
            replay_player,
            #[cfg(test)]
                before_turn: _,
            #[cfg(test)]
                after_turn_start: _,
            #[cfg(test)]
                ledger: _,
        } = self;
        if replay_recorder.is_some() || replay_player.is_some() {
            return Err(SnapshotError::malformed(
                "fresh restore Machine unexpectedly has replay state",
            ));
        }
        if snapshot.harts.len() != *num_harts as usize
            || snapshot.harts.len() != harts.len()
            || snapshot.active_hart_cursor >= *num_harts
        {
            return Err(SnapshotError::malformed(
                "scheduler snapshot does not match reconstructed Machine hart count",
            ));
        }
        for (slot, saved) in harts.iter_mut().zip(&snapshot.harts) {
            let HartSlot {
                core: _,
                lifecycle,
                reset_pc,
                completed_turns,
                retired_instructions,
                dm_haltreq,
            } = slot;
            if saved.dm_haltreq {
                return Err(SnapshotError::malformed(
                    "pending debug halt request is not restorable",
                ));
            }
            *lifecycle = saved.lifecycle;
            *reset_pc = saved.reset_pc;
            *completed_turns = saved.completed_turns;
            *retired_instructions = saved.retired_instructions;
            *dm_haltreq = saved.dm_haltreq;
        }
        *active_hart_cursor = snapshot.active_hart_cursor;
        *slice_turns_completed = snapshot.slice_turns_completed;
        *consecutive_idle_jumps_without_turn = snapshot.consecutive_idle_jumps_without_turn;
        *virtual_deadline = snapshot.virtual_deadline;
        *pending_on_time_failure = None;
        *pending_terminal_event = false;
        pending_platform_events.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_snapshot_round_trips_and_validates_shape() {
        let snapshot = SchedulerSnapshot {
            active_hart_cursor: 1,
            slice_turns_completed: 2,
            consecutive_idle_jumps_without_turn: 3,
            virtual_deadline: Some(0x1000),
            harts: vec![
                HartSlotSnapshot {
                    lifecycle: HartLifecycle::Running,
                    reset_pc: 0x8000_0000,
                    completed_turns: 7,
                    retired_instructions: 11,
                    dm_haltreq: false,
                },
                HartSlotSnapshot {
                    lifecycle: HartLifecycle::Parked,
                    reset_pc: 0x8000_0100,
                    completed_turns: 4,
                    retired_instructions: 5,
                    dm_haltreq: false,
                },
            ],
        };
        let encoded = snapshot.encode();
        let decoded = SchedulerSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.section(), snapshot.section());

        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(SchedulerSnapshot::decode(&trailing).is_err());

        let mut bad_cursor = snapshot.clone();
        bad_cursor.active_hart_cursor = 2;
        assert!(SchedulerSnapshot::decode(&bad_cursor.encode()).is_err());

        let mut pending_haltreq = snapshot;
        pending_haltreq.harts[0].dm_haltreq = true;
        assert!(SchedulerSnapshot::decode(&pending_haltreq.encode()).is_err());
    }
}
