//! Unit tests for Milestone 7-B hart identity, `DirtyPageLog` coherence, and
//! SMP spin-wait hint slice yielding (ADR-0006 §§2.1, 3.4, 4.3).

use super::fast::FastBlockCache;
use super::translation::{AccessKind, SoftwareTlb};
use super::RiscvCore;
use crate::csr::machine;
use crate::isa::IsaProfile;
use crate::memory::{DirtyLogCursor, SimpleMemory, DIRTY_LOG_SLOTS};
use crate::mmu::pte::PagePermissions;
use std::sync::{Arc, Mutex};

#[test]
fn immutable_hart_id_survives_reset_and_mhartid_is_read_only() {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let fetch = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
        crate::physical::NativeRamBackend::new(mem.clone(), 0x8000_0000, 0x4000),
    )));
    let data = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
        crate::physical::NativeRamBackend::new(mem.clone(), 0x8000_0000, 0x4000),
    )));
    let mut core =
        RiscvCore::new_with_physical_access_and_hart_id(mem.clone(), mem, fetch, data, 3);
    assert_eq!(core.hart_id(), 3);
    assert_eq!(core.read_csr(machine::MHARTID).unwrap(), 3);
    assert!(core.write_csr(machine::MHARTID, 99).is_err());
    assert_eq!(core.read_csr(machine::MHARTID).unwrap(), 3);

    core.reset(0x8000_0100, 0);
    assert_eq!(core.hart_id(), 3);
    assert_eq!(core.read_csr(machine::MHARTID).unwrap(), 3);
    assert_eq!(core.state().csr.hart_id(), 3);
}

#[test]
fn zawrs_reports_yields_smp_slice() {
    let ext = crate::ext::zawrs_extension();
    assert!(ext.yields_smp_slice(crate::ext::ExtensionInstruction {
        raw: 0x00D0_0073, // wrs.nto
        length: crate::ext::InstructionLength::Len32,
        claim_index: 0,
    }));
    assert!(ext.yields_smp_slice(crate::ext::ExtensionInstruction {
        raw: 0x01D0_0073, // wrs.sto
        length: crate::ext::InstructionLength::Len32,
        claim_index: 1,
    }));
}

#[test]
fn dirty_page_log_sync_handles_interval_dedup_overflow_and_unaligned_ram_base() {
    const RAM_BASE: u64 = 0x8000_0800; // unaligned by 2 KiB
    const RAM_SIZE: usize = 0x2000;
    let mut mem = SimpleMemory::new(RAM_SIZE);
    mem.enable_dirty_log();

    let mut tlb = SoftwareTlb::new();
    // Track PT page at PPN corresponding to `RAM_BASE + 0x1000` (straddles page boundary!).
    let target_pa = RAM_BASE + 0x1000;
    let target_ppn = target_pa >> 12; // 0x80001
    tlb.insert_for_test(
        0x1000,
        super::translation::SoftwareTlbKey {
            vpn: 1,
            privilege: super::PrivilegeMode::Supervisor,
            access_kind: AccessKind::Load,
            ..super::translation::SoftwareTlbKey::EMPTY
        },
        super::translation::SoftwareTlbValue {
            ppn: 0x80002,
            page_shift: 12,
            perm: PagePermissions::rw(),
        },
        &[target_ppn],
    );

    // Storage page 0 covers [0x8000_0800, 0x8000_1800), which spans BOTH
    // `ppn_lo = 0x80000` AND `ppn_hi = 0x80001` (tracked PT page!).
    let cursor0 = mem.dirty_log_cursor();
    mem.write_bytes_by(Some(0), 0x100, &[1, 2, 3, 4]).unwrap();
    let invalidated = mem.sync_dirty_log(cursor0, |sync| {
        tlb.sync_with_dirty_log(RAM_BASE, RAM_SIZE, sync)
    });
    assert!(
        invalidated,
        "unaligned ram_base storage page 0 must match tracked ppn_hi"
    );

    // Verify single-interval deduplication: repeated writes to page 0 separated
    // by a remote sync MUST append fresh entries each time.
    let c1 = mem.dirty_log_cursor();
    mem.write_bytes_by(Some(0), 0x10, &[0xAA]).unwrap();
    let c2 = mem.dirty_log_cursor();
    assert_eq!(c2.dirty_seq, c1.dirty_seq + 1);
    mem.write_bytes_by(Some(0), 0x20, &[0xBB]).unwrap();
    let c3 = mem.dirty_log_cursor();
    assert_eq!(c3.dirty_seq, c2.dirty_seq + 1);

    // Verify 1,024-entry ring overflow triggers conservative FullInvalidate.
    let mut cache = FastBlockCache::new(IsaProfile::Rv64imafdc, 0x8000_0000, 0x4000, c3.write_gen);
    cache.set_dirty_cursor(c3);
    for _ in 0..=(DIRTY_LOG_SLOTS as u64) {
        mem.write_bytes_by(Some(0), 0x0, &[0xCC]).unwrap();
    }
    let reason = mem.sync_dirty_log(cache.dirty_cursor(), |sync| cache.sync_with_dirty_log(sync));
    assert!(matches!(
        reason,
        Some(super::fast_stats::CacheInvalidationReason::Full)
    ));

    // Verify >4-page write bumps `bulk_invalidate_gen` -> FullInvalidate.
    let c4 = mem.dirty_log_cursor();
    cache.set_dirty_cursor(c4);
    let big = vec![0x55u8; 5 * 4096];
    let mut big_mem = SimpleMemory::new(8 * 4096);
    big_mem.enable_dirty_log();
    let bc0 = big_mem.dirty_log_cursor();
    big_mem.write_bytes_by(Some(0), 0, &big).unwrap();
    let bc1 = big_mem.dirty_log_cursor();
    assert_eq!(bc1.bulk_gen, bc0.bulk_gen + 1);
    let bulk_reason = big_mem.sync_dirty_log(DirtyLogCursor::default(), |sync| {
        cache.sync_with_dirty_log(sync)
    });
    assert!(matches!(
        bulk_reason,
        Some(super::fast_stats::CacheInvalidationReason::Full)
    ));
}
