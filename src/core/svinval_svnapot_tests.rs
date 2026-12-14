use super::*;
use crate::core::fast::FastRamSlice;
use crate::core::translation::{AccessKind, SoftwareTlb};
use crate::csr::{envcfg, machine, mstatus, pmpcfg, supervisor, SATP_MODE_SV39, SATP_MODE_SV57};
use crate::ext::CompositionRoute;
use crate::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::{flags, PageTableEntry};
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x20_0000;
const PROG_PA: u64 = 0x8000_1000;
const ROOT_PPN: u64 = 0x80010;
const MID_PPN: u64 = 0x80011;
const LEAF_PPN: u64 = 0x80012;
const L3_PPN: u64 = 0x80013;
const L4_PPN: u64 = 0x80014;
const DATA_PA: u64 = 0x8002_0000;
const DATA_VA: u64 = 0x0000_0000_2000_0000;

fn nop() -> u32 {
    0x0000_0013
}

fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sd(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xfff;
    ((imm >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | ((imm & 0x1f) << 7)
        | 0x23
}

fn sinval_vma(rs1: u8, rs2: u8) -> u32 {
    (0b0001011 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn sfence_w_inval() -> u32 {
    0x1800_0073
}

fn sfence_inval_ir() -> u32 {
    0x1810_0073
}

fn sfence_vma(rs1: u8, rs2: u8) -> u32 {
    (0b0001001 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn setup_core(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    svinval: bool,
    svnapot: bool,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data)
        .with_max_paging_mode(max_paging)
        .expect("set max paging")
        .with_svinval(svinval)
        .expect("set svinval")
        .with_svnapot(svnapot);
    core.reset(PROG_PA, RAM_BASE);
    core.set_ram_window(RAM_BASE, RAM_SIZE);
    let gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(gen, RAM_BASE, RAM_SIZE);
    core.attach_native_ram_handle(ram.clone());
    core.compose_isa_with_paging(isa, max_paging, Vec::new(), CompositionRoute::Bounded)
        .expect("compose isa");
    core.set_svinval(svinval).expect("set svinval");
    core.set_svnapot(svnapot);
    (core, ram)
}

fn write_pte(ram: &Arc<Mutex<SimpleMemory>>, table_ppn: u64, vpn: u64, pte: u64) {
    let paddr = (table_ppn << 12) + vpn * 8;
    ram.lock()
        .unwrap()
        .write_dword(paddr - RAM_BASE, pte)
        .unwrap();
}

fn setup_sv39_identity_prog_and_data(ram: &Arc<Mutex<SimpleMemory>>, data_leaf_pte: u64) {
    let prog_vpn2 = (PROG_PA >> 30) & 0x1ff;
    let prog_leaf =
        ((PROG_PA >> 30) << 28) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
    write_pte(ram, ROOT_PPN, prog_vpn2, prog_leaf);

    let vpn2 = (DATA_VA >> 30) & 0x1ff;
    let vpn1 = (DATA_VA >> 21) & 0x1ff;
    let vpn0 = (DATA_VA >> 12) & 0x1ff;
    write_pte(ram, ROOT_PPN, vpn2, (MID_PPN << 10) | flags::V);
    write_pte(ram, MID_PPN, vpn1, (LEAF_PPN << 10) | flags::V);
    for idx in 0..16u64 {
        write_pte(ram, LEAF_PPN, vpn0 + idx, data_leaf_pte);
    }
}

fn warm_block(core: &mut RiscvCore, ram: &Arc<Mutex<SimpleMemory>>, pc: u64) {
    let saved_pc = core.state().pc;
    core.state_mut().pc = pc;
    let out = {
        let guard = ram.lock().unwrap();
        guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                1,
                |off, len| rec.record(off, len),
            );
            (out, out.wrote_ram)
        })
    };
    assert_eq!(out.executed, 1);
    assert!(core.fast_cache_has_block(pc));
    core.state_mut().pc = saved_pc;
}

#[test]
fn svinval_privilege_tvm_encoding_and_capability_gating() {
    // 1. Disabled svinval traps in M/S/U.
    let (mut core_off, ram_off) =
        setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv39, false, false);
    {
        let mut r = ram_off.lock().unwrap();
        r.write_word(PROG_PA - RAM_BASE, sinval_vma(0, 0)).unwrap();
        r.write_word(PROG_PA + 4 - RAM_BASE, sfence_w_inval())
            .unwrap();
        r.write_word(PROG_PA + 8 - RAM_BASE, sfence_inval_ir())
            .unwrap();
    }
    for (idx, priv_mode) in [
        PrivilegeMode::Machine,
        PrivilegeMode::Supervisor,
        PrivilegeMode::User,
    ]
    .into_iter()
    .enumerate()
    {
        for step_idx in 0..3u64 {
            let pc = PROG_PA + step_idx * 4;
            core_off.state_mut().pc = pc;
            core_off.state_mut().privilege = priv_mode;
            core_off.state_mut().csr.set_privilege(priv_mode);
            core_off.state_mut().csr.set_mstatus(0);
            let out = core_off.step_outcome();
            assert!(
                matches!(
                    out,
                    StepOutcome::TrapEntered(TrapEntered {
                        cause: Trap::Exception(ExceptionCause::IllegalInstruction),
                        ..
                    })
                ),
                "disabled svinval must trap at idx={idx}, step={step_idx}: {out:?}"
            );
        }
    }

    // 2. Enabled svinval: test M, S (TVM=0), S (TVM=1), U, and malformed encodings.
    let (mut core, ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv39, true, false);
    let bad_sinval_rd = sinval_vma(0, 0) | (1 << 7); // rd = x1
    let bad_fence_rd = sfence_w_inval() | (1 << 7); // rd = x1
    let bad_fence_rs1 = sfence_w_inval() | (1 << 15); // rs1 = x1
    let bad_fence_rs2 = sfence_w_inval() | (2 << 20); // rs2 = x2 (only 0, 1 valid)
    {
        let mut r = ram.lock().unwrap();
        r.write_word(PROG_PA - RAM_BASE, sfence_w_inval()).unwrap();
        r.write_word(PROG_PA + 4 - RAM_BASE, sinval_vma(0, 0))
            .unwrap();
        r.write_word(PROG_PA + 8 - RAM_BASE, sfence_inval_ir())
            .unwrap();
        r.write_word(PROG_PA + 12 - RAM_BASE, bad_sinval_rd)
            .unwrap();
        r.write_word(PROG_PA + 16 - RAM_BASE, bad_fence_rd).unwrap();
        r.write_word(PROG_PA + 20 - RAM_BASE, bad_fence_rs1)
            .unwrap();
        r.write_word(PROG_PA + 24 - RAM_BASE, bad_fence_rs2)
            .unwrap();
    }

    // M-mode and S-mode (TVM=0) retire all 3 valid Svinval instructions.
    for priv_mode in [PrivilegeMode::Machine, PrivilegeMode::Supervisor] {
        core.state_mut().pc = PROG_PA;
        core.state_mut().privilege = priv_mode;
        core.state_mut().csr.set_privilege(priv_mode);
        core.state_mut().csr.set_mstatus(0);
        for _ in 0..3 {
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
        }
        // Invalid encodings must trap in M-mode and S-mode.
        for bad_off in [12u64, 16, 20, 24] {
            core.state_mut().pc = PROG_PA + bad_off;
            core.state_mut().privilege = priv_mode;
            core.state_mut().csr.set_privilege(priv_mode);
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::TrapEntered(TrapEntered {
                    cause: Trap::Exception(ExceptionCause::IllegalInstruction),
                    ..
                })
            ));
        }
    }

    // S-mode with TVM=1: sfence.w.inval & sfence.inval.ir MUST retire, sinval.vma MUST trap!
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_mstatus(mstatus::TVM);
    core.state_mut().pc = PROG_PA;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    )); // sfence.w.inval
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    )); // sinval.vma traps on TVM=1
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().pc = PROG_PA + 8;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    )); // sfence.inval.ir

    // U-mode: all 3 trap.
    for off in [0u64, 4, 8] {
        core.state_mut().privilege = PrivilegeMode::User;
        core.state_mut().csr.set_privilege(PrivilegeMode::User);
        core.state_mut().csr.set_mstatus(0);
        core.state_mut().pc = PROG_PA + off;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::TrapEntered(TrapEntered {
                cause: Trap::Exception(ExceptionCause::IllegalInstruction),
                ..
            })
        ));
    }
}

#[test]
fn sinval_vma_invalidates_tlb_fast_cache_and_ignores_supm_pointer_masking() {
    let (mut core, ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv39, true, false);
    core.set_pointer_masking(true);

    let pte_a = (DATA_PA >> 2) | flags::V | flags::R | flags::W | flags::A | flags::D;
    setup_sv39_identity_prog_and_data(&ram, pte_a);
    {
        let mut r = ram.lock().unwrap();
        r.write_dword(DATA_PA - RAM_BASE, 0xAAAA_1111).unwrap();
        r.write_word(PROG_PA - RAM_BASE, ld(5, 6, 0)).unwrap(); // ld x5, 0(x6)
        r.write_word(PROG_PA + 4 - RAM_BASE, sinval_vma(7, 0))
            .unwrap(); // sinval.vma x7, x0
        r.write_word(PROG_PA + 8 - RAM_BASE, ld(8, 6, 0)).unwrap(); // ld x8, 0(x6)
        r.write_word(PROG_PA + 12 - RAM_BASE, sinval_vma(6, 0))
            .unwrap(); // sinval.vma x6, x0
        r.write_word(PROG_PA + 16 - RAM_BASE, ld(9, 6, 0)).unwrap(); // ld x9, 0(x6)
        r.write_word(PROG_PA + 20 - RAM_BASE, nop()).unwrap();
    }

    core.state_mut()
        .csr
        .write(machine::MENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap(); // PMLEN=7
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut()
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
        .unwrap();
    core.state_mut().regs[6] = DATA_VA;
    core.state_mut().regs[7] = DATA_VA | (0x5Au64 << 57); // tagged pointer

    // Step 0: load from DATA_VA -> admits TLB entry, loads 0xAAAA_1111.
    core.state_mut().pc = PROG_PA;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xAAAA_1111);

    // Warm fast block cache on PROG_PA + 20 (physical, bare/identity-mapped).
    warm_block(&mut core, &ram, PROG_PA + 20);
    assert!(core.fast_cache_has_block(PROG_PA + 20));

    // Trapping sinval.vma under TVM=1 must NOT flush TLB or FastBlockCache.
    let inv_before_trap = core.software_tlb_stats().unwrap().invalidations;
    core.state_mut().csr.set_mstatus(mstatus::TVM);
    core.state_mut().pc = PROG_PA + 12;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::IllegalInstruction),
            ..
        })
    ));
    assert!(core.fast_cache_has_block(PROG_PA + 20));
    assert_eq!(
        core.software_tlb_stats().unwrap().invalidations,
        inv_before_trap
    );
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_mstatus(0);

    // Re-warm TLB after MPP trap-return epoch change and verify tagged vs untagged sinval.vma.
    core.state_mut().pc = PROG_PA;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let stats_warm = core.software_tlb_stats().unwrap();
    warm_block(&mut core, &ram, PROG_PA + 20);
    assert!(core.fast_cache_has_block(PROG_PA + 20));

    // Step 1: sinval.vma with tagged x7 -> rs1 is NOT pointer-masked -> TLB entry stays warm.
    core.state_mut().pc = PROG_PA + 4;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    // Fast cache invalidated on sinval.vma retirement.
    assert!(!core.fast_cache_has_block(PROG_PA + 20));
    // Re-warm block to prove untagged sinval.vma also invalidates fast cache.
    warm_block(&mut core, &ram, PROG_PA + 20);
    assert!(core.fast_cache_has_block(PROG_PA + 20));

    // Step 2: load hits warm TLB (0 new misses, +1 hit).
    core.state_mut().pc = PROG_PA + 8;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[8], 0xAAAA_1111);
    let stats_after_tagged = core.software_tlb_stats().unwrap();
    assert_eq!(stats_after_tagged.misses, stats_warm.misses);
    assert!(stats_after_tagged.hits > stats_warm.hits);

    // Step 3: sinval.vma with canonical x6 -> invalidates TLB and FastBlockCache!
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert!(!core.fast_cache_has_block(PROG_PA + 20));

    // Step 4: load misses TLB and re-walks PTE.
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[9], 0xAAAA_1111);
    let stats_after_untagged = core.software_tlb_stats().unwrap();
    assert!(stats_after_untagged.misses > stats_after_tagged.misses);

    // Verify reset() preserves svinval & svnapot.
    core.set_svnapot(true);
    core.reset(PROG_PA, RAM_BASE);
    assert!(core.svinval());
    assert!(core.svnapot());
    assert!(core.state().csr.svinval());
    assert!(core.state().csr.svnapot());
}

#[test]
fn software_tlb_svnapot_64k_admit_lookup_invalidate_and_epoch_toggle() {
    let base_ppn = 0x8_0020u64;
    let napot_pte = PageTableEntry::from_raw(
        flags::N
            | ((base_ppn | flags::NAPOT_64K_PPN_LOW) << 10)
            | flags::V
            | flags::R
            | flags::W
            | flags::A
            | flags::D,
    );

    let mut tlb_off = SoftwareTlb::with_epochs(0, 0, 0, 0, false, false);
    assert!(!tlb_off.admit(
        DATA_VA,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        napot_pte,
        16,
        &[],
    ));

    let mut tlb = SoftwareTlb::with_epochs(0, 0, 0, 0, false, true);
    assert!(tlb.admit(
        DATA_VA + 0x3000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        napot_pte,
        16,
        &[],
    ));

    // Any offset within the 64 KiB region hits and translates via base_ppn!
    let hit0 = tlb
        .lookup(
            DATA_VA + 0x0123,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
        )
        .expect("64 KiB NAPOT hit at +0x0123");
    assert_eq!(hit0.ppn, base_ppn);
    assert_eq!(hit0.page_shift, 16);
    assert_eq!(hit0.paddr, (base_ppn << 12) | 0x0123);

    let hit_hi = tlb
        .lookup(
            DATA_VA + 0xF456,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
        )
        .expect("64 KiB NAPOT hit at +0xF456");
    assert_eq!(hit_hi.paddr, (base_ppn << 12) | 0xF456);

    // Address just outside 64 KiB misses.
    assert!(tlb
        .lookup(
            DATA_VA + 0x1_0000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store
        )
        .is_none());

    // Invalidating by any VA inside the 64 KiB window evicts the entire 64 KiB entry.
    tlb.invalidate_va(DATA_VA + 0x7000);
    assert!(tlb
        .lookup(
            DATA_VA + 0x0123,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store
        )
        .is_none());

    // Verify toggling svnapot_enabled=false via sync_epochs invalidates.
    assert!(tlb.admit(
        DATA_VA,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        napot_pte,
        16,
        &[],
    ));
    tlb.sync_epochs(0, 0, 0, 0, false, false);
    assert!(tlb
        .lookup(
            DATA_VA,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store
        )
        .is_none());
}

#[test]
fn sfence_vma_and_sinval_vma_evict_warm_svnapot_64k_entry_without_pte_writes() {
    for use_sinval in [false, true] {
        const L1_PPN: u64 = 0x80011;
        const L0_PPN: u64 = 0x80012;
        let (mut core, ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv39, true, true);
        let napot_ppn = (DATA_PA >> 12) | 0b1000;
        let napot_pte =
            (1u64 << 63) | (napot_ppn << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;

        // Identity 1 GiB superpage for code at RAM_BASE, plus 64 KiB NAPOT at DATA_VA.
        write_pte(
            &ram,
            ROOT_PPN,
            (RAM_BASE >> 30) & 0x1FF,
            ((RAM_BASE >> 12) << 10)
                | flags::R
                | flags::W
                | flags::X
                | flags::A
                | flags::D
                | flags::V,
        );
        write_pte(
            &ram,
            ROOT_PPN,
            (DATA_VA >> 30) & 0x1FF,
            (L1_PPN << 10) | flags::V,
        );
        write_pte(
            &ram,
            L1_PPN,
            (DATA_VA >> 21) & 0x1FF,
            (L0_PPN << 10) | flags::V,
        );
        let base_vpn0 = (DATA_VA >> 12) & 0x1FF;
        for i in 0..16u64 {
            write_pte(&ram, L0_PPN, base_vpn0 + i, napot_pte);
        }
        ram.lock()
            .unwrap()
            .write_dword(DATA_PA - RAM_BASE, 0xABCD_1234_5678_EF01)
            .unwrap();

        // Program:
        //   0x00: ld x5, 0(x6)               # load DATA_VA (warms 64 KiB entry)
        //   0x04: sfence.vma x7, x0  OR  sinval.vma x7, x0   # x7 = DATA_VA + 0x7000 (another subpage)
        let fence_insn = if use_sinval {
            sinval_vma(7, 0)
        } else {
            sfence_vma(7, 0)
        };
        ram.lock()
            .unwrap()
            .write_word(PROG_PA - RAM_BASE, ld(5, 6, 0))
            .unwrap();
        ram.lock()
            .unwrap()
            .write_word(PROG_PA + 4 - RAM_BASE, fence_insn)
            .unwrap();

        core.state_mut()
            .csr
            .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
            .unwrap();
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut()
            .csr
            .set_privilege(PrivilegeMode::Supervisor);
        core.state_mut().regs[6] = DATA_VA;
        core.state_mut().regs[7] = DATA_VA + 0x7000;

        // 1. Warm the 64 KiB NAPOT entry on first load.
        core.state_mut().pc = PROG_PA;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[5], 0xABCD_1234_5678_EF01);
        let stats_warm = core.software_tlb_stats().unwrap();

        // 2. Second load hits TLB (0 new misses).
        core.state_mut().pc = PROG_PA;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let stats_hit = core.software_tlb_stats().unwrap();
        assert_eq!(stats_hit.misses, stats_warm.misses);
        assert!(stats_hit.hits > stats_warm.hits);

        // 3. Execute SFENCE.VMA / SINVAL.VMA targeting another constituent page (DATA_VA + 0x7000)
        //    WITHOUT touching any PTEs in RAM.
        core.state_mut().pc = PROG_PA + 4;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));

        // 4. Reload DATA_VA: must MISS in SoftwareTlb because the 64 KiB entry was evicted!
        core.state_mut().pc = PROG_PA;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let stats_after = core.software_tlb_stats().unwrap();
        assert!(
            stats_after.misses > stats_hit.misses,
            "use_sinval={use_sinval}: expected 64 KiB NAPOT TLB entry to be evicted by fence on constituent subpage"
        );
    }
}

#[test]
fn svnapot_fast_batch_matches_single_step_with_pmp_4k_clipping() {
    // Configure a 64 KiB NAPOT mapping at DATA_VA -> DATA_PA (0x8002_0000..0x8003_0000).
    // Configure PMP entry 0 as R/W/X for [RAM_BASE, DATA_PA + 0x1000) (allows first 4 KiB of NAPOT)
    // and entry 1 as R=0/W=0/X=0 for [DATA_PA + 0x1000, DATA_PA + 0x2000) (denies 2nd 4 KiB page),
    // plus entry 2 allowing [DATA_PA + 0x2000, RAM_BASE + RAM_SIZE).
    let run_mode = |use_fast_batch: bool| -> (u64, u64, StepOutcome) {
        let (mut core, ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv57, false, true);
        core.set_pmp_entries(PmpEntries::Sixteen);

        let napot_ppn = (DATA_PA >> 12) | flags::NAPOT_64K_PPN_LOW;
        let napot_pte = flags::N
            | (napot_ppn << 10)
            | flags::V
            | flags::R
            | flags::W
            | flags::X
            | flags::A
            | flags::D;
        // Sv57 5-level walk: L4 -> L3 -> L2 (PROG_PA 1 GiB leaf at vpn2=2; DATA_VA walks L2 -> L1 -> L0 64 KiB NAPOT).
        let prog_vpn2 = (PROG_PA >> 30) & 0x1ff;
        let prog_leaf = ((PROG_PA >> 30) << 28)
            | flags::V
            | flags::R
            | flags::W
            | flags::X
            | flags::A
            | flags::D;
        write_pte(
            &ram,
            L4_PPN,
            (DATA_VA >> 48) & 0x1ff,
            (L3_PPN << 10) | flags::V,
        );
        write_pte(
            &ram,
            L3_PPN,
            (DATA_VA >> 39) & 0x1ff,
            (ROOT_PPN << 10) | flags::V,
        );
        write_pte(&ram, ROOT_PPN, prog_vpn2, prog_leaf);
        write_pte(
            &ram,
            ROOT_PPN,
            (DATA_VA >> 30) & 0x1ff,
            (MID_PPN << 10) | flags::V,
        );
        write_pte(
            &ram,
            MID_PPN,
            (DATA_VA >> 21) & 0x1ff,
            (LEAF_PPN << 10) | flags::V,
        );
        let vpn0 = (DATA_VA >> 12) & 0x1ff;
        for idx in 0..16u64 {
            write_pte(&ram, LEAF_PPN, vpn0 + idx, napot_pte);
        }

        {
            let mut r = ram.lock().unwrap();
            r.write_dword(DATA_PA - RAM_BASE, 0x1111_2222_3333_4444)
                .unwrap();
            r.write_dword(DATA_PA + 0x1000 - RAM_BASE, 0x9999_8888_7777_6666)
                .unwrap();
            r.write_word(PROG_PA - RAM_BASE, ld(5, 10, 0)).unwrap(); // ld x5, 0(x10) (4K page 0: ok)
            r.write_word(PROG_PA + 4 - RAM_BASE, sd(5, 10, 8)).unwrap(); // sd x5, 8(x10) (4K page 0: ok)
            r.write_word(PROG_PA + 8 - RAM_BASE, ld(6, 11, 0)).unwrap(); // ld x6, 0(x11) (4K page 1: PMP fault!)
        }

        // Program PMP TOR entries (entry 0..2):
        // pmpaddr0 = (DATA_PA + 0x1000) >> 2 (RWX)
        // pmpaddr1 = (DATA_PA + 0x2000) >> 2 (0 permissions -> access fault)
        // pmpaddr2 = (RAM_BASE + RAM_SIZE as u64) >> 2 (RWX)
        core.state_mut()
            .csr
            .write(machine::PMPADDR0, (DATA_PA + 0x1000) >> 2)
            .unwrap();
        core.state_mut()
            .csr
            .write(machine::PMPADDR0 + 1, (DATA_PA + 0x2000) >> 2)
            .unwrap();
        core.state_mut()
            .csr
            .write(machine::PMPADDR0 + 2, (RAM_BASE + RAM_SIZE as u64) >> 2)
            .unwrap();
        let cfg0 = u64::from(pmpcfg::A_TOR | pmpcfg::R | pmpcfg::W | pmpcfg::X);
        let cfg1 = u64::from(pmpcfg::A_TOR); // no R/W/X
        let cfg2 = u64::from(pmpcfg::A_TOR | pmpcfg::R | pmpcfg::W | pmpcfg::X);
        core.state_mut()
            .csr
            .write(machine::PMPCFG0, cfg0 | (cfg1 << 8) | (cfg2 << 16))
            .unwrap();

        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut()
            .csr
            .set_privilege(PrivilegeMode::Supervisor);
        core.state_mut()
            .csr
            .write(supervisor::SATP, (SATP_MODE_SV57 << 60) | L4_PPN)
            .unwrap();
        core.state_mut().regs[10] = DATA_VA;
        core.state_mut().regs[11] = DATA_VA + 0x1000;
        core.state_mut().pc = PROG_PA;

        if use_fast_batch {
            // Warm Load and Store TLB entries for the 64 KiB NAPOT page, then reset PC and run fast batch!
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            core.state_mut().pc = PROG_PA;
            core.state_mut().regs[5] = 0;
            let guard = ram.lock().unwrap();
            let batch_out = guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
                let out = core.run_fast_batch_on_ram(
                    FastRamSlice {
                        bytes: slice,
                        base: RAM_BASE,
                        write_gen,
                        tohost_offset: None,
                        track_writes,
                    },
                    10,
                    |off, len| rec.record(off, len),
                );
                (out, out.wrote_ram)
            });
            drop(guard);
            assert_eq!(
                batch_out.executed, 2,
                "fast batch must retire first 2 ops and bail on PMP-denied 2nd 4K page"
            );
            let fault_out = core.step_outcome();
            let written = ram
                .lock()
                .unwrap()
                .read_dword(DATA_PA + 8 - RAM_BASE)
                .unwrap();
            (core.state().regs[5], written, fault_out)
        } else {
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            let fault_out = core.step_outcome();
            let written = ram
                .lock()
                .unwrap()
                .read_dword(DATA_PA + 8 - RAM_BASE)
                .unwrap();
            (core.state().regs[5], written, fault_out)
        }
    };

    let (ss_x5, ss_written, ss_fault) = run_mode(false);
    let (fb_x5, fb_written, fb_fault) = run_mode(true);
    assert_eq!(ss_x5, 0x1111_2222_3333_4444);
    assert_eq!(fb_x5, ss_x5);
    assert_eq!(ss_written, 0x1111_2222_3333_4444);
    assert_eq!(fb_written, ss_written);
    assert!(matches!(
        ss_fault,
        StepOutcome::TrapEntered(TrapEntered {
            cause: Trap::Exception(ExceptionCause::LoadAccessFault),
            mtval,
            ..
        }) if mtval == DATA_VA + 0x1000
    ));
    assert_eq!(fb_fault, ss_fault);
}
