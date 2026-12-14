use super::*;
use crate::core::fast::FastRamSlice;
use crate::csr::{
    envcfg, machine, mstatus, supervisor, SATP_MODE_SV39, SATP_MODE_SV48, SATP_MODE_SV57,
};
use crate::ext::CompositionRoute;
use crate::isa::{IsaProfile, MaxPagingMode};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::flags;
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x20_0000;
const PROG_PA: u64 = 0x8000_1000;
const ROOT_PPN: u64 = 0x80010;
const MID_PPN: u64 = 0x80011;
const LEAF_PPN: u64 = 0x80012;
const DATA_PA: u64 = 0x8002_0000;
const DATA_VA: u64 = 0x0000_0000_2000_0000;

fn nop() -> u32 {
    0x0000_0013
}

fn csrw(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (1 << 12) | 0x73
}

fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sfence_vma(rs1: u8, rs2: u8) -> u32 {
    (0b0001001 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

fn setup_core(
    isa: IsaProfile,
    max_paging: MaxPagingMode,
    pointer_masking: bool,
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
        .with_pointer_masking(pointer_masking);
    core.reset(PROG_PA, RAM_BASE);
    core.set_ram_window(RAM_BASE, RAM_SIZE);
    let gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(gen, RAM_BASE, RAM_SIZE);
    core.attach_native_ram_handle(ram.clone());
    core.compose_isa_with_paging(isa, max_paging, Vec::new(), CompositionRoute::Bounded)
        .expect("compose isa");
    core.set_pointer_masking(pointer_masking);
    (core, ram)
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
            let wrote = out.wrote_ram;
            (out, wrote)
        })
    };
    assert_eq!(out.executed, 1);
    assert!(core.fast_cache_has_block(pc));
    core.state_mut().pc = saved_pc;
}

#[test]
fn effective_data_privilege_and_mask_data_address_match_spec() {
    let (mut core, _ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv57, true);
    let state = core.state_mut();
    state.privilege = PrivilegeMode::Machine;
    state.csr.set_privilege(PrivilegeMode::Machine);
    state
        .csr
        .write(machine::MENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    state
        .csr
        .write(supervisor::SENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();

    // Machine without MPRV has PMLEN=0 regardless of menvcfg.PMM / senvcfg.PMM.
    assert_eq!(state.effective_data_privilege(), PrivilegeMode::Machine);
    assert_eq!(
        state.mask_data_address(0xAA00_0000_8000_1234),
        0xAA00_0000_8000_1234
    );

    // Machine with MPRV=1, MPP=Supervisor -> PMLEN=7, Bare zero-extends top 7 bits.
    let mstatus_s = mstatus::MPRV | ((PrivilegeMode::Supervisor as u64) << mstatus::MPP_SHIFT);
    state.csr.write(machine::MSTATUS, mstatus_s).unwrap();
    assert_eq!(state.effective_data_privilege(), PrivilegeMode::Supervisor);
    assert_eq!(
        state.mask_data_address(0xFF80_0000_8000_1234),
        0x0180_0000_8000_1234
    );

    // Paged (Sv39 / Sv48) sign-extends bit 56.
    state
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
        .unwrap();
    assert_eq!(
        state.mask_data_address(0x7E00_0000_8000_1234),
        0x0000_0000_8000_1234
    );
    state
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV48 << 60) | ROOT_PPN)
        .unwrap();
    assert_eq!(
        state.mask_data_address(0x0100_0000_8000_1234),
        0xFF00_0000_8000_1234
    );

    // Machine with MPRV=1, MPP=User -> PMLEN=16.
    let mstatus_u = (state.csr.read(machine::MSTATUS).unwrap() & !mstatus::MPP) | mstatus::MPRV;
    state.csr.write(machine::MSTATUS, mstatus_u).unwrap();
    assert_eq!(state.effective_data_privilege(), PrivilegeMode::User);
    state
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV57 << 60) | ROOT_PPN)
        .unwrap();
    assert_eq!(
        state.mask_data_address(0x1234_8000_8000_5678),
        0xFFFF_8000_8000_5678
    );

    // Bare with MPRV=1, MPP=User zero-extends top 16 bits.
    state.csr.write(supervisor::SATP, 0).unwrap();
    assert_eq!(
        state.mask_data_address(0xBEEF_8000_8000_5678),
        0x0000_8000_8000_5678
    );
}

#[test]
fn set_pointer_masking_false_clears_pmm_bumps_epoch_and_invalidates_caches() {
    let (mut core, ram) = setup_core(IsaProfile::Rva23U64, MaxPagingMode::Sv57, true);
    assert!(core.pointer_masking());
    {
        let mut r = ram.lock().unwrap();
        r.write_word(PROG_PA - RAM_BASE, ld(7, 5, 0)).unwrap();
        r.write_word(PROG_PA + 4 - RAM_BASE, nop()).unwrap();
        // Install identity Sv39 1G superpage so TLB admits an entry on ld.
        r.write_dword(
            ROOT_PPN * 4096 + 2 * 8 - RAM_BASE,
            (0x80000 << 10) | flags::R | flags::W | flags::X | flags::A | flags::D | flags::V,
        )
        .unwrap();
        r.write_dword(DATA_PA - RAM_BASE, 0x1234_5678).unwrap();
    }
    warm_block(&mut core, &ram, PROG_PA + 4);
    assert!(core.fast_cache_has_block(PROG_PA + 4));

    {
        let state = core.state_mut();
        state.privilege = PrivilegeMode::Supervisor;
        state.csr.set_privilege(PrivilegeMode::Supervisor);
        state
            .csr
            .write_as_machine(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
            .unwrap();
        state
            .csr
            .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
            .unwrap();
        state
            .csr
            .write_as_machine(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
            .unwrap();
        state.regs[5] = DATA_PA;
        state.pc = PROG_PA;
    }
    core.step().unwrap();
    assert_eq!(core.state().regs[7], 0x1234_5678);

    let stats_before = core.software_tlb_stats().unwrap();
    assert!(stats_before.admissions > 0);
    let epoch_before = core.state().csr.translation_epoch();

    // Disable pointer masking capability dynamically: clears PMM, bumps epoch, flushes TLB + fast_cache.
    core.set_pointer_masking(false);
    assert!(!core.pointer_masking());
    assert!(!core.state().csr.pointer_masking());
    assert_eq!(
        core.state().csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        core.state()
            .csr
            .read_as_machine(supervisor::SENVCFG)
            .unwrap()
            & envcfg::PMM,
        0
    );
    assert!(core.state().csr.translation_epoch() > epoch_before);
    assert!(!core.fast_cache_has_block(PROG_PA + 4));
    assert!(core.software_tlb_stats().unwrap().invalidations > stats_before.invalidations);
}

#[test]
fn csrw_pmm_invalidates_fast_cache_and_tlb_while_reserved_retains() {
    let (mut core, ram) = setup_core(IsaProfile::Rva23Scalar, MaxPagingMode::Sv39, true);
    {
        let mut r = ram.lock().unwrap();
        r.write_word(PROG_PA - RAM_BASE, csrw(machine::MENVCFG, 5))
            .unwrap();
        r.write_word(PROG_PA + 4 - RAM_BASE, csrw(supervisor::SENVCFG, 6))
            .unwrap();
        r.write_word(PROG_PA + 8 - RAM_BASE, nop()).unwrap();
    }

    // Populate fast cache, then execute csrw menvcfg with PMM=2 -> invalidates fast_cache.
    warm_block(&mut core, &ram, PROG_PA + 8);
    assert!(core.fast_cache_has_block(PROG_PA + 8));
    core.state_mut().regs[5] = 2u64 << envcfg::PMM_SHIFT;
    core.state_mut().pc = PROG_PA;
    core.step().unwrap();
    assert!(!core.fast_cache_has_block(PROG_PA + 8));

    // Reserved PMM=1 write retains prior PMM=2 and does NOT spuriously flush fast_cache.
    warm_block(&mut core, &ram, PROG_PA + 8);
    assert!(core.fast_cache_has_block(PROG_PA + 8));
    core.state_mut().regs[5] = 1u64 << envcfg::PMM_SHIFT;
    core.state_mut().pc = PROG_PA;
    core.step().unwrap();
    assert_eq!(
        core.state().csr.read(machine::MENVCFG).unwrap() & envcfg::PMM,
        2u64 << envcfg::PMM_SHIFT
    );
    assert!(core.fast_cache_has_block(PROG_PA + 8));

    // csrw senvcfg with PMM=3 changes PMM and flushes fast_cache.
    core.state_mut().regs[6] = 3u64 << envcfg::PMM_SHIFT;
    core.state_mut().pc = PROG_PA + 4;
    core.step().unwrap();
    assert!(!core.fast_cache_has_block(PROG_PA + 8));
}

#[test]
fn sfence_vma_rs1_is_not_pointer_masked() {
    let (mut core, ram) = setup_core(IsaProfile::Rva23U64, MaxPagingMode::Sv39, true);
    {
        let mut r = ram.lock().unwrap();
        // Map PROG_PA (1G superpage) + DATA_VA (4K page).
        r.write_dword(
            ROOT_PPN * 4096 + 2 * 8 - RAM_BASE,
            (0x80000 << 10) | flags::R | flags::W | flags::X | flags::A | flags::D | flags::V,
        )
        .unwrap();
        r.write_dword(
            ROOT_PPN * 4096 + ((DATA_VA >> 30) & 0x1ff) * 8 - RAM_BASE,
            (MID_PPN << 10) | flags::V,
        )
        .unwrap();
        r.write_dword(
            MID_PPN * 4096 + ((DATA_VA >> 21) & 0x1ff) * 8 - RAM_BASE,
            (LEAF_PPN << 10) | flags::V,
        )
        .unwrap();
        r.write_dword(
            LEAF_PPN * 4096 + ((DATA_VA >> 12) & 0x1ff) * 8 - RAM_BASE,
            ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V,
        )
        .unwrap();
        r.write_dword(DATA_PA - RAM_BASE, 0xCAFE_BABE_DEAD_BEEF)
            .unwrap();
        r.write_word(PROG_PA - RAM_BASE, ld(7, 5, 0)).unwrap();
        r.write_word(PROG_PA + 4 - RAM_BASE, sfence_vma(6, 0))
            .unwrap();
    }

    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut()
        .csr
        .write_as_machine(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
        .unwrap();

    // Load through tagged VA so DATA_VA's canonical page enters the TLB.
    core.state_mut().regs[5] = 0xAA00_0000_0000_0000 | DATA_VA;
    core.state_mut().pc = PROG_PA;
    core.step().unwrap();
    assert_eq!(core.state().regs[7], 0xCAFE_BABE_DEAD_BEEF);

    let stats_warm = core.software_tlb_stats().unwrap();

    // Execute SFENCE.VMA with tagged rs1: must NOT mask rs1, so canonical DATA_VA TLB entry stays warm!
    core.state_mut().regs[6] = 0xAA00_0000_0000_0000 | DATA_VA;
    core.state_mut().pc = PROG_PA + 4;
    core.step().unwrap();

    core.state_mut().regs[7] = 0;
    core.state_mut().pc = PROG_PA;
    let outcome = core.step_transition(false).outcome;
    assert!(matches!(outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[7], 0xCAFE_BABE_DEAD_BEEF);
    let stats_after_tagged_sfence = core.software_tlb_stats().unwrap();
    assert_eq!(stats_after_tagged_sfence.misses, stats_warm.misses);
    assert!(stats_after_tagged_sfence.hits > stats_warm.hits);

    // Now execute SFENCE.VMA with untagged canonical rs1 = DATA_VA -> invalidates DATA_VA entry so load misses!
    core.state_mut().regs[6] = DATA_VA;
    core.state_mut().pc = PROG_PA + 4;
    core.step().unwrap();
    core.state_mut().regs[7] = 0;
    core.state_mut().pc = PROG_PA;
    let outcome = core.step_transition(false).outcome;
    assert!(matches!(outcome, StepOutcome::InstructionRetired(_)));
    assert_eq!(core.state().regs[7], 0xCAFE_BABE_DEAD_BEEF);
    let stats_after_untagged_sfence = core.software_tlb_stats().unwrap();
    assert!(stats_after_untagged_sfence.misses > stats_after_tagged_sfence.misses);
}

#[test]
fn core_reset_clears_pmm_while_preserving_capability() {
    let (mut core, _ram) = setup_core(IsaProfile::Rva23U64, MaxPagingMode::Sv57, true);
    core.state_mut()
        .csr
        .write(machine::MENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::SENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    core.reset(PROG_PA, RAM_BASE);
    assert!(core.pointer_masking());
    assert!(core.state().csr.pointer_masking());
    assert_eq!(
        core.state().csr.read(machine::MENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        core.state().csr.read(supervisor::SENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        core.state()
            .csr
            .effective_data_pmlen(PrivilegeMode::Supervisor),
        0
    );
    assert_eq!(
        core.state().csr.effective_data_pmlen(PrivilegeMode::User),
        0
    );
}

#[test]
fn mxr_disables_pointer_masking_in_bare_and_paged_modes() {
    let (mut core, ram) = setup_core(IsaProfile::Rva23U64, MaxPagingMode::Sv39, true);
    ram.lock()
        .unwrap()
        .write_dword(DATA_PA - RAM_BASE, 0x1122_3344_5566_7788)
        .unwrap();
    // Program: 0x00: ld x7, 0(x6)
    let ld_x7_x6 = (6u32 << 15) | (0b011 << 12) | (7u32 << 7) | 0x03;
    ram.lock()
        .unwrap()
        .write_word(PROG_PA - RAM_BASE, ld_x7_x6)
        .unwrap();

    // Configure S-mode PMLEN=7, U-mode PMLEN=16.
    core.state_mut()
        .csr
        .write(machine::MENVCFG, 2u64 << envcfg::PMM_SHIFT)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::SENVCFG, 3u64 << envcfg::PMM_SHIFT)
        .unwrap();

    // Without MXR: effective_data_pmlen is 7 (S) / 16 (U), and Bare tagged RAM load succeeds.
    assert_eq!(
        core.state()
            .csr
            .effective_data_pmlen(PrivilegeMode::Supervisor),
        7
    );
    assert_eq!(
        core.state().csr.effective_data_pmlen(PrivilegeMode::User),
        16
    );
    let tagged_bare = 0xFA00_0000_0000_0000 | DATA_PA;
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MPRV | (1 << 11)) // MPRV=1, MPP=S, MXR=0
        .unwrap();
    core.state_mut().regs[6] = tagged_bare;
    core.state_mut().regs[7] = 0;
    core.state_mut().pc = PROG_PA;
    assert!(matches!(
        core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[7], 0x1122_3344_5566_7788);

    // With MXR=1: effective_data_pmlen is 0 even in Bare mode; tagged RAM load MUST fault
    // with the original untagged address in mtval (Pointer Masking Spec §17.1.2.6).
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MXR | mstatus::MPRV | (1 << 11))
        .unwrap();
    assert_eq!(
        core.state()
            .csr
            .effective_data_pmlen(PrivilegeMode::Supervisor),
        0
    );
    assert_eq!(
        core.state().csr.effective_data_pmlen(PrivilegeMode::User),
        0
    );
    core.state_mut().regs[6] = tagged_bare;
    core.state_mut().regs[7] = 0;
    core.state_mut().pc = PROG_PA;
    let outcome = core.step_transition(false).outcome;
    assert!(
        matches!(
            outcome,
            StepOutcome::TrapEntered(ref t)
                if t.cause == Trap::Exception(ExceptionCause::LoadAccessFault)
                    && t.mtval == tagged_bare
        ),
        "expected LoadAccessFault with untagged mtval under MXR=1 Bare, got {outcome:?}"
    );

    // Paged Sv39 with MXR=1: tagged non-canonical VA MUST raise LoadPageFault with untagged mtval.
    let root_pt = ROOT_PPN * 0x1000;
    let pte_1g =
        ((RAM_BASE >> 12) << 10) | flags::R | flags::W | flags::X | flags::A | flags::D | flags::V;
    ram.lock()
        .unwrap()
        .write_dword(root_pt + ((RAM_BASE >> 30) & 0x1FF) * 8 - RAM_BASE, pte_1g)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
        .unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MXR | mstatus::MPRV | (1 << 11))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut().regs[6] = tagged_bare;
    core.state_mut().pc = PROG_PA;
    let paged_outcome = core.step_transition(false).outcome;
    assert!(
        matches!(
            paged_outcome,
            StepOutcome::TrapEntered(ref t)
                if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
                    && t.mtval == tagged_bare
        ),
        "expected LoadPageFault with untagged mtval under MXR=1 Sv39, got {paged_outcome:?}"
    );
}
