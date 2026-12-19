//! Unit tests for Milestone 7-B hart identity, `DirtyPageLog` coherence, and
//! SMP spin-wait hint slice yielding (ADR-0006 §§2.1, 3.4, 4.3).

use super::fast::FastBlockCache;
use super::translation::{AccessKind, SoftwareTlb};
use super::RiscvCore;
use crate::csr::machine;
use crate::isa::IsaProfile;
use crate::memory::{DirtyLogCursor, MemoryInterface, SimpleMemory, DIRTY_LOG_SLOTS};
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

#[test]
fn slow_store_tracking_consumes_pending_remote_dirty_page_invalidation() {
    const RAM_BASE: u64 = 0x8000_0000;
    const RAM_SIZE: usize = 0x4000;
    const TARGET_PC: u64 = RAM_BASE + 0x1000;
    const UNRELATED: u64 = RAM_BASE + 0x2000;

    let addi = |rd: u32, rs1: u32, imm12: i32| -> u32 {
        (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    };
    let jalr = |rd: u32, rs1: u32, imm12: i32| -> u32 {
        (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x67
    };
    let jal = |rd: u32, off: i32| -> u32 {
        let u = off as u32;
        (((u >> 20) & 1) << 31)
            | (((u >> 1) & 0x3FF) << 21)
            | (((u >> 11) & 1) << 20)
            | (((u >> 12) & 0xFF) << 12)
            | (rd << 7)
            | 0x6F
    };
    let amoadd_d = |rd: u32, rs2: u32, rs1: u32| -> u32 {
        (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
    };

    let make_core = || {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
        mem.lock().unwrap().enable_dirty_log();
        let fetch = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
            crate::physical::NativeRamBackend::new(mem.clone(), RAM_BASE, RAM_SIZE),
        )));
        let data = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
            crate::physical::NativeRamBackend::new(mem.clone(), RAM_BASE, RAM_SIZE),
        )));
        let mut core = RiscvCore::new_with_physical_access_and_hart_id(
            mem.clone(),
            mem.clone(),
            fetch,
            data,
            0,
        );
        core.set_ram_window(RAM_BASE, RAM_SIZE);
        core.set_physical_storage_alignment(RAM_BASE, RAM_SIZE);
        let write_gen = mem.lock().unwrap().write_generation_counter();
        core.enable_native_ram_tlb(write_gen, RAM_BASE, RAM_SIZE);
        core.attach_native_ram_handle(mem.clone());
        core.set_smp_mode(true);
        core.reset(RAM_BASE, 0);
        {
            let mut g = mem.lock().unwrap();
            let put = |g: &mut SimpleMemory, addr: u64, words: &[u32]| {
                for (i, w) in words.iter().enumerate() {
                    g.write_word((addr - RAM_BASE) + (i as u64) * 4, *w)
                        .unwrap();
                }
            };
            put(
                &mut g,
                RAM_BASE,
                &[
                    amoadd_d(22, 15, 12), // 0x00: slow-path local store to UNRELATED
                    jalr(1, 13, 0),       // 0x04: call TARGET_PC
                    jal(0, 0),            // 0x08: halt loop
                ],
            );
            put(
                &mut g,
                TARGET_PC,
                &[
                    addi(20, 0, 0x11), // patched remotely to 0x99
                    jalr(0, 1, 0),
                ],
            );
        }
        core.sync_caches_with_dirty_log();
        (core, mem)
    };

    let run_batch = |core: &mut RiscvCore, mem: &Arc<Mutex<SimpleMemory>>, max_steps: u64| {
        let g = mem.lock().unwrap();
        let (out, _, _, _) =
            g.with_fast_slice_for_hart(0, |slice, track_writes, cursor, recorder| {
                let out = core.run_fast_batch_on_ram(
                    super::fast::FastRamSlice {
                        bytes: slice,
                        base: RAM_BASE,
                        write_gen: cursor.write_gen,
                        tohost_offset: None,
                        track_writes,
                    },
                    max_steps,
                    |off, len| {
                        let _ = recorder.record_and_check(off, len);
                    },
                );
                (out, out.wrote_ram)
            });
        out
    };

    let prime_and_patch = |core: &mut RiscvCore, mem: &Arc<Mutex<SimpleMemory>>| {
        // Prime FastBlockCache at TARGET_PC returning x20 = 0x11.
        core.state_mut().pc = TARGET_PC;
        core.state_mut().regs[1] = RAM_BASE + 0x08;
        core.state_mut().regs[20] = 0;
        let out = run_batch(core, mem, 4);
        assert!(out.executed >= 2, "must prime TARGET_PC via fast batch");
        assert_eq!(core.state().regs[20], 0x11);
        let primed_cursor = mem.lock().unwrap().dirty_log_cursor();
        core.set_caches_dirty_cursor(primed_cursor, true);

        // Record remote write (hart 1) patching TARGET_PC to return 0x99 WITHOUT
        // calling sync_caches_with_dirty_log on hart 0.
        mem.lock()
            .unwrap()
            .write_bytes_by(
                Some(1),
                TARGET_PC - RAM_BASE,
                &addi(20, 0, 0x99).to_le_bytes(),
            )
            .unwrap();
        assert_ne!(
            core.fast_cache.as_ref().unwrap().dirty_cursor(),
            mem.lock().unwrap().dirty_log_cursor(),
            "remote dirty-page invalidation must be pending right before slow store"
        );
    };

    // 1. Real AMOADD.D instruction hits `finish_hart_store_tlb_tracking` (src/core/mod.rs:5320).
    {
        let (mut core, mem) = make_core();
        prime_and_patch(&mut core, &mem);
        core.state_mut().pc = RAM_BASE;
        core.state_mut().regs[12] = UNRELATED;
        core.state_mut().regs[13] = TARGET_PC;
        core.state_mut().regs[15] = 1;
        core.state_mut().regs[20] = 0;
        core.state_mut().regs[22] = 0;
        core.step().unwrap();
        assert_eq!(
            core.fast_cache.as_ref().unwrap().dirty_cursor(),
            mem.lock().unwrap().dirty_log_cursor(),
            "finish_hart_store_tlb_tracking must consume pending remote dirty log"
        );
        // Execute `jalr x1, x13, 0` -> TARGET_PC via fast batch: must observe 0x99!
        run_batch(&mut core, &mem, 4);
        assert_eq!(
            core.state().regs[20],
            0x99,
            "finish_hart_store_tlb_tracking must not advance cursor past unconsumed remote write"
        );
        assert_eq!(core.state().regs[22], 0);
        assert_eq!(
            mem.lock()
                .unwrap()
                .read_dword(UNRELATED - RAM_BASE)
                .unwrap(),
            1
        );
    }

    // 2. Direct probe of `finish_hart_multi_store_tlb_tracking` (src/core/mod.rs:5359).
    {
        let (mut core, mem) = make_core();
        prime_and_patch(&mut core, &mem);
        let pre_gen = core.begin_hart_store_tlb_tracking(Some((true, UNRELATED, 8)));
        mem.lock()
            .unwrap()
            .write_bytes_by(Some(0), UNRELATED - RAM_BASE, &1u64.to_le_bytes())
            .unwrap();
        core.finish_hart_multi_store_tlb_tracking(pre_gen, UNRELATED, 8, None, 1);
        core.state_mut().pc = TARGET_PC;
        core.state_mut().regs[1] = RAM_BASE + 0x08;
        core.state_mut().regs[20] = 0;
        run_batch(&mut core, &mem, 4);
        assert_eq!(
            core.state().regs[20],
            0x99,
            "finish_hart_multi_store_tlb_tracking must not advance cursor past unconsumed remote write"
        );
    }

    // 3. Direct probe of `finish_hart_ext_store_tracking` (src/core/mod.rs:5433).
    {
        let (mut core, mem) = make_core();
        prime_and_patch(&mut core, &mem);
        let pre_gen = core.begin_hart_ext_store_tracking();
        mem.lock()
            .unwrap()
            .write_bytes_by(Some(0), UNRELATED - RAM_BASE, &1u64.to_le_bytes())
            .unwrap();
        let tracked = core.finish_hart_ext_store_tracking(pre_gen, &[(UNRELATED, 8)]);
        assert!(matches!(tracked, super::ExtStoreTracking::TrackedNativeRam));
        core.state_mut().pc = TARGET_PC;
        core.state_mut().regs[1] = RAM_BASE + 0x08;
        core.state_mut().regs[20] = 0;
        run_batch(&mut core, &mem, 4);
        assert_eq!(
            core.state().regs[20],
            0x99,
            "finish_hart_ext_store_tracking must not advance cursor past unconsumed remote write"
        );
    }
}
