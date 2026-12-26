//! Run defaults, HTIF/tohost exit decoding and signature dump.

use crate::memory::{MemoryError, MemoryInterface};
#[cfg(test)]
pub(crate) use crate::platform::{
    try_extract_exit_code, HTIF_CMD_SHIFT, HTIF_CMD_SYSCALL, HTIF_DEVICE_SHIFT, HTIF_DEVICE_SYSCALL,
};
use std::sync::{Arc, Mutex};

use super::*;

/// Default maximum cycles before timeout
pub(super) const DEFAULT_MAX_CYCLES: u64 = 10_000_000;

/// Default tohost address (matches Spike's HTIF at 0x40008000)
pub(super) const DEFAULT_TOHOST: u64 = 0x4000_8000;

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

    let size_usize = usize::try_from(size).map_err(|_| {
        ExecutorError::ExecutionError(format!(
            "Signature region size {size} exceeds host address space"
        ))
    })?;
    if addr.checked_add(size - 1).is_none() {
        return Err(ExecutorError::ExecutionError(format!(
            "Signature region address 0x{addr:016x} size {size} overflows the address space"
        )));
    }

    let mut data = Vec::new();
    data.try_reserve_exact(size_usize).map_err(|err| {
        ExecutorError::ExecutionError(format!(
            "Signature region size {size} cannot be allocated: {err}"
        ))
    })?;
    let mut current_addr = addr;

    // Read memory in larger chunks to reduce lock overhead
    while data.len() < size_usize {
        let guard = mem.lock().unwrap();
        let bytes_to_read = (size_usize - data.len()).min(8);

        // Try to read 8 bytes at a time if aligned
        if bytes_to_read == 8 && current_addr.is_multiple_of(8) {
            match guard.read_dword(current_addr) {
                Ok(value) => {
                    // Store bytes in little-endian order
                    data.extend_from_slice(&value.to_le_bytes());
                    current_addr = match current_addr.checked_add(8) {
                        Some(next) => next,
                        None if data.len() == size_usize => break,
                        None => {
                            return Err(ExecutorError::ExecutionError(format!(
                                "Signature region address 0x{current_addr:016x} overflows the address space"
                            )));
                        }
                    };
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
                    current_addr = match current_addr.checked_add(1) {
                        Some(next) => next,
                        None if data.len() == size_usize => break,
                        None => {
                            return Err(ExecutorError::ExecutionError(format!(
                                "Signature region address 0x{current_addr:016x} overflows the address space"
                            )));
                        }
                    };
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
    while data.len() < size_usize {
        let guard = mem.lock().unwrap();
        match guard.read_byte(current_addr) {
            Ok(byte) => {
                data.push(byte);
                current_addr = match current_addr.checked_add(1) {
                    Some(next) => next,
                    None if data.len() == size_usize => break,
                    None => {
                        return Err(ExecutorError::ExecutionError(format!(
                            "Signature region address 0x{current_addr:016x} overflows the address space"
                        )));
                    }
                };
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
