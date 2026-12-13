//! Hart-owned Physical Memory Protection (PMP) matching and enforcement (`G = 0`).
//!
//! Implements RISC-V Privileged Spec §3.7 address matching (`OFF`, `TOR`, `NA4`,
//! `NAPOT` up to full 56-bit physical address space), lowest-index priority,
//! partial-overlap rejection, lock (`L`) enforcement across M/S/U privilege modes,
//! and page-uniform permission queries for fast-path preservation.

use super::translation::PhysicalPermissionFault;
use super::PrivilegeMode;
use crate::csr::{pmpcfg, PmpBank, PMPADDR_MASK};
use crate::physical::PhysicalAccessKind;

/// Number of architectural PMP entries supported when PMP is enabled.
pub(crate) const PMP_ENTRIES: usize = 16;

/// Uniform PMP permissions across an entire 4 KiB guest-physical page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PmpPagePerms {
    pub(crate) r: bool,
    pub(crate) w: bool,
    pub(crate) x: bool,
}

impl PmpPagePerms {
    pub(crate) const ALL: Self = Self {
        r: true,
        w: true,
        x: true,
    };
    pub(crate) const NONE: Self = Self {
        r: false,
        w: false,
        x: false,
    };
}

/// Returns the inclusive physical byte span `[start, end_incl]` matched by PMP
/// entry `index` (`0..16`) at granularity `G = 0`, or `None` when disabled/empty.
#[inline]
pub(crate) fn entry_range(bank: &PmpBank, index: usize) -> Option<(u128, u128)> {
    debug_assert!(index < PMP_ENTRIES);
    let cfg = bank.entry_cfg(index);
    let addr = bank.entry_addr(index) & PMPADDR_MASK;
    match cfg & pmpcfg::A_MASK {
        pmpcfg::A_OFF => None,
        pmpcfg::A_TOR => {
            let base = if index == 0 {
                0
            } else {
                u128::from(bank.entry_addr(index - 1) & PMPADDR_MASK) << 2
            };
            let top = u128::from(addr) << 2;
            (base < top).then(|| (base, top - 1))
        }
        pmpcfg::A_NA4 => {
            let base = u128::from(addr) << 2;
            Some((base, base + 3))
        }
        pmpcfg::A_NAPOT => {
            // `addr` is 54-bit (`t <= 54`), so `1u128 << t` and `1u128 << (t + 3)` never overflow.
            let t = addr.trailing_ones();
            let base = (u128::from(addr) & !((1u128 << t) - 1)) << 2;
            let size = 1u128 << (t + 3);
            Some((base, base + size - 1))
        }
        _ => unreachable!("2-bit PMP A field is exhaustive"),
    }
}

/// Checks 16-entry PMP permissions for `[paddr, paddr + len)` at `privilege`.
///
/// Follows RISC-V Privileged Spec §3.7.2:
/// - Lowest matching entry (`0..16`) wins.
/// - Partial overlap (matching some but not all bytes of `[paddr, paddr + len)`)
///   always fails with `AccessFault`, irrespective of `L`, `R`, `W`, `X`.
/// - When `L = 0`, M-mode accesses are permitted regardless of `R/W/X`; when
///   `L = 1`, `R/W/X` are enforced in M, S, and U modes.
/// - When no entry matches any byte, M-mode is permitted and S/U-mode is denied.
pub(crate) fn check_pmp_access(
    bank: &PmpBank,
    paddr: u64,
    len: usize,
    access: PhysicalAccessKind,
    privilege: PrivilegeMode,
) -> Result<(), PhysicalPermissionFault> {
    if len == 0 {
        return Ok(());
    }
    let acc_start = u128::from(paddr);
    let acc_end = acc_start + (len as u128) - 1;

    for i in 0..PMP_ENTRIES {
        let Some((r_start, r_end)) = entry_range(bank, i) else {
            continue;
        };
        if r_start <= acc_end && r_end >= acc_start {
            if acc_start < r_start || acc_end > r_end {
                return Err(PhysicalPermissionFault {
                    paddr,
                    access,
                    privilege,
                });
            }
            let cfg = bank.entry_cfg(i);
            if (cfg & pmpcfg::L) == 0 && privilege == PrivilegeMode::Machine {
                return Ok(());
            }
            let allowed = match access {
                PhysicalAccessKind::Fetch => (cfg & pmpcfg::X) != 0,
                PhysicalAccessKind::DataRead => (cfg & pmpcfg::R) != 0,
                PhysicalAccessKind::DataWrite => (cfg & pmpcfg::W) != 0,
            };
            return if allowed {
                Ok(())
            } else {
                Err(PhysicalPermissionFault {
                    paddr,
                    access,
                    privilege,
                })
            };
        }
    }

    if privilege == PrivilegeMode::Machine {
        Ok(())
    } else {
        Err(PhysicalPermissionFault {
            paddr,
            access,
            privilege,
        })
    }
}

/// Returns `Some(perms)` when every byte in the 4 KiB page `[page_pa, page_pa + 4096)`
/// maps to the same single PMP decision at `privilege` (either wholly covered by
/// the lowest overlapping PMP entry, or wholly uncovered by all 16 entries).
///
/// Returns `None` when any PMP region boundary splits the 4 KiB page, signaling
/// the fast path to fall back to single-step for byte-exact enforcement.
#[inline]
pub(crate) fn pmp_uniform_page_perms(
    bank: &PmpBank,
    page_pa: u64,
    privilege: PrivilegeMode,
) -> Option<PmpPagePerms> {
    let page_start = u128::from(page_pa & !0xFFFu64);
    let page_end = page_start + 4095;

    for i in 0..PMP_ENTRIES {
        let Some((r_start, r_end)) = entry_range(bank, i) else {
            continue;
        };
        if r_start <= page_end && r_end >= page_start {
            if r_start > page_start || r_end < page_end {
                return None;
            }
            let cfg = bank.entry_cfg(i);
            if (cfg & pmpcfg::L) == 0 && privilege == PrivilegeMode::Machine {
                return Some(PmpPagePerms::ALL);
            }
            return Some(PmpPagePerms {
                r: (cfg & pmpcfg::R) != 0,
                w: (cfg & pmpcfg::W) != 0,
                x: (cfg & pmpcfg::X) != 0,
            });
        }
    }

    if privilege == PrivilegeMode::Machine {
        Some(PmpPagePerms::ALL)
    } else {
        Some(PmpPagePerms::NONE)
    }
}

#[cfg(test)]
#[path = "pmp_tests.rs"]
mod tests;
