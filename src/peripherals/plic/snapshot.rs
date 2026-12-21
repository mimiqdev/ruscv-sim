//! Canonical snapshot of PLIC priorities, pending/in-service bits, and contexts.

use super::{Plic, PlicContext, MAX_INTERRUPT_SOURCES};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};

pub(crate) const PLIC_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlicContextSnapshot {
    pub(crate) threshold: u32,
    pub(crate) enabled: [u32; 32],
    pub(crate) claimed: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlicSnapshot {
    pub(crate) num_sources: u32,
    pub(crate) num_contexts: u32,
    pub(crate) priorities: Vec<u32>,
    pub(crate) pending: Vec<u32>,
    pub(crate) in_service: Vec<u32>,
    pub(crate) contexts: Vec<PlicContextSnapshot>,
}

impl PlicSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(PLIC_SNAPSHOT_SCHEMA_VERSION);
        w.write_u32(self.num_sources);
        w.write_u32(self.num_contexts);
        w.write_u32(self.priorities.len() as u32);
        for &priority in &self.priorities {
            w.write_u32(priority);
        }
        w.write_u32(self.pending.len() as u32);
        for &word in &self.pending {
            w.write_u32(word);
        }
        w.write_u32(self.in_service.len() as u32);
        for &word in &self.in_service {
            w.write_u32(word);
        }
        for context in &self.contexts {
            w.write_u32(context.threshold);
            for &word in &context.enabled {
                w.write_u32(word);
            }
            match context.claimed {
                Some(id) => {
                    w.write_u8(1);
                    w.write_u32(id);
                }
                None => w.write_u8(0),
            }
        }
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != PLIC_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: PLIC_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let num_sources = r.read_u32()?;
        if num_sources == 0 || num_sources as usize > MAX_INTERRUPT_SOURCES {
            return Err(SnapshotError::malformed(format!(
                "PLIC snapshot source count {num_sources} is invalid"
            )));
        }
        let num_contexts = r.read_u32()?;
        if num_contexts == 0 {
            return Err(SnapshotError::malformed("PLIC snapshot has zero contexts"));
        }
        let priority_count = r.read_u32()? as usize;
        if priority_count != num_sources as usize {
            return Err(SnapshotError::malformed(
                "PLIC priority vector length does not match source count",
            ));
        }
        let mut priorities = Vec::with_capacity(priority_count);
        for _ in 0..priority_count {
            let priority = r.read_u32()?;
            if priority > super::MAX_PRIORITY {
                return Err(SnapshotError::malformed(format!(
                    "PLIC priority {priority} exceeds {}",
                    super::MAX_PRIORITY
                )));
            }
            priorities.push(priority);
        }
        let word_count = (num_sources as usize).div_ceil(32);
        let pending_len = r.read_u32()? as usize;
        if pending_len != word_count {
            return Err(SnapshotError::malformed(
                "PLIC pending vector length does not match source count",
            ));
        }
        let mut pending = Vec::with_capacity(pending_len);
        for _ in 0..pending_len {
            pending.push(r.read_u32()?);
        }
        let in_service_len = r.read_u32()? as usize;
        if in_service_len != word_count {
            return Err(SnapshotError::malformed(
                "PLIC in-service vector length does not match source count",
            ));
        }
        let mut in_service = Vec::with_capacity(in_service_len);
        for _ in 0..in_service_len {
            in_service.push(r.read_u32()?);
        }
        let mut contexts = Vec::with_capacity(num_contexts as usize);
        for _ in 0..num_contexts {
            let threshold = r.read_u32()?;
            if threshold > super::MAX_PRIORITY {
                return Err(SnapshotError::malformed(format!(
                    "PLIC threshold {threshold} exceeds {}",
                    super::MAX_PRIORITY
                )));
            }
            let mut enabled = [0u32; 32];
            for word in &mut enabled {
                *word = r.read_u32()?;
            }
            let claimed = match r.read_u8()? {
                0 => None,
                1 => {
                    let id = r.read_u32()?;
                    if id == 0 || id >= num_sources {
                        return Err(SnapshotError::malformed(format!(
                            "PLIC claimed source {id} is outside 1..{num_sources}"
                        )));
                    }
                    Some(id)
                }
                other => {
                    return Err(SnapshotError::malformed(format!(
                        "invalid PLIC claimed tag {other}"
                    )))
                }
            };
            contexts.push(PlicContextSnapshot {
                threshold,
                enabled,
                claimed,
            });
        }
        r.finish()?;
        Ok(Self {
            num_sources,
            num_contexts,
            priorities,
            pending,
            in_service,
            contexts,
        })
    }
}

impl Plic {
    pub(crate) fn snapshot_state(&self) -> PlicSnapshot {
        // Exhaustive classification of every Plic field without `..`.
        let Plic {
            base_addr,
            num_sources,
            num_contexts,
            priorities,
            pending,
            in_service,
            contexts,
            interrupt_callback,
        } = self;
        let _ = (base_addr, interrupt_callback);
        PlicSnapshot {
            num_sources: *num_sources,
            num_contexts: *num_contexts,
            priorities: priorities.clone(),
            pending: pending.clone(),
            in_service: in_service.clone(),
            contexts: contexts
                .iter()
                .map(|context| {
                    let PlicContext {
                        threshold,
                        enabled,
                        claimed,
                    } = context;
                    PlicContextSnapshot {
                        threshold: *threshold,
                        enabled: *enabled,
                        claimed: *claimed,
                    }
                })
                .collect(),
        }
    }

    pub(crate) fn restore_state(&mut self, snapshot: &PlicSnapshot) -> Result<(), SnapshotError> {
        if snapshot.num_sources != self.num_sources
            || snapshot.num_contexts != self.num_contexts
            || snapshot.priorities.len() != self.priorities.len()
            || snapshot.pending.len() != self.pending.len()
            || snapshot.in_service.len() != self.in_service.len()
            || snapshot.contexts.len() != self.contexts.len()
        {
            return Err(SnapshotError::malformed(
                "PLIC snapshot shape does not match configured PLIC",
            ));
        }
        let Plic {
            base_addr: _,
            num_sources: _,
            num_contexts: _,
            priorities,
            pending,
            in_service,
            contexts,
            interrupt_callback: _,
        } = self;
        priorities.clone_from(&snapshot.priorities);
        pending.clone_from(&snapshot.pending);
        in_service.clone_from(&snapshot.in_service);
        for (context, saved) in contexts.iter_mut().zip(&snapshot.contexts) {
            let PlicContext {
                threshold,
                enabled,
                claimed,
            } = context;
            *threshold = saved.threshold;
            *enabled = saved.enabled;
            *claimed = saved.claimed;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plic() -> Plic {
        let mut plic = Plic::new(0x0c00_0000, 32, 2);
        plic.write_priority(10, 5);
        plic.write_enable(0, 0, 1 << 10);
        plic.write_threshold(1, 2);
        plic.trigger_interrupt(10);
        let claimed = plic.claim_interrupt(0);
        assert_eq!(claimed, 10);
        plic
    }

    #[test]
    fn plic_snapshot_round_trips_priorities_pending_in_service_and_contexts() {
        let plic = sample_plic();
        let snapshot = plic.snapshot_state();
        let encoded = snapshot.encode();
        let decoded = PlicSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);

        let mut fresh = Plic::new(0x0c00_0000, 32, 2);
        fresh.restore_state(&decoded).unwrap();
        assert_eq!(fresh.snapshot_state(), snapshot);
        assert_eq!(fresh.get_claimed(0), Some(10));
        assert!(fresh.is_in_service(10));
        assert_eq!(fresh.read_priority(10), 5);
        assert_eq!(fresh.read_enable(0, 0), 1 << 10);
        assert_eq!(fresh.read_threshold(1), 2);

        let mut bad = encoded.clone();
        bad[0] = 9;
        assert!(PlicSnapshot::decode(&bad).is_err());
        let mut wrong = Plic::new(0x0c00_0000, 32, 1);
        assert!(wrong.restore_state(&decoded).is_err());
    }
}
