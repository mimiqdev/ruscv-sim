//! HTIF `tohost` exit-signal decoding and RAM exit observation helpers.

use crate::memory::MemoryError;

/// HTIF Device ID for syscall.
pub(crate) const HTIF_DEVICE_SYSCALL: u64 = 0;
/// HTIF Command ID for syscall.
pub(crate) const HTIF_CMD_SYSCALL: u64 = 0;
/// HTIF device shift.
pub(crate) const HTIF_DEVICE_SHIFT: u64 = 56;
/// HTIF command shift.
pub(crate) const HTIF_CMD_SHIFT: u64 = 48;
/// HTIF device mask.
pub(crate) const HTIF_DEVICE_MASK: u64 = 0xFF << HTIF_DEVICE_SHIFT;
/// HTIF command mask.
pub(crate) const HTIF_CMD_MASK: u64 = 0xFF << HTIF_CMD_SHIFT;
/// HTIF payload mask (lower 48 bits).
pub(crate) const HTIF_PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Extract exit code from tohost value using HTIF format or alternative formats.
///
/// Supports two formats:
/// 1. Standard HTIF format: `tohost = (device << 56) | (cmd << 48) | payload`
///    - device: 8 bits (device ID), must be 0 for syscall/exit
///    - cmd: 8 bits (command ID), must be 0 for exit
///    - payload: 48 bits, exit signal format: `(exit_code << 1) | 1`
///
/// 2. Alternative format (used by some test programs): `tohost = (1 << 63) | exit_code`
///    - bit 63: write marker
///    - bits 0-31: exit code directly
///
/// Returns the exit code if a valid exit signal is detected, `None` otherwise.
pub fn try_extract_exit_code(tohost_value: u64) -> Option<u32> {
    if tohost_value == 0 {
        return None;
    }

    let device = (tohost_value & HTIF_DEVICE_MASK) >> HTIF_DEVICE_SHIFT;
    let cmd = (tohost_value & HTIF_CMD_MASK) >> HTIF_CMD_SHIFT;
    let payload = tohost_value & HTIF_PAYLOAD_MASK;

    if device == HTIF_DEVICE_SYSCALL && cmd == HTIF_CMD_SYSCALL && payload & 1 != 0 {
        return Some((payload >> 1) as u32);
    }

    if tohost_value & (1u64 << 63) != 0 {
        let exit_code = (tohost_value & 0xFFFFFFFF) as u32;
        return Some(exit_code);
    }

    None
}

/// Apply the exit rule to an observed RAM `tohost` value.
///
/// The decoded code is retained before `clear` runs and returned afterwards,
/// so a caller cannot clear the signal first and report a zeroed code. A value
/// that carries no exit command decodes to `None` and leaves the signal
/// untouched for the next observation.
pub(crate) fn take_ram_exit(
    observed: u64,
    clear: impl FnOnce() -> Result<(), MemoryError>,
) -> (Option<u32>, Option<MemoryError>) {
    match try_extract_exit_code(observed) {
        Some(code) => (Some(code), clear().err()),
        None => (None, None),
    }
}
