//! Run defaults, HTIF/tohost exit decoding and signature dump.

use crate::memory::{MemoryError, MemoryInterface};
use std::sync::{Arc, Mutex};

use super::*;

/// Default maximum cycles before timeout
pub(super) const DEFAULT_MAX_CYCLES: u64 = 10_000_000;

/// Default tohost address (matches Spike's HTIF at 0x40008000)
pub(super) const DEFAULT_TOHOST: u64 = 0x4000_8000;

/// HTIF MMIO base address (matches Spike's HTIF device).
pub(super) const HTIF_BASE: u64 = SYSTEM_BUS_HTIF_BASE;
/// HTIF MMIO size (single 8-byte register for tohost).
pub(super) const HTIF_SIZE: usize = SYSTEM_BUS_HTIF_SIZE;

// HTIF (Host-Target Interface) constants
/// HTIF Device ID for syscall
pub(crate) const HTIF_DEVICE_SYSCALL: u64 = 0;
/// HTIF Command ID for syscall
pub(crate) const HTIF_CMD_SYSCALL: u64 = 0;
/// HTIF device shift
pub(crate) const HTIF_DEVICE_SHIFT: u64 = 56;
/// HTIF command shift
pub(crate) const HTIF_CMD_SHIFT: u64 = 48;
/// HTIF device mask
pub(crate) const HTIF_DEVICE_MASK: u64 = 0xFF << HTIF_DEVICE_SHIFT;
/// HTIF command mask
pub(crate) const HTIF_CMD_MASK: u64 = 0xFF << HTIF_CMD_SHIFT;
/// HTIF payload mask (lower 48 bits)
pub(crate) const HTIF_PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Dump signature data from memory
///
/// Reads signature region from memory and returns as bytes.
/// Returns None if signature section info is not available.
pub fn dump_signature(
    mem: &Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    sig_info: Option<&crate::elf::SignatureInfo>,
) -> Result<Option<Vec<u8>>, ExecutorError> {
    let sig_info = match sig_info {
        Some(info) => info,
        None => return Ok(None),
    };

    let addr = sig_info.vaddr;
    let size = sig_info.size;

    if size == 0 {
        return Ok(Some(Vec::new()));
    }

    let mut data = Vec::with_capacity(size as usize);
    let mut current_addr = addr;

    // Read memory in larger chunks to reduce lock overhead
    while data.len() < size as usize {
        let guard = mem.lock().unwrap();
        let bytes_to_read = ((size as usize - data.len()).min(8)).min(8);

        // Try to read 8 bytes at a time if aligned
        if bytes_to_read == 8 && current_addr % 8 == 0 {
            match guard.read_dword(current_addr) {
                Ok(value) => {
                    // Store bytes in little-endian order
                    for i in 0..8 {
                        data.push((value >> (i * 8)) as u8);
                    }
                    current_addr += 8;
                }
                Err(_) => {
                    // Fall back to byte-by-byte read
                    drop(guard);
                    break;
                }
            }
        } else {
            // Read byte by byte for remaining bytes
            match guard.read_byte(current_addr) {
                Ok(byte) => {
                    data.push(byte);
                    current_addr += 1;
                }
                Err(e) => {
                    return Err(ExecutorError::ExecutionError(format!(
                        "Failed to read signature byte at 0x{:016x}: {}",
                        current_addr, e
                    )));
                }
            }
        }
    }

    // Fall back to byte-by-byte read for remaining bytes
    while data.len() < size as usize {
        let guard = mem.lock().unwrap();
        match guard.read_byte(current_addr) {
            Ok(byte) => {
                data.push(byte);
                current_addr += 1;
            }
            Err(e) => {
                return Err(ExecutorError::ExecutionError(format!(
                    "Failed to read signature byte at 0x{:016x}: {}",
                    current_addr, e
                )));
            }
        }
    }

    Ok(Some(data))
}

/// Extract exit code from tohost value using HTIF format or alternative formats
///
/// Supports two formats:
/// 1. Standard HTIF format: tohost = (device << 56) | (cmd << 48) | payload
///    - device: 8 bits (device ID), must be 0 for syscall/exit
///    - cmd: 8 bits (command ID), must be 0 for exit
///    - payload: 48 bits, exit signal format: (exit_code << 1) | 1
///
/// 2. Alternative format (used by some test programs): tohost = (1 << 63) | exit_code
///    - bit 63: write marker
///    - bits 0-31: exit code directly
///
/// Extract exit code from tohost value using HTIF format or alternative formats
///
/// Returns the exit code if a valid exit signal is detected, None otherwise.
/// True for a host-view failure that must be reported, as opposed to an
/// ordinary unmapped/misaligned address that the run loop already treats as a
/// later observation (dev-plan D6: a failed debug transport is a host failure).
pub(crate) fn is_host_view_failure(error: &MemoryError) -> bool {
    matches!(
        error,
        MemoryError::Backend(_) | MemoryError::Protocol(_) | MemoryError::Unknown(_)
    )
}

pub(crate) fn try_extract_exit_code(tohost_value: u64) -> Option<u32> {
    // Skip zero value (no signal)
    if tohost_value == 0 {
        return None;
    }

    // Try standard HTIF format first
    // Extract device (bits 56-63)
    let device = (tohost_value & HTIF_DEVICE_MASK) >> HTIF_DEVICE_SHIFT;
    // Extract command (bits 48-55)
    let cmd = (tohost_value & HTIF_CMD_MASK) >> HTIF_CMD_SHIFT;
    // Extract payload (bits 0-47)
    let payload = tohost_value & HTIF_PAYLOAD_MASK;

    // Standard HTIF: device=0, cmd=0, payload lowest bit = 1
    if device == HTIF_DEVICE_SYSCALL && cmd == HTIF_CMD_SYSCALL && payload & 1 != 0 {
        return Some((payload >> 1) as u32);
    }

    // Try alternative format: (1 << 63) | exit_code
    // This is used by some RISC-V test programs that set bit 63 as a write marker
    if tohost_value & (1u64 << 63) != 0 {
        // Extract exit code from lower 32 bits (or 16 bits for small values)
        let exit_code = (tohost_value & 0xFFFFFFFF) as u32;
        return Some(exit_code);
    }

    // No recognized exit signal format
    None
}

/// Clear tohost value in memory (Spike-compatible behavior)
///
/// After processing a tohost write, the tohost location should be cleared to 0.
#[allow(dead_code)] // Retained raw-memory compatibility helper, not facade lifecycle.
pub(crate) fn clear_tohost(
    mem: &Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    tohost_addr: u64,
    verbose: bool,
) {
    let tohost_pa = tohost_addr; // Already physical address in callers
    if let Ok(mut guard) = mem.lock() {
        // Write 8 bytes of zeros to clear tohost
        for i in 0..8 {
            if let Err(e) = guard.write_byte(tohost_pa + i, 0) {
                if verbose {
                    eprintln!("[WARN] Failed to clear tohost byte {}: {}", i, e);
                }
            }
        }
    } else if verbose {
        eprintln!("[WARN] Failed to lock memory for clear_tohost");
    }
}
