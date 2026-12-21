//! Machine-side platform snapshot wrapper over RAM, LR watch, and `SystemBus`.

use super::Platform;
use crate::memory::{LrWatchSnapshot, SimpleMemory};
use crate::platform::SystemBusSnapshot;
use crate::snapshot::SnapshotError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlatformSnapshot {
    pub(crate) ram: Vec<u8>,
    pub(crate) lr_watch: LrWatchSnapshot,
    pub(crate) flat_mtime: Option<u64>,
    pub(crate) bus: Option<SystemBusSnapshot>,
}

impl Platform {
    pub(crate) fn snapshot_state(&mut self) -> Result<PlatformSnapshot, SnapshotError> {
        // Exhaustive classification of every Platform field without `..`.
        let Platform {
            ram,
            typed: _,
            fetch: _,
            data: _,
            hart_fetch: _,
            hart_data: _,
            inbound: _,
            form: _,
            placement: _,
            ram_base: _,
            ram_size: _,
            selected_tohost: _,
            ram_tohost_offset: _,
            ram_fromhost_offset: _,
            uart: _,
            host_uart,
            events: _,
            bus,
            flat_mtime,
            tick_period: _,
        } = self;
        if host_uart.is_some() {
            return Err(SnapshotError::malformed(
                "host UART target is not checkpointable",
            ));
        }
        let native_ram = ram
            .native_memory()
            .ok_or_else(|| SnapshotError::malformed("TLM RAM route is not checkpointable"))?;
        let ram_handle = native_ram
            .lock()
            .map_err(|_| SnapshotError::malformed("RAM lock poisoned"))?;
        let ram_bytes = ram_handle.snapshot_ram_bytes();
        let lr_watch = ram_handle.snapshot_lr_watch();
        drop(ram_handle);
        let (bus_snapshot, flat_mtime_snapshot) = match bus {
            Some(bus) => {
                let mut bus = bus
                    .lock()
                    .map_err(|_| SnapshotError::malformed("SystemBus lock poisoned"))?;
                (Some(bus.snapshot_state()?), None)
            }
            None => (None, Some(*flat_mtime)),
        };
        Ok(PlatformSnapshot {
            ram: ram_bytes,
            lr_watch,
            flat_mtime: flat_mtime_snapshot,
            bus: bus_snapshot,
        })
    }

    pub(crate) fn restore_state(
        &mut self,
        snapshot: &PlatformSnapshot,
    ) -> Result<(), SnapshotError> {
        let Platform {
            ram,
            typed: _,
            fetch: _,
            data: _,
            hart_fetch: _,
            hart_data: _,
            inbound: _,
            form: _,
            placement: _,
            ram_base: _,
            ram_size: _,
            selected_tohost: _,
            ram_tohost_offset: _,
            ram_fromhost_offset: _,
            uart: _,
            host_uart,
            events: _,
            bus,
            flat_mtime,
            tick_period: _,
        } = self;
        if host_uart.is_some() {
            return Err(SnapshotError::malformed(
                "host UART target cannot be restored",
            ));
        }
        match (bus.as_mut(), snapshot.bus.as_ref(), snapshot.flat_mtime) {
            (Some(bus), Some(saved), None) => {
                bus.lock()
                    .map_err(|_| SnapshotError::malformed("SystemBus lock poisoned"))?
                    .restore_state(saved)?;
            }
            (None, None, Some(mtime)) => {
                *flat_mtime = mtime;
            }
            _ => {
                return Err(SnapshotError::malformed(
                    "platform snapshot kind does not match the reconstructed platform",
                ))
            }
        }
        let native_ram = ram
            .native_memory()
            .ok_or_else(|| SnapshotError::malformed("TLM RAM route is not restorable"))?;
        let ram_handle = native_ram
            .lock()
            .map_err(|_| SnapshotError::malformed("RAM lock poisoned"))?;
        SimpleMemory::restore_state(&ram_handle, &snapshot.ram, &snapshot.lr_watch)
    }
}
