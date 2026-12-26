//! Unit tests for Milestone 4 Phase B (two-stage G-stage translation, guest
//! page faults, `hfence.*`/`hinval.*`/`hlv.*`/`hsv.*`, and `SoftwareTlb`
//! VMID/`V` isolation).

use super::*;
use crate::csr::{hypervisor, machine, mstatus, supervisor, virtualization};
use crate::ext::CompositionRoute;
use crate::isa::{IsaProfile, MaxPagingMode};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x10_0000; // 1 MiB

// PTE flag shorthands for readable test setup.
const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;
const PTE_NAPOT: u64 = 1 << 63;

fn new_h_core_with_ram(isa: IsaProfile, ram_size: usize) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    let write_gen = mem.lock().unwrap().write_generation_counter();
    let backend = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), 0, ram_size),
    )));
    let mut core =
        RiscvCore::new_with_physical_ports(mem.clone(), mem.clone(), backend.clone(), backend);
    core.compose_isa(isa, Vec::new(), CompositionRoute::Bounded)
        .unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_svinval(true).unwrap();
    core.set_svnapot(true);
    core.set_pointer_masking(true);
    core.set_pmp_entries(crate::isa::PmpEntries::Sixteen);
    core.enable_native_ram_tlb(write_gen, BASE, ram_size);
    core.set_ram_window(BASE, ram_size);
    core.reset(BASE, BASE);
    core.write_csr_as_machine(machine::PMPADDR0, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(machine::PMPCFG0, 0x1F).unwrap();
    core.write_csr_as_machine(machine::MTVEC, BASE + 0x1000)
        .unwrap();
    (core, mem)
}

fn pte_leaf(pa: u64, perm: u64) -> u64 {
    ((pa >> 12) << 10) | perm | PTE_V
}

fn pte_branch(pa: u64) -> u64 {
    ((pa >> 12) << 10) | PTE_V
}

fn hgatp_val(mode: u64, vmid: u64, root_pa: u64) -> u64 {
    (mode << 60) | ((vmid & 0x3FFF) << 44) | ((root_pa >> 12) & ((1 << 44) - 1))
}

fn satp_val(mode: u64, root_pa: u64) -> u64 {
    (mode << 60) | ((root_pa >> 12) & ((1 << 44) - 1))
}

fn write_pte(mem: &Arc<Mutex<SimpleMemory>>, pa: u64, val: u64) {
    mem.lock().unwrap().write_dword(pa - BASE, val).unwrap();
}

fn read_pte(mem: &Arc<Mutex<SimpleMemory>>, pa: u64) -> u64 {
    mem.lock().unwrap().read_dword(pa - BASE).unwrap()
}

fn write_insn(mem: &Arc<Mutex<SimpleMemory>>, pa: u64, insn: u32) {
    mem.lock().unwrap().write_word(pa - BASE, insn).unwrap();
}

#[test]
fn svadu_stage_controls_and_implicit_gstage_fault() {
    use crate::csr::envcfg::ADUE;
    use translation::{AccessKind, DeferredTranslationError};

    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23S64, RAM_SIZE);
    core.set_svadu(true);
    let g_root = BASE + 0x4000;
    let vs_root = BASE + 0x8000;
    let g_leaf = g_root + 16; // 1 GiB identity leaf for GPA 0x8000_0000.
    let g_pte = pte_leaf(BASE, PTE_R | PTE_W | PTE_U);
    let vs_pte = pte_leaf(BASE, PTE_R | PTE_W); // VA 0 points to BASE.
    write_pte(&mem, g_leaf, g_pte);
    write_pte(&mem, vs_root, vs_pte);
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 0, g_root))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();

    // VS Bare: A=0 faults on the explicit G-stage load.
    assert!(matches!(
        core.translate_address_deferred(BASE, 8, AccessKind::Load),
        Err(DeferredTranslationError::Trap(ExceptionCause::LoadGuestPageFault, BASE, extra))
            if extra.tval2 == BASE >> 2 && extra.tinst == 0
    ));
    core.write_csr_as_machine(virtualization::VSATP, satp_val(8, vs_root))
        .unwrap();
    // With VS paging, the same G-stage PTE now faults on the implicit VS PTE read.
    assert!(matches!(
        core.translate_address_deferred(0, 8, AccessKind::Store),
        Err(DeferredTranslationError::Trap(ExceptionCause::StoreGuestPageFault, 0, extra))
            if extra.tval2 == vs_root >> 2 && extra.tinst == 0x3000
    ));
    assert_eq!(read_pte(&mem, g_leaf), g_pte);
    assert_eq!(read_pte(&mem, vs_root), vs_pte);

    core.write_csr_as_machine(machine::MENVCFG, ADUE).unwrap();
    // G-stage updates A; VS-stage still faults, without changing its own PTE.
    assert!(matches!(
        core.translate_address_deferred(0, 8, AccessKind::Load),
        Err(DeferredTranslationError::Trap(
            ExceptionCause::LoadPageFault,
            0,
            _
        ))
    ));
    assert_eq!(read_pte(&mem, g_leaf), g_pte | PTE_A);
    assert_eq!(read_pte(&mem, vs_root), vs_pte);

    core.write_csr_as_machine(hypervisor::HENVCFG, ADUE)
        .unwrap();
    assert!(matches!(
        core.translate_address_deferred(0, 8, AccessKind::Store),
        Ok(BASE)
    ));
    assert_eq!(read_pte(&mem, vs_root), vs_pte | PTE_A | PTE_D);
    assert_eq!(read_pte(&mem, g_leaf), g_pte | PTE_A | PTE_D);
}

#[test]
fn hgatp_warl_enforces_mode_max_paging_and_16k_alignment_even_in_bare() {
    let (mut core, _mem) = new_h_core_with_ram(IsaProfile::Rv64ima, RAM_SIZE);
    core.set_max_paging_mode(MaxPagingMode::Sv39).unwrap();

    // Even when MODE == Bare (0), PPN[1:0] are forced to 0 (matching Sail 0.17.1).
    core.write_csr_as_machine(hypervisor::HGATP, (0x123 << 44) | 0x8_0003)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap(),
        (0x123 << 44) | 0x8_0000
    );

    // Unsupported Sv48x4 (9) under Sv39 keeps previous MODE (0) while updating VMID + aligned PPN.
    core.write_csr_as_machine(hypervisor::HGATP, (9u64 << 60) | (0x45 << 44) | 0x8_0017)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap(),
        (0x45 << 44) | 0x8_0014
    );

    // Sv39x4 (8) accepted, Sv48x4 accepted after raising max_paging_mode to Sv48,
    // Sv57x4 (10) rejected until Sv57.
    core.write_csr_as_machine(hypervisor::HGATP, (8u64 << 60) | 0x8_0004)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap() >> 60,
        8
    );
    core.set_max_paging_mode(MaxPagingMode::Sv48).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, (9u64 << 60) | 0x8_0004)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap() >> 60,
        9
    );
    core.write_csr_as_machine(hypervisor::HGATP, (10u64 << 60) | 0x8_0004)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap() >> 60,
        9
    );
    core.set_max_paging_mode(MaxPagingMode::Sv57).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, (10u64 << 60) | 0x8_0004)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HGATP).unwrap() >> 60,
        10
    );
}

#[test]
fn gstage_sv39x4_sv48x4_sv57x4_zero_extension_and_11bit_root_vpn() {
    for (max_mode, hgatp_mode, levels, gpa_bits) in [
        (MaxPagingMode::Sv39, 8u64, 3usize, 41u32),
        (MaxPagingMode::Sv48, 9u64, 4usize, 50u32),
        (MaxPagingMode::Sv57, 10u64, 5usize, 59u32),
    ] {
        let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rv64imac, RAM_SIZE);
        core.set_max_paging_mode(max_mode).unwrap();

        let root_g = BASE + 0x1_0000; // 16 KiB aligned
        let mut pt_pa = BASE + 0x1_4000;
        let data_pa = BASE + 0x2_0000;
        mem.lock()
            .unwrap()
            .write_dword(data_pa - BASE, 0x1122_3344_5566_7788)
            .unwrap();

        // Construct high-GPA translation where GPA has bit (gpa_bits - 1) set so root VPN[top] has bit 9..10 active (11-bit root!).
        let valid_gpa = 1u64 << (gpa_bits - 1);
        let invalid_gpa = (1u64 << gpa_bits) | (BASE & 0xFFF);

        let mut table = root_g;
        for lvl in (0..levels).rev() {
            let shift = 12 + 9 * lvl;
            let mask = if lvl == levels - 1 { 0x7FF } else { 0x1FF };
            let idx = (valid_gpa >> shift) & mask;
            if lvl == 0 {
                write_pte(
                    &mem,
                    table + idx * 8,
                    pte_leaf(data_pa, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
                );
            } else {
                write_pte(&mem, table + idx * 8, pte_branch(pt_pa));
                table = pt_pa;
                pt_pa += 0x1000;
            }
        }

        // G-stage only: vsatp = Bare, hgatp = Sv*x4; use MPRV=1, MPV=1, MPP=S (SUM ignored in G-stage, U=1 leaf).
        core.write_csr_as_machine(virtualization::VSATP, 0).unwrap();
        core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(hgatp_mode, 1, root_g))
            .unwrap();
        core.write_csr_as_machine(
            machine::MSTATUS,
            mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
        )
        .unwrap();

        // 0x0: ld x5, 0(x6)
        write_insn(&mem, BASE, 0x0003_3283);
        core.state_mut().regs[6] = valid_gpa;
        core.state_mut().pc = BASE;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[5], 0x1122_3344_5566_7788);

        // Non-zero upper bits above GPA width (e.g. bit `gpa_bits`, or sign-extended high bits!) -> LoadGuestPageFault (21)
        let bad_cases: &[u64] = if max_mode == MaxPagingMode::Sv57 {
            &[invalid_gpa, valid_gpa | (1u64 << 59)]
        } else {
            &[invalid_gpa, valid_gpa | (0xFFFFu64 << 48)]
        };
        for &bad in bad_cases {
            core.write_csr_as_machine(
                machine::MSTATUS,
                mstatus::MPRV | mstatus::MPV | (1 << mstatus::MPP_SHIFT),
            )
            .unwrap();
            core.state_mut().privilege = PrivilegeMode::Machine;
            core.state_mut().virtualized = false;
            core.state_mut().sync_csr_mode();
            core.state_mut().regs[6] = bad;
            core.state_mut().pc = BASE;
            let out = core.step_outcome();
            assert!(matches!(out, StepOutcome::TrapEntered(_)));
            assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
            assert_eq!(core.read_csr_as_machine(machine::MTVAL2).unwrap(), bad >> 2);
            assert_ne!(
                core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
                0
            );
        }
    }
}

#[test]
fn two_stage_fault_diagnostics_svpbmt_mxr_sum_svnapot_and_ad_updates() {
    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23Scalar, RAM_SIZE);
    // VS root at GPA 0x2000_0000 (mapped -> HPA BASE+0x20000), guest code at VA 0x1000 -> GPA 0x2000_2000 -> HPA BASE
    // Guest data at VA 0x4000 (unmapped/bad) & VA 0x6000 -> GPA 0x2000_6000 -> HPA BASE+0x30000
    // G-stage root at BASE + 0x1_0000 (16 KiB)
    let g_root = BASE + 0x1_0000;
    let g_l1 = BASE + 0x1_4000;
    let g_l0 = BASE + 0x1_5000;
    let vs_root_hpa = BASE + 0x2_0000;
    let vs_l1_hpa = BASE + 0x2_1000;
    let vs_l0_hpa = BASE + 0x2_2000;
    let data_hpa = BASE + 0x3_0000;
    let napot_hpa = BASE + 0x4_0000; // 64 KiB aligned

    // G-stage maps GPA 0x2000_0000.. (2 MiB / 4 KiB entries):
    // vpn2 of 0x2000_0000 = 0, vpn1 = 256 (0x100), vpn0 = 0..
    write_pte(&mem, g_root, pte_branch(g_l1));
    write_pte(&mem, g_l1 + 256 * 8, pte_branch(g_l0));
    // GPA 0x2000_0000 -> vs_root_hpa (R|W|U|A|D)
    write_pte(
        &mem,
        g_l0,
        pte_leaf(vs_root_hpa, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
    );
    // GPA 0x2000_1000 -> vs_l1_hpa (R|W|U|A|D)
    write_pte(
        &mem,
        g_l0 + 8,
        pte_leaf(vs_l1_hpa, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
    );
    // GPA 0x2000_2000 -> vs_l0_hpa (R|W|U|A, D=0! Tests G-stage D update when VS leaf updates A!)
    write_pte(
        &mem,
        g_l0 + 2 * 8,
        pte_leaf(vs_l0_hpa, PTE_R | PTE_W | PTE_U | PTE_A),
    );
    // GPA 0x2000_3000 -> BASE (guest code page: R|X|U|A|D)
    write_pte(
        &mem,
        g_l0 + 3 * 8,
        pte_leaf(BASE, PTE_R | PTE_X | PTE_U | PTE_A | PTE_D),
    );
    // GPA 0x2000_4000 -> UNMAPPED (valid=0 -> GPF!)
    // GPA 0x2000_5000 -> PTE without U=1 (SUM must be ignored in G-stage -> GPF!)
    write_pte(
        &mem,
        g_l0 + 5 * 8,
        pte_leaf(data_hpa, PTE_R | PTE_W | PTE_A | PTE_D),
    );
    // GPA 0x2000_6000 -> execute-only page with PBMT=2 (IO) at G-stage; tests menvcfg.PBMTE & mstatus.MXR vs vsstatus.MXR
    write_pte(
        &mem,
        g_l0 + 6 * 8,
        pte_leaf(data_hpa, PTE_X | PTE_U | PTE_A | PTE_D | (2 << 61)),
    );
    // GPA 0x2000_7000 -> unmapped (used for VS PTE read GPF at vs_l1_gpa)
    // GPA 0x2000_8000 -> read-only at G-stage (R=1,W=0,U=1,A=1,D=1), used for VS PTE A-bit write GPF (tinst=0x3020)
    write_pte(
        &mem,
        g_l0 + 8 * 8,
        pte_leaf(BASE + 0x2_3000, PTE_R | PTE_U | PTE_A | PTE_D),
    );
    // Superpage 2 MiB at GPA 0x2020_0000 (vpn1=257), NAPOT 64 KiB at GPA 0x2001_0000.. (vpn0=16..31)
    let misaligned_g_super =
        pte_leaf(BASE + 0x4_0000, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D) | (1 << 10);
    write_pte(&mem, g_l1 + 257 * 8, misaligned_g_super);
    // NAPOT 64 KiB leaf at vpn0=16..31 pointing to napot_hpa
    for idx in 16..32u64 {
        write_pte(
            &mem,
            g_l0 + idx * 8,
            ((napot_hpa >> 12) << 10)
                | (8 << 10)
                | PTE_NAPOT
                | PTE_R
                | PTE_W
                | PTE_U
                | PTE_A
                | PTE_D
                | PTE_V,
        );
    }

    // VS-stage (Sv39): VA 0x0000..0xFFFF -> vpn2=0, vpn1=0, vpn0=1..
    write_pte(&mem, vs_root_hpa, pte_branch(0x2000_1000));
    write_pte(&mem, vs_l1_hpa, pte_branch(0x2000_2000));
    // VA 0x1000 (vpn0=1): guest code -> GPA 0x2000_3000
    write_pte(
        &mem,
        vs_l0_hpa + 8,
        pte_leaf(0x2000_3000, PTE_R | PTE_X | PTE_A | PTE_D),
    );
    // VA 0x2000 (vpn0=2): invalid VS leaf -> LoadPageFault (13), tval2=0, tinst=0
    // VA 0x3000 (vpn0=3): maps to unmapped GPA 0x2000_4000 -> LoadGuestPageFault (21), tval2=0x2000_4000>>2, tinst=0
    write_pte(
        &mem,
        vs_l0_hpa + 3 * 8,
        pte_leaf(0x2000_4000, PTE_R | PTE_W | PTE_A | PTE_D),
    );
    // VA 0x4000 (vpn0=4): maps to G-stage U=0 GPA 0x2000_5000 -> LoadGuestPageFault even when SUM=1!
    write_pte(
        &mem,
        vs_l0_hpa + 4 * 8,
        pte_leaf(0x2000_5000, PTE_R | PTE_W | PTE_A | PTE_D),
    );
    // VA 0x5000 (vpn0=5): maps to G-stage X-only + PBMT=2 GPA 0x2000_6000 -> LoadPage/GPF checks
    write_pte(
        &mem,
        vs_l0_hpa + 5 * 8,
        pte_leaf(0x2000_6000, PTE_R | PTE_A | PTE_D),
    );
    // VA 0x6000 (vpn0=6): valid VS leaf with A=0! And vs_l0 sits in G-stage D=0 page (g_l0[2]), so loading 0x6000 sets BOTH VS A=1 AND G-stage D=1!
    write_pte(
        &mem,
        vs_l0_hpa + 6 * 8,
        pte_leaf(0x2001_5000, PTE_R | PTE_W),
    ); // G-stage NAPOT GPA 0x2001_5000, A=0 in VS
       // VA 0x20_0000 (vpn1=1) in vs_l1_hpa: points to unmapped GPA 0x2000_7000 for VS PTE walk read GPF (tinst = 0x3000)
    write_pte(&mem, vs_l1_hpa + 8, pte_branch(0x2000_7000));
    // VA 0x40_0000 (vpn1=2) in vs_l1_hpa: points to read-only G-stage GPA 0x2000_8000 whose VS leaf has A=0 -> VS PTE write GPF (tinst = 0x3020)!
    write_pte(&mem, vs_l1_hpa + 2 * 8, pte_branch(0x2000_8000));
    write_pte(&mem, BASE + 0x2_3000, pte_leaf(0x2001_5000, PTE_R | PTE_W));
    // VA 0x60_0000 (vpn1=3) in vs_l1_hpa: maps to misaligned G-stage superpage GPA 0x2020_0000
    write_pte(
        &mem,
        vs_l1_hpa + 3 * 8,
        pte_leaf(0x2020_0000, PTE_R | PTE_W | PTE_A | PTE_D),
    );

    // Guest instructions at BASE (VA 0x1000):
    // 0x1000: ld x5, 0(x6)
    write_insn(&mem, BASE, 0x0003_3283);
    mem.lock()
        .unwrap()
        .write_dword(data_hpa - BASE, 0xAAAA_BBBB_CCCC_DDDD)
        .unwrap();
    mem.lock()
        .unwrap()
        .write_dword(napot_hpa + 0x5000 - BASE, 0x1234_5678_9ABC_DEF0)
        .unwrap();

    // Configure delegated traps to HS or M-mode
    core.write_csr_as_machine(machine::MENVCFG, crate::csr::envcfg::PBMTE)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, 0).unwrap(); // henvcfg.PBMTE=0! G-stage still uses menvcfg.PBMTE!
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 2, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, satp_val(8, 0x2000_0000))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SUM | mstatus::MXR)
        .unwrap();

    let run_vs_load = |core: &mut RiscvCore, va: u64| -> StepOutcome {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = true;
        core.state_mut().sync_csr_mode();
        core.state_mut().pc = 0x1000;
        core.state_mut().regs[6] = va;
        core.step_outcome()
    };

    // 1. VS-stage PF (VA 0x2000): cause 13, mtval=0x2000, mtval2=0, mtinst=0, GVA=1
    assert!(matches!(
        run_vs_load(&mut core, 0x2000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x2000);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL2).unwrap(), 0);
    assert_eq!(core.read_csr_as_machine(machine::MTINST).unwrap(), 0);
    assert_ne!(
        core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
        0
    );

    // 2. Final GPA GPF (VA 0x3000 -> GPA 0x2000_4000): cause 21, mtval2=0x2000_4000>>2, mtinst=0
    assert!(matches!(
        run_vs_load(&mut core, 0x3000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x3000);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x2000_4000 >> 2
    );
    assert_eq!(core.read_csr_as_machine(machine::MTINST).unwrap(), 0);

    // 3. G-stage ignores SUM (VA 0x4000, even with vsstatus.SUM=1 and mstatus.SUM=1): cause 21
    core.write_csr_as_machine(machine::MSTATUS, mstatus::SUM)
        .unwrap();
    assert!(matches!(
        run_vs_load(&mut core, 0x4000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x2000_5000 >> 2
    );

    // 4. vsstatus.MXR does NOT apply to G-stage (VA 0x5000 -> G-stage X-only + PBMT=2): faults with 21;
    //    then mstatus.MXR=1 allows G-stage read! And menvcfg.PBMTE=1 permits G-stage PBMT=2 even with henvcfg.PBMTE=0.
    assert!(matches!(
        run_vs_load(&mut core, 0x5000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    core.write_csr_as_machine(machine::MSTATUS, mstatus::MXR)
        .unwrap();
    assert!(matches!(
        run_vs_load(&mut core, 0x5000),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xAAAA_BBBB_CCCC_DDDD);

    // Disabling menvcfg.PBMTE causes G-stage PBMT=2 PTE at GPA 0x2000_6000 to fault with 21!
    core.write_csr_as_machine(machine::MENVCFG, 0).unwrap();
    core.invalidate_tlb();
    assert!(matches!(
        run_vs_load(&mut core, 0x5000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    core.write_csr_as_machine(machine::MENVCFG, crate::csr::envcfg::PBMTE)
        .unwrap();
    core.write_csr_as_machine(machine::MSTATUS, 0).unwrap();

    // 5. G-stage 64 KiB NAPOT + implicit VS A=1 update ALSO updates G-stage D=1 on vs_l0's G-stage PTE!
    assert!(matches!(
        run_vs_load(&mut core, 0x6000),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1234_5678_9ABC_DEF0);
    assert_ne!(read_pte(&mem, vs_l0_hpa + 6 * 8) & PTE_A, 0);
    assert_ne!(read_pte(&mem, g_l0 + 2 * 8) & PTE_D, 0);

    // 6. VS PTE walk READ GPF (VA 0x20_0008 -> pte_gpa 0x2000_7000): cause 21, mtval=0x20_0008, mtval2=0x2000_7000>>2, mtinst=0x3000
    assert!(matches!(
        run_vs_load(&mut core, 0x20_0008),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x20_0008);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x2000_7000 >> 2
    );
    assert_eq!(core.read_csr_as_machine(machine::MTINST).unwrap(), 0x3000);

    // 7. VS PTE walk A/D WRITE GPF (VA 0x40_0008 -> pte_gpa 0x2000_8000): cause 21, mtval2=0x2000_8000>>2, mtinst=0x3020
    assert!(matches!(
        run_vs_load(&mut core, 0x40_0008),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x40_0008);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x2000_8000 >> 2
    );
    assert_eq!(core.read_csr_as_machine(machine::MTINST).unwrap(), 0x3020);

    // 8. Misaligned G-stage superpage (VA 0x60_0000 -> GPA 0x2020_0000): cause 21, mtval2=0x2020_0000>>2
    assert!(matches!(
        run_vs_load(&mut core, 0x60_0000),
        StepOutcome::TrapEntered(_)
    ));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x2020_0000 >> 2
    );
}

#[test]
fn hfence_and_hinval_privilege_tvm_and_software_tlb_vmid_v_isolation() {
    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rv64imac, RAM_SIZE);
    let root_h = BASE + 0x1_0000;
    let root_g1 = BASE + 0x2_0000;
    let root_g2 = BASE + 0x2_4000;
    let vs_root = BASE + 0x3_0000;
    let host_data = BASE + 0x4_0000;
    let g1_data = BASE + 0x4_1000;
    let g2_data = BASE + 0x4_2000;

    mem.lock()
        .unwrap()
        .write_dword(host_data - BASE, 0xAAAA_0001)
        .unwrap();
    mem.lock()
        .unwrap()
        .write_dword(g1_data - BASE, 0xBBBB_0001)
        .unwrap();
    mem.lock()
        .unwrap()
        .write_dword(g2_data - BASE, 0xCCCC_0001)
        .unwrap();

    // Host Sv39 1GiB gigapage at vpn2=2 -> BASE (for code) and VA 0x1000_0000 (vpn2=0? Let's use L0/L1/L2 gigapage: vpn2=0 -> host_data at BASE?)
    // Simpler: use vpn2=2 -> BASE (gigapage 0x8000_0000..), plus L1+L0 for VA 0x1_0000!
    let h_l1 = BASE + 0x1_1000;
    let h_l0 = BASE + 0x1_2000;
    write_pte(
        &mem,
        root_h + 2 * 8,
        pte_leaf(BASE, PTE_R | PTE_W | PTE_X | PTE_A | PTE_D),
    );
    write_pte(&mem, root_h, pte_branch(h_l1));
    write_pte(&mem, h_l1, pte_branch(h_l0));
    write_pte(
        &mem,
        h_l0 + 16 * 8,
        pte_leaf(host_data, PTE_R | PTE_W | PTE_A | PTE_D),
    ); // VA 0x1_0000 -> host_data

    // G-stage VMID 1 maps GPA 0x8000_0000 (vpn2=2) -> BASE (code) and GPA 0x1000_0000? Use GPA BASE + 0x3_0000.. via vpn2=2 gigapage!
    // Wait: if VMID 1 maps GPA 0x8000_0000 -> BASE, and GPA 0x8004_0000 -> g1_data? Let's map GPA 0x0_0001_0000 -> g1_data in VMID 1 and g2_data in VMID 2, and GPA 0x0_0003_0000 -> vs_root!
    for (g_root, g_data) in [(root_g1, g1_data), (root_g2, g2_data)] {
        let l1 = g_root + 0x1000;
        let l0 = g_root + 0x2000;
        write_pte(
            &mem,
            g_root + 2 * 8,
            pte_leaf(BASE, PTE_R | PTE_X | PTE_U | PTE_A | PTE_D),
        );
        write_pte(&mem, g_root, pte_branch(l1));
        write_pte(&mem, l1, pte_branch(l0));
        write_pte(
            &mem,
            l0 + 16 * 8,
            pte_leaf(g_data, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        ); // GPA 0x1_0000
        write_pte(
            &mem,
            l0 + 0x30 * 8,
            pte_leaf(vs_root, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        ); // GPA 0x3_0000
    }
    // VS-stage maps VA 0x8000_0000 -> GPA 0x8000_0000 (1GiB) and VA 0x1_0000 -> GPA 0x1_0000!
    let vs_l1 = vs_root + 0x1000;
    let vs_l0 = vs_root + 0x2000;
    // VS PT sits at GPA 0x3_0000..0x3_2000 -> map 0x31 and 0x32 in G-stage too:
    for (g_root, _) in [(root_g1, g1_data), (root_g2, g2_data)] {
        let l0 = g_root + 0x2000;
        write_pte(
            &mem,
            l0 + 0x31 * 8,
            pte_leaf(vs_l1, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        );
        write_pte(
            &mem,
            l0 + 0x32 * 8,
            pte_leaf(vs_l0, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        );
    }
    write_pte(
        &mem,
        vs_root + 2 * 8,
        pte_leaf(BASE, PTE_R | PTE_X | PTE_A | PTE_D),
    );
    write_pte(&mem, vs_root, pte_branch(0x3_1000));
    write_pte(&mem, vs_l1, pte_branch(0x3_2000));
    write_pte(
        &mem,
        vs_l0 + 16 * 8,
        pte_leaf(0x1_0000, PTE_R | PTE_W | PTE_A | PTE_D),
    );

    // Program at BASE:
    // +0x00: ld x5, 0(x6)      (0x0003_3283)
    // +0x04: hfence.vvma x0,x0 (0x2200_0073)
    // +0x08: hfence.gvma x0,x0 (0x6200_0073)
    // +0x0C: hinval.vvma x7,x0 (0x2603_8073) -> rs1=x7
    // +0x10: hinval.gvma x7,x8 (0x6683_8073) -> rs1=x7, rs2=x8
    // +0x14: sfence.vma x0,x0  (0x1200_0073)
    write_insn(&mem, BASE, 0x0003_3283);
    write_insn(&mem, BASE + 0x04, 0x2200_0073);
    write_insn(&mem, BASE + 0x08, 0x6200_0073);
    write_insn(&mem, BASE + 0x0C, 0x2603_8073);
    write_insn(&mem, BASE + 0x10, 0x6683_8073);
    write_insn(&mem, BASE + 0x14, 0x1200_0073);

    core.write_csr_as_machine(supervisor::SATP, satp_val(8, root_h))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, satp_val(8, 0x3_0000))
        .unwrap();

    // 1. Warm SoftwareTlb for Host (V=0 S), VMID 1 (V=1 VS), and VMID 2 (V=1 VS) at SAME VA 0x1_0000!
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    core.state_mut().regs[6] = 0x1_0000;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xAAAA_0001);

    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, root_g1))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xBBBB_0001);

    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 2, root_g2))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xCCCC_0001);

    // 2. Host sfence.vma (V=0) must flush host entry WITHOUT dropping VMID 1 / VMID 2 TLB entries!
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE + 0x14; // sfence.vma x0, x0 (V=0)
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    // Snapshot TLB counters AFTER host sfence.vma retires so the fence's own fetch cannot mask guest misses.
    let stats_after_sfence = core.software_tlb.as_ref().unwrap().stats();
    // Re-switch to V=1 VMID 2: reading VA 0x1_0000 MUST STILL HIT TLB (fetch + data = 2 hits, 0 misses)!
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xCCCC_0001);
    let stats_after_guest_hit = core.software_tlb.as_ref().unwrap().stats();
    assert!(stats_after_guest_hit.hits >= stats_after_sfence.hits + 2);
    assert_eq!(stats_after_guest_hit.misses, stats_after_sfence.misses);

    // 3. Test hinval.gvma rs1 != 0 targeting a VS-stage PT page GPA (0x3_2000) in VMID 2!
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[7] = 0x3_2000 >> 2; // gpa >> 2 of vs_l0!
    core.state_mut().regs[8] = 2; // VMID 2
    core.state_mut().pc = BASE + 0x10; // hinval.gvma x7, x8
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    // Snapshot misses AFTER hinval.gvma retires so only the subsequent guest access is measured.
    let misses_after_hinval = core.software_tlb.as_ref().unwrap().stats().misses;
    // Data load in VMID 2 at VA 0x1_0000 must now miss because its VS PT GPA 0x3_2000 was flushed!
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert!(core.software_tlb.as_ref().unwrap().stats().misses > misses_after_hinval);

    // 4. Test privilege & TVM checks on hfence/hinval:
    //    - In V=1 -> VirtualInstruction (22) for all 4
    for offset in [0x04u64, 0x08, 0x0C, 0x10] {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = true;
        core.state_mut().sync_csr_mode();
        core.state_mut().pc = BASE + offset;
        assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
        assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 22);
    }
    //    - In HS with mstatus.TVM=1: hfence.vvma & hinval.vvma succeed (TVM ignored!), while hfence.gvma & hinval.gvma trap IllegalInstruction (2)
    core.write_csr_as_machine(machine::MSTATUS, mstatus::TVM)
        .unwrap();
    for (offset, should_trap) in [(0x04u64, false), (0x08, true), (0x0C, false), (0x10, true)] {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = false;
        core.state_mut().sync_csr_mode();
        core.state_mut().pc = BASE + offset;
        let out = core.step_outcome();
        if should_trap {
            assert!(matches!(out, StepOutcome::TrapEntered(_)));
            assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);
        } else {
            assert!(matches!(out, StepOutcome::InstructionRetired(_)));
        }
    }
}

#[test]
fn all_13_hlv_hlvx_hsv_permissions_pointer_masking_and_misaligned() {
    // Test across both RV64IMA (misaligned trap) and Rva23Scalar (Zicclsm misaligned support)
    for (isa, expect_misaligned_retire) in [
        (IsaProfile::Rv64ima, false),
        (IsaProfile::Rva23Scalar, true),
    ] {
        let (mut core, mem) = new_h_core_with_ram(isa, RAM_SIZE);
        let g_root = BASE + 0x1_0000;
        let vs_root = BASE + 0x1_4000;
        let vs_l1 = BASE + 0x1_5000;
        let vs_l0 = BASE + 0x1_6000;
        let g_l1 = BASE + 0x1_8000;
        let g_l0 = BASE + 0x1_9000;
        let data_pa = BASE + 0x2_0000;
        let data2_pa = BASE + 0x2_1000;

        // G-stage: GPA 0x1_0000 -> vs_root/l1/l0, GPA 0x2_0000 -> data_pa (R|W|X|U), GPA 0x2_1000 -> data2_pa (R|W|X|U)
        write_pte(&mem, g_root, pte_branch(g_l1));
        write_pte(&mem, g_l1, pte_branch(g_l0));
        write_pte(
            &mem,
            g_l0 + 0x20 * 8,
            pte_leaf(data_pa, PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D),
        );
        write_pte(
            &mem,
            g_l0 + 0x21 * 8,
            pte_leaf(data2_pa, PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D),
        );
        // VS-stage maps VA 0x2_0000..0x2_1FFF -> GPA 0x2_0000..0x2_1FFF (S-only U=0 on 0x2_0000, U=1 on 0x2_1000, plus R-only X=0 at 0x2_2000!)
        write_pte(
            &mem,
            g_l0 + 0x14 * 8,
            pte_leaf(vs_root, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        );
        write_pte(
            &mem,
            g_l0 + 0x15 * 8,
            pte_leaf(vs_l1, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        );
        write_pte(
            &mem,
            g_l0 + 0x16 * 8,
            pte_leaf(vs_l0, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
        );
        write_pte(
            &mem,
            g_l0 + 0x22 * 8,
            pte_leaf(data_pa, PTE_R | PTE_U | PTE_A | PTE_D),
        ); // G-stage X=0!

        write_pte(&mem, vs_root, pte_branch(0x1_5000));
        write_pte(&mem, vs_l1, pte_branch(0x1_6000));
        write_pte(
            &mem,
            vs_l0 + 0x20 * 8,
            pte_leaf(0x2_0000, PTE_R | PTE_W | PTE_X | PTE_A | PTE_D),
        ); // U=0
        write_pte(
            &mem,
            vs_l0 + 0x21 * 8,
            pte_leaf(0x2_1000, PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D),
        ); // U=1
        write_pte(
            &mem,
            vs_l0 + 0x22 * 8,
            pte_leaf(0x2_2000, PTE_R | PTE_U | PTE_A | PTE_D),
        ); // VS X=0, G X=0

        core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
            .unwrap();
        core.write_csr_as_machine(virtualization::VSATP, satp_val(8, 0x1_4000))
            .unwrap();

        mem.lock()
            .unwrap()
            .write_dword(data_pa - BASE, 0x8192_A3B4_C5D6_E7F8)
            .unwrap();
        mem.lock()
            .unwrap()
            .write_dword(data2_pa - BASE, 0x0102_0304_8090_A0B0)
            .unwrap();

        // Encode helper: funct3=4, opcode=0x73
        let hlv = |funct7: u32, rs2: u32, rs1: u32, rd: u32| -> u32 {
            (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (4 << 12) | (rd << 7) | 0x73
        };
        let hsv = |funct7: u32, rs2: u32, rs1: u32| -> u32 {
            (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (4 << 12) | 0x73
        };

        // Place all 13 instructions consecutively at BASE:
        let prog = [
            hlv(0x30, 0, 6, 5), // +0x00: hlv.b x5, (x6)
            hlv(0x30, 1, 6, 5), // +0x04: hlv.bu x5, (x6)
            hlv(0x32, 0, 6, 5), // +0x08: hlv.h x5, (x6)
            hlv(0x32, 1, 6, 5), // +0x0C: hlv.hu x5, (x6)
            hlv(0x32, 3, 6, 5), // +0x10: hlvx.hu x5, (x6)
            hlv(0x34, 0, 6, 5), // +0x14: hlv.w x5, (x6)
            hlv(0x34, 1, 6, 5), // +0x18: hlv.wu x5, (x6)
            hlv(0x34, 3, 6, 5), // +0x1C: hlvx.wu x5, (x6)
            hlv(0x36, 0, 6, 5), // +0x20: hlv.d x5, (x6)
            hsv(0x31, 7, 6),    // +0x24: hsv.b x7, (x6)
            hsv(0x33, 7, 6),    // +0x28: hsv.h x7, (x6)
            hsv(0x35, 7, 6),    // +0x2C: hsv.w x7, (x6)
            hsv(0x37, 7, 6),    // +0x30: hsv.d x7, (x6)
            hlv(0x36, 0, 6, 0), // +0x34: hlv.d x0, (x6) -> x0 remains 0!
        ];
        for (i, &w) in prog.iter().enumerate() {
            write_insn(&mem, BASE + (i as u64) * 4, w);
        }

        // Run in HS-mode with SPVP=1 (VS): read all 9 loads at VA 0x2_0000
        core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::SPVP)
            .unwrap();
        let expected_loads: [(u64, u64); 9] = [
            (0x00, 0xFFFF_FFFF_FFFF_FFF8), // hlv.b (0xF8)
            (0x04, 0x0000_0000_0000_00F8), // hlv.bu
            (0x08, 0xFFFF_FFFF_FFFF_E7F8), // hlv.h (0xE7F8)
            (0x0C, 0x0000_0000_0000_E7F8), // hlv.hu
            (0x10, 0x0000_0000_0000_E7F8), // hlvx.hu
            (0x14, 0xFFFF_FFFF_C5D6_E7F8), // hlv.w
            (0x18, 0x0000_0000_C5D6_E7F8), // hlv.wu
            (0x1C, 0x0000_0000_C5D6_E7F8), // hlvx.wu
            (0x20, 0x8192_A3B4_C5D6_E7F8), // hlv.d
        ];
        for (off, exp) in expected_loads {
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut().virtualized = false;
            core.state_mut().sync_csr_mode();
            core.state_mut().regs[6] = 0x2_0000;
            core.state_mut().pc = BASE + off;
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert_eq!(core.state().regs[5], exp, "load off {off:#x}");
        }
        // hlv.d x0, (x6) leaves x0 == 0
        core.state_mut().pc = BASE + 0x34;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[0], 0);

        // hlvx.hu checks execute permission (X=1) ignoring MXR, raises LoadPageFault (13) or LoadGuestPageFault (21)
        core.write_csr_as_machine(machine::MSTATUS, mstatus::MXR)
            .unwrap();
        core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::MXR)
            .unwrap();
        core.state_mut().regs[6] = 0x2_2000; // R=1, X=0
        core.state_mut().pc = BASE + 0x10;
        assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
        assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13); // VS-stage LoadPageFault!
        assert_ne!(
            core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
            0
        );
        core.write_csr_as_machine(machine::MSTATUS, 0).unwrap();
        core.write_csr_as_machine(virtualization::VSSTATUS, 0)
            .unwrap();

        // U-mode HU=0 -> IllegalInstruction (2); HU=1 + SPVP=0 + HUPMM=PMM16 accesses U=1 VA 0x2_1000 cleanly!
        core.write_csr_as_machine(hypervisor::HSTATUS, 0).unwrap();
        core.state_mut().privilege = PrivilegeMode::User;
        core.state_mut().virtualized = false;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[6] = 0x2_1000;
        core.state_mut().pc = BASE + 0x20;
        assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
        assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 2);

        // Enable HU=1 and HUPMM=11 (PMLEN=16), put junk in bits [63:48] of x6!
        core.write_csr_as_machine(
            hypervisor::HSTATUS,
            crate::csr::hstatus::HU | (0b11u64 << crate::csr::hstatus::HUPMM_SHIFT),
        )
        .unwrap();
        core.state_mut().privilege = PrivilegeMode::User;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[6] = 0xCAFE_0000_0002_1000;
        core.state_mut().pc = BASE + 0x20;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[5], 0x0102_0304_8090_A0B0);

        // SPVP=0 denies U-mode access to supervisor page VA 0x2_0000 -> LoadPageFault (13) with GVA=1
        core.state_mut().privilege = PrivilegeMode::User;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[6] = 0xDEAD_0000_0002_0000;
        core.state_mut().pc = BASE + 0x20;
        assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
        assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);
        assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x2_0000);
        assert_ne!(
            core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
            0
        );

        // All 4 hsv.* instructions in HS-mode with SPVP=1 (writing to supervisor U=0 page 0x2_0000):
        core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::SPVP)
            .unwrap();
        for (off, val, mask) in [
            (0x24u64, 0x11u64, 0xFFu64),
            (0x28, 0x2233, 0xFFFF),
            (0x2C, 0x4455_6677, 0xFFFF_FFFF),
            (0x30, 0x1122_3344_5566_7788, u64::MAX),
        ] {
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut().sync_csr_mode();
            core.state_mut().regs[6] = 0x2_0000;
            core.state_mut().regs[7] = val;
            core.state_mut().pc = BASE + off;
            assert!(matches!(
                core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert_eq!(
                mem.lock().unwrap().read_dword(data_pa - BASE).unwrap() & mask,
                val
            );
        }

        // Cross-page misaligned hlv.d at 0x2_0FFC -> RV64IMA traps LoadAddressMisaligned (4, GVA=1);
        // Rva23Scalar (Zicclsm) decomposes across VA 0x2_0FFC (U=0) and 0x2_1000 (U=1, with vsstatus.SUM=1)!
        core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SUM)
            .unwrap();
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[6] = 0x2_0FFC;
        core.state_mut().pc = BASE + 0x20;
        let out = core.step_outcome();
        if expect_misaligned_retire {
            assert!(matches!(out, StepOutcome::InstructionRetired(_)));
        } else {
            assert!(matches!(out, StepOutcome::TrapEntered(_)));
            assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 4);
            assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x2_0FFC);
            assert_ne!(
                core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
                0
            );
        }
    }
}

#[test]
fn hlvx_pmp_execute_and_pointer_masking_exemption_and_gstage_zero_extension() {
    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23Scalar, RAM_SIZE);
    core.set_pmp_entries(crate::isa::PmpEntries::Sixteen);
    core.set_pointer_masking(true);

    let g_root = BASE + 0x1_0000;
    let g_l1 = BASE + 0x1_8000;
    let g_l0 = BASE + 0x1_9000;
    let data_pa = BASE + 0x4_0000;

    // G-stage Sv39x4: map GPA 0x4_0000 -> data_pa (R|W|X|U), vsatp = Bare!
    write_pte(&mem, g_root, pte_branch(g_l1));
    write_pte(&mem, g_l1, pte_branch(g_l0));
    write_pte(
        &mem,
        g_l0 + 0x40 * 8,
        pte_leaf(data_pa, PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D),
    );
    mem.lock()
        .unwrap()
        .write_dword(data_pa - BASE, 0x0000_0000_5678_1234)
        .unwrap();

    let hlv = |funct7: u32, rs2: u32, rs1: u32, rd: u32| -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (4 << 12) | (rd << 7) | 0x73
    };
    write_insn(&mem, BASE, hlv(0x32, 3, 6, 5)); // +0x00: hlvx.hu x5, (x6)
    write_insn(&mem, BASE + 4, hlv(0x34, 3, 6, 5)); // +0x04: hlvx.wu x5, (x6)
    write_insn(&mem, BASE + 8, hlv(0x36, 0, 6, 5)); // +0x08: hlv.d   x5, (x6)

    // 1. P1-1: HLVX requires physical execute permission (PMP RW no-X -> LoadAccessFault 5).
    //    PMP0: NAPOT all of RAM as RW (0x1B = NAPOT | R | W, X=0).
    //    (Using M-mode to execute hlvx at BASE, with SPVP=1 so PMP applies as S-mode!)
    core.write_csr_as_machine(machine::PMPADDR0, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(machine::PMPCFG0, 0x1B).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::SPVP)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    // Aligned hlvx.hu against RW-no-X PMP -> LoadAccessFault (5)
    core.state_mut().regs[6] = 0x4_0000;
    core.state_mut().pc = BASE;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 5);
    // Misaligned hlvx.wu against RW-no-X PMP -> LoadAccessFault (5)
    core.state_mut().regs[6] = 0x4_0001;
    core.state_mut().pc = BASE + 4;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 5);

    // Grant X in PMP (0x1F = NAPOT | R | W | X) -> aligned & misaligned HLVX succeed!
    core.write_csr_as_machine(machine::PMPCFG0, 0x1F).unwrap();
    core.state_mut().regs[6] = 0x4_0000;
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1234);

    // 2. P1-2: HLVX is exempt from pointer masking (henvcfg.PMM=3, SPVP=1, tagged addr -> traps with original addr!).
    core.write_csr_as_machine(hypervisor::HENVCFG, 0b11u64 << 32)
        .unwrap();
    core.state_mut().regs[6] = 0xCAFE_0000_0004_0000;
    core.state_mut().pc = BASE;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21); // LoadGuestPageFault (GPA bits >= 41 non-zero)
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL).unwrap(),
        0xCAFE_0000_0004_0000
    );

    // 3. P1-3: G-stage-only (vsatp=Bare, hgatp=Sv39x4) pointer masking MUST zero-extend GPAs,
    //    NOT sign-extend! With PMLEN=16 and bit 47 set (`0x0000_8000_0000_0000` with tag `0xCAFE`),
    //    zero-extension yields `0x0000_8000_0000_0000` and `mtval2 = 0x0000_2000_0000_0000`.
    core.state_mut().regs[6] = 0xCAFE_8000_0000_0000;
    core.state_mut().pc = BASE + 8; // hlv.d (pointer-masked!)
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 21);
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL).unwrap(),
        0x0000_8000_0000_0000
    );
    assert_eq!(
        core.read_csr_as_machine(machine::MTVAL2).unwrap(),
        0x0000_2000_0000_0000
    );
}

#[test]
fn tlb_does_not_reuse_stale_vs_stage_entry_across_vmid_switch_after_vsatp_change() {
    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23Scalar, RAM_SIZE);
    let g_root = BASE + 0x1_0000;
    let g_l1 = BASE + 0x1_8000;
    let g_l0 = BASE + 0x1_9000;
    let vs_root_a = BASE + 0x2_0000;
    let vs_l1_a = BASE + 0x2_1000;
    let vs_l0_a = BASE + 0x2_2000;
    let vs_root_b = BASE + 0x2_4000;
    let vs_l1_b = BASE + 0x2_5000;
    let vs_l0_b = BASE + 0x2_6000;
    let pa_a = BASE + 0x4_0000;
    let pa_b = BASE + 0x4_1000;
    let pa_bare = BASE + 0x4_2000;

    // G-stage Sv39x4:
    // - Identity-map VS page table GPAs (0x2_0000..0x2_6000 -> BASE + 0x2_0000..0x2_6000)
    // - Map GPA 0x4_0000 -> pa_a, GPA 0x4_1000 -> pa_b, GPA 0x4_2000 -> pa_bare
    write_pte(&mem, g_root, pte_branch(g_l1));
    write_pte(&mem, g_l1, pte_branch(g_l0));
    let rw_u = PTE_R | PTE_W | PTE_U | PTE_A | PTE_D;
    for page in [0x20u64, 0x21, 0x22, 0x24, 0x25, 0x26] {
        write_pte(&mem, g_l0 + page * 8, pte_leaf(BASE + (page << 12), rw_u));
    }
    write_pte(&mem, g_l0 + 0x40 * 8, pte_leaf(pa_a, rw_u));
    write_pte(&mem, g_l0 + 0x41 * 8, pte_leaf(pa_b, rw_u));
    write_pte(&mem, g_l0 + 0x42 * 8, pte_leaf(pa_bare, rw_u));

    // VS-stage A: VA 0x4_2000 -> GPA 0x4_0000 (pa_a)
    write_pte(&mem, vs_root_a, pte_branch(0x2_1000));
    write_pte(&mem, vs_l1_a, pte_branch(0x2_2000));
    write_pte(&mem, vs_l0_a + 0x42 * 8, pte_leaf(0x4_0000, rw_u));

    // VS-stage B: VA 0x4_2000 -> GPA 0x4_1000 (pa_b)
    write_pte(&mem, vs_root_b, pte_branch(0x2_5000));
    write_pte(&mem, vs_l1_b, pte_branch(0x2_6000));
    write_pte(&mem, vs_l0_b + 0x42 * 8, pte_leaf(0x4_1000, rw_u));

    mem.lock()
        .unwrap()
        .write_dword(pa_a - BASE, 0x1111_2222_3333_4444)
        .unwrap();
    mem.lock()
        .unwrap()
        .write_dword(pa_b - BASE, 0x5555_6666_7777_8888)
        .unwrap();
    mem.lock()
        .unwrap()
        .write_dword(pa_bare - BASE, 0xAAAA_BBBB_CCCC_DDDD)
        .unwrap();

    let hlv_d = (0x36u32 << 25) | (6 << 15) | (4 << 12) | (5 << 7) | 0x73; // hlv.d x5, (x6)
    write_insn(&mem, BASE, hlv_d);

    let vsatp_a = (8u64 << 60) | (0x2_0000u64 >> 12);
    let vsatp_b = (8u64 << 60) | (0x2_4000u64 >> 12);
    core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::SPVP)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SUM)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[6] = 0x4_2000;

    // 1. Warm SoftwareTlb under VMID 1 with vsatp = Sv39 (A) -> reads pa_a.
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, vsatp_a)
        .unwrap();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1111_2222_3333_4444);

    // 2. Switch to VMID 2, write vsatp = Bare (0), restore VMID 1 -> MUST read pa_bare!
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 2, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xAAAA_BBBB_CCCC_DDDD);

    // 3. Switch to VMID 2, write vsatp = Sv39 (B, same ASID=0, different PPN), restore VMID 1 -> MUST read pa_b!
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 2, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, vsatp_b)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x5555_6666_7777_8888);
}

#[test]
fn umode_hlv_pointer_masking_selects_henvcfg_for_spvp1_and_hupmm_for_spvp0() {
    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23Scalar, RAM_SIZE);
    core.set_pointer_masking(true);

    let g_root = BASE + 0x1_0000;
    let g_l1 = BASE + 0x1_8000;
    let g_l0 = BASE + 0x1_9000;
    let vs_root = BASE + 0x2_0000;
    let vs_l1 = BASE + 0x2_1000;
    let vs_l0 = BASE + 0x2_2000;
    let data_pa = BASE + 0x4_0000;

    // G-stage Sv39x4: identity-map VS tables and GPA 0x4_0000 -> data_pa
    let rw_u = PTE_R | PTE_W | PTE_U | PTE_A | PTE_D;
    write_pte(&mem, g_root, pte_branch(g_l1));
    write_pte(&mem, g_l1, pte_branch(g_l0));
    for page in [0x20u64, 0x21, 0x22] {
        write_pte(&mem, g_l0 + page * 8, pte_leaf(BASE + (page << 12), rw_u));
    }
    write_pte(&mem, g_l0 + 0x40 * 8, pte_leaf(data_pa, rw_u));

    // VS-stage Sv39: VA 0x4_0000 -> GPA 0x4_0000 (U=1 so both VS with SUM=1 and VU can read)
    write_pte(&mem, vs_root, pte_branch(0x2_1000));
    write_pte(&mem, vs_l1, pte_branch(0x2_2000));
    write_pte(&mem, vs_l0 + 0x40 * 8, pte_leaf(0x4_0000, rw_u));

    mem.lock()
        .unwrap()
        .write_dword(data_pa - BASE, 0x1357_2468_9ACE_BDF0)
        .unwrap();

    let hlv_d = (0x36u32 << 25) | (6 << 15) | (4 << 12) | (5 << 7) | 0x73; // hlv.d x5, (x6)
    write_insn(&mem, BASE, hlv_d);

    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSATP, (8u64 << 60) | (0x2_0000u64 >> 12))
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::SUM)
        .unwrap();

    let tagged_va = 0xCAFE_0000_0004_0000u64;
    let hupmm_16 = 0b11u64 << crate::csr::hstatus::HUPMM_SHIFT;
    let pmm_16 = 0b11u64 << 32;

    // Case A: U-mode, HU=1, SPVP=1 (effective VS), HUPMM=3, henvcfg.PMM=0 -> MUST NOT mask (LoadPageFault 13).
    core.write_csr_as_machine(
        hypervisor::HSTATUS,
        crate::csr::hstatus::HU | crate::csr::hstatus::SPVP | hupmm_16,
    )
    .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, 0).unwrap();
    core.write_csr_as_machine(supervisor::SENVCFG, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[6] = tagged_va;
    core.state_mut().pc = BASE;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);

    // Case B: U-mode, HU=1, SPVP=1 (effective VS), HUPMM=0, henvcfg.PMM=3 -> MUST mask via henvcfg.PMM and succeed.
    core.write_csr_as_machine(
        hypervisor::HSTATUS,
        crate::csr::hstatus::HU | crate::csr::hstatus::SPVP,
    )
    .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, pmm_16)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0;
    core.state_mut().regs[6] = tagged_va;
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1357_2468_9ACE_BDF0);

    // Case C: U-mode, HU=1, SPVP=0 (effective VU), HUPMM=3, henvcfg.PMM=0, senvcfg.PMM=0 -> MUST mask via HUPMM and succeed.
    core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::HU | hupmm_16)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, 0).unwrap();
    core.write_csr_as_machine(supervisor::SENVCFG, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[5] = 0;
    core.state_mut().regs[6] = tagged_va;
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1357_2468_9ACE_BDF0);

    // Case D: U-mode, HU=1, SPVP=0 (effective VU), HUPMM=0, henvcfg.PMM=3, senvcfg.PMM=3 -> MUST NOT mask (LoadPageFault 13).
    core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::HU)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, pmm_16)
        .unwrap();
    core.write_csr_as_machine(supervisor::SENVCFG, pmm_16)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().regs[6] = tagged_va;
    core.state_mut().pc = BASE;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.read_csr_as_machine(machine::MCAUSE).unwrap(), 13);
}

#[test]
fn bounded_extension_h_admission_matches_runtime_charging_and_revalidates_on_disable() {
    use crate::ext::{
        CacheBlockOp, ContextStatusClass, EncodingClaim, ExecutionAtomicity, ExtensionClass,
        ExtensionConfigError, ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome,
        ExtensionHost, ExtensionId, ExtensionInstruction, ExtensionState, InstructionKind,
        IsaExtension, TransactionBudget,
    };
    use std::any::Any;

    #[derive(Debug, Clone, Default)]
    struct DummyState;
    impl ExtensionState for DummyState {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
    }

    #[derive(Debug)]
    struct BoundedCboExt {
        desc: ExtensionDescriptor,
    }
    impl BoundedCboExt {
        fn new() -> Self {
            Self {
                desc: ExtensionDescriptor {
                    id: ExtensionId::new("test.bounded_cbo", "0.1.0"),
                    class: ExtensionClass::Custom,
                    encodings: vec![EncodingClaim {
                        length: crate::ext::InstructionLength::Len32,
                        mask: 0x0000_007F,
                        match_bits: 0x0000_000B, // custom-0
                        kind: InstructionKind::RegisterCsrData,
                        atomicity: ExecutionAtomicity::AtomicInstruction,
                        may_access_memory: true,
                    }],
                    csrs: vec![],
                    budget: TransactionBudget {
                        max_data_transactions: 8,
                        max_data_translations: 1,
                    },
                    has_state: false,
                    context_status: ContextStatusClass::None,
                    program_buffer_eligible: false,
                },
            }
        }
    }
    impl IsaExtension for BoundedCboExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }

        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(DummyState)
        }

        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.execute_cache_block_op(CacheBlockOp::Zero, BASE + 0x100)?;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rv64ima, RAM_SIZE);
    core.set_max_paging_mode(MaxPagingMode::Sv39).unwrap();

    // Under Rv64ima + Sv39 + H, bounded budget is 31 + 30 + 8 = 69 <= 93 -> admitted!
    core.compose_isa(
        IsaProfile::Rv64ima,
        vec![Arc::new(BoundedCboExt::new())],
        CompositionRoute::Bounded,
    )
    .unwrap();

    // Seed non-zero bytes at BASE + 0x100 and execute the custom-0 instruction in M-mode Bare.
    mem.lock()
        .unwrap()
        .write_dword(0x100, 0xDEAD_BEEF_CAFE_BABE)
        .unwrap();
    write_insn(&mem, BASE, 0x0000_000B);
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(mem.lock().unwrap().read_dword(0x100).unwrap(), 0);

    // Disabling H must revalidate the installed bounded registry and reject it (69 > 18 single-stage cap),
    // leaving H enabled transactionally.
    let err = core.set_hypervisor(false).unwrap_err();
    assert!(matches!(
        err,
        ExtensionConfigError::TransactionBudgetExceeded { .. }
    ));
    assert!(core.hypervisor());
}

#[test]
fn aligned_hlv_hlvx_hsv_enforce_physical_storage_alignment_without_backend_request() {
    use crate::physical::{
        AtomicBackend, AtomicBackendResult, AtomicRequest, PhysicalAccessKind, PhysicalBackend,
        PhysicalBackendResult, PhysicalRequest,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBackend {
        inner: NativeRamBackend,
        data_requests: Arc<AtomicUsize>,
    }
    impl PhysicalBackend for CountingBackend {
        fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
            if matches!(
                request.descriptor().category,
                PhysicalAccessKind::DataRead | PhysicalAccessKind::DataWrite
            ) {
                self.data_requests.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.transact(request)
        }
    }
    impl AtomicBackend for CountingBackend {
        fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
            self.inner.transact_atomic(request)
        }
    }

    let mem = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let data_requests = Arc::new(AtomicUsize::new(0));
    let fetch_port = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), 0, RAM_SIZE),
    )));
    let data_port = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
        inner: NativeRamBackend::new(mem.clone(), 0, RAM_SIZE),
        data_requests: Arc::clone(&data_requests),
    })));
    let mut core =
        RiscvCore::new_with_physical_ports(mem.clone(), mem.clone(), fetch_port, data_port);
    core.compose_isa(
        IsaProfile::Rva23Scalar,
        Vec::new(),
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_hypervisor(true).unwrap();
    core.set_physical_storage_alignment(0x1001, 0x1000);
    core.write_csr_as_machine(hypervisor::HSTATUS, crate::csr::hstatus::SPVP)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, 0).unwrap();
    core.write_csr_as_machine(virtualization::VSATP, 0).unwrap();
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();

    let hlv_w = (0x34u32 << 25) | (1 << 15) | (4 << 12) | (2 << 7) | 0x73; // hlv.w x2, (x1)
    let hlvx_wu = (0x34u32 << 25) | (3 << 20) | (1 << 15) | (4 << 12) | (2 << 7) | 0x73; // hlvx.wu x2, (x1)
    let hsv_w = (0x35u32 << 25) | (2 << 20) | (1 << 15) | (4 << 12) | 0x73; // hsv.w x2, (x1)
    mem.lock().unwrap().write_word(0, hlv_w).unwrap();
    mem.lock().unwrap().write_word(4, hlvx_wu).unwrap();
    mem.lock().unwrap().write_word(8, hsv_w).unwrap();

    // Address 0x1004 is 4-byte aligned, but its storage offset inside [0x1001, 0x2001) is 3 (misaligned).
    core.state_mut().regs[1] = 0x1004;
    core.state_mut().regs[2] = 0x1234_5678;

    for (pc, expected_cause) in [(0u64, 5u64), (4u64, 5u64), (8u64, 7u64)] {
        core.state_mut().pc = pc;
        assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
        assert_eq!(
            core.read_csr_as_machine(machine::MCAUSE).unwrap(),
            expected_cause
        );
        assert_eq!(core.read_csr_as_machine(machine::MTVAL).unwrap(), 0x1004);
        assert_ne!(
            core.read_csr_as_machine(machine::MSTATUS).unwrap() & mstatus::GVA,
            0
        );
    }
    assert_eq!(
        data_requests.load(Ordering::SeqCst),
        0,
        "aligned HLV/HLVX/HSV rejected by physical storage alignment must not reach backend"
    );
}

#[test]
fn sha_profile_closure_audit_all_six_extensions() {
    use crate::csr::{hstatus, hypervisor, machine, supervisor, virtualization, MISA_H_BIT};
    use crate::isa::{MaxPagingMode, PmpEntries};
    use crate::mmu::pte::flags;

    let mem = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let write_gen = mem.lock().unwrap().write_generation_counter();
    let backend = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), 0, RAM_SIZE),
    )));
    let mut core =
        RiscvCore::new_with_physical_ports(mem.clone(), mem.clone(), backend.clone(), backend);
    core.compose_isa(IsaProfile::Rva23S64, Vec::new(), CompositionRoute::Bounded)
        .unwrap();
    core.enable_native_ram_tlb(write_gen, BASE, RAM_SIZE);
    core.set_ram_window(BASE, RAM_SIZE);
    core.reset(BASE, BASE);

    // Reset state: satp/vsatp/hgatp start Bare, while full Rva23S64 capabilities are active.
    assert!(core.hypervisor());
    assert!(core.svinval());
    assert!(core.svnapot());
    assert!(core.ssstateen());
    assert!(core.sscofpmf());
    assert!(core.pointer_masking());
    assert_eq!(core.pmp_entries(), PmpEntries::Sixteen);
    assert_eq!(core.max_paging_mode(), MaxPagingMode::Sv57);
    assert_eq!(core.read_csr_as_machine(supervisor::SATP).unwrap(), 0);
    assert_eq!(core.read_csr_as_machine(virtualization::VSATP).unwrap(), 0);
    assert_eq!(core.read_csr_as_machine(hypervisor::HGATP).unwrap(), 0);
    assert_ne!(
        core.read_csr_as_machine(machine::MISA).unwrap() & MISA_H_BIT,
        0
    );

    // 1. Shcounterenw: hcounteren writable mask matches mcounteren & scounteren (0xFFFF_FFFF under Sscofpmf).
    core.write_csr_as_machine(machine::MCOUNTEREN, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(supervisor::SCOUNTEREN, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HCOUNTEREN, u64::MAX)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(machine::MCOUNTEREN).unwrap(),
        0xFFFF_FFFF
    );
    assert_eq!(
        core.read_csr_as_machine(supervisor::SCOUNTEREN).unwrap(),
        0xFFFF_FFFF
    );
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HCOUNTEREN).unwrap(),
        0xFFFF_FFFF
    );

    // 2. Shgatpa & Shvsatpa: vsatp supports Sv39/Sv48/Sv57 and hgatp supports Sv39x4/Sv48x4/Sv57x4.
    for mode in [8u64, 9u64, 10u64] {
        core.write_csr_as_machine(virtualization::VSATP, (mode << 60) | 0x10)
            .unwrap();
        assert_eq!(
            core.read_csr_as_machine(virtualization::VSATP).unwrap() >> 60,
            mode
        );
        core.write_csr_as_machine(hypervisor::HGATP, (mode << 60) | 0x10)
            .unwrap();
        assert_eq!(
            core.read_csr_as_machine(hypervisor::HGATP).unwrap() >> 60,
            mode
        );
    }
    core.write_csr_as_machine(virtualization::VSATP, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, 0).unwrap();

    // 3. Shvstvecd: vstvec supports every valid 4-byte-aligned Direct (0) and Vectored (1) base
    //    (including non-page-aligned and high canonical addresses) and rejects reserved modes 2/3 via WARL.
    for addr in [0x4000u64, 0x4004u64, 0xFFFF_FFFF_8000_1004u64] {
        core.write_csr_as_machine(virtualization::VSTVEC, addr)
            .unwrap();
        assert_eq!(
            core.read_csr_as_machine(virtualization::VSTVEC).unwrap(),
            addr
        );
        core.write_csr_as_machine(virtualization::VSTVEC, addr | 1)
            .unwrap();
        assert_eq!(
            core.read_csr_as_machine(virtualization::VSTVEC).unwrap(),
            addr | 1
        );
    }
    core.write_csr_as_machine(virtualization::VSTVEC, 0x8002)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSTVEC).unwrap(),
        0x8001,
        "reserved mode 2 must preserve prior mode 1 while updating BASE"
    );
    core.write_csr_as_machine(virtualization::VSTVEC, 0x8000)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSTVEC, 0x8003)
        .unwrap();
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSTVEC).unwrap(),
        0x8000,
        "reserved mode 3 must preserve prior mode 0 while updating BASE"
    );
    // Exercise actual Direct-mode trap dispatch to a 4-byte-aligned non-page-aligned `vstvec` base.
    core.write_csr_as_machine(machine::PMPADDR0, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(machine::PMPCFG0, 0x1F).unwrap();
    let direct_handler_pc = BASE + 0x2004;
    core.write_csr_as_machine(machine::MEDELEG, 1u64 << 2)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HEDELEG, 1u64 << 2)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSTVEC, direct_handler_pc)
        .unwrap();
    write_insn(&mem, BASE + 0x2000, 0xFFFF_FFFF); // illegal 32-bit instruction
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().sync_csr_mode();
    core.state_mut().pc = BASE + 0x2000;
    assert!(matches!(core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(core.state().pc, direct_handler_pc);
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        2
    );
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().virtualized = false;
    core.state_mut().sync_csr_mode();
    core.write_csr_as_machine(machine::MEDELEG, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HEDELEG, 0).unwrap();

    // 4. Shtvala: cbo.zero guest-page fault delegated to HS-mode writes htval = gpa >> 2 (with va[5:2] offset).
    core.write_csr_as_machine(machine::PMPADDR0, u64::MAX)
        .unwrap();
    core.write_csr_as_machine(machine::PMPCFG0, 0x1F).unwrap();
    let g_root = BASE + 0x1_0000;
    let g_l1 = BASE + 0x1_4000;
    let g_l0 = BASE + 0x1_5000;
    let code_gpa = BASE + 0x2000;
    let unmapped_gpa = BASE + 0x8000;
    {
        let mut m = mem.lock().unwrap();
        // G-stage Sv39x4 (BASE=0x8000_0000 -> VPN[2]=2): g_root[2] -> g_l1[0] -> g_l0[2] (code_gpa), g_l0[8] unmapped.
        m.write_dword(g_root + 2 * 8 - BASE, ((g_l1 >> 12) << 10) | flags::V)
            .unwrap();
        m.write_dword(g_l1 - BASE, ((g_l0 >> 12) << 10) | flags::V)
            .unwrap();
        m.write_dword(
            g_l0 + 2 * 8 - BASE,
            ((code_gpa >> 12) << 10)
                | flags::V
                | flags::R
                | flags::W
                | flags::X
                | flags::U
                | flags::A
                | flags::D,
        )
        .unwrap();
        // cbo.zero (x1): rs1 = x1 (0x0040_200f with funct3=2, funct12=4, rd=0)
        let cbo_zero_x1 = (0x004u32 << 20) | (1u32 << 15) | (0b010 << 12) | 0x0F;
        m.write_word(code_gpa - BASE, cbo_zero_x1).unwrap();
    }
    core.write_csr_as_machine(machine::MEDELEG, 1 << 23)
        .unwrap();
    core.write_csr_as_machine(machine::MENVCFG, crate::csr::envcfg::CBZE)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HENVCFG, crate::csr::envcfg::CBZE)
        .unwrap();
    core.write_csr_as_machine(supervisor::STVEC, BASE + 0x9000)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, g_root))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().pc = code_gpa;
    core.state_mut().regs[1] = unmapped_gpa + 0x28;
    core.state_mut().sync_csr_mode();
    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::TrapEntered(_)),
        "expected TrapEntered, got {outcome:?}, scause={:#x}, mcause={:#x}",
        core.read_csr_as_machine(supervisor::SCAUSE).unwrap(),
        core.read_csr_as_machine(machine::MCAUSE).unwrap(),
    );
    assert!(!core.state().virtualized);
    assert_eq!(core.read_csr_as_machine(supervisor::SCAUSE).unwrap(), 23);
    assert_eq!(
        core.read_csr_as_machine(supervisor::STVAL).unwrap(),
        unmapped_gpa + 0x28
    );
    assert_eq!(
        core.read_csr_as_machine(hypervisor::HTVAL).unwrap(),
        (unmapped_gpa + 0x28) >> 2
    );
    assert_ne!(
        core.read_csr_as_machine(hypervisor::HSTATUS).unwrap() & hstatus::GVA,
        0
    );

    // 5. Shvstvala: illegal instruction (32-bit + 16-bit), misaligned AMO, and page fault write vstval.
    let vs_handler = BASE + 0xA000;
    core.write_csr_as_machine(machine::MEDELEG, (1 << 2) | (1 << 6) | (1 << 13))
        .unwrap();
    core.write_csr_as_machine(hypervisor::HEDELEG, (1 << 2) | (1 << 6) | (1 << 13))
        .unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, 0).unwrap();
    core.write_csr_as_machine(virtualization::VSTVEC, vs_handler | 1)
        .unwrap();

    // 5a. 32-bit illegal instruction in VU-mode -> VS-mode writes vstval = instruction word.
    {
        let mut m = mem.lock().unwrap();
        m.write_word(0x3000, 0xFFFF_FFFF).unwrap();
        m.write_half(0x3004, 0x6101).unwrap(); // 16-bit reserved C.ADDI16SP nzimm=0
        let amoadd_w_x2_x3_x1 = (3u32 << 20) | (1 << 15) | (0b010 << 12) | (2 << 7) | 0x2F;
        m.write_word(0x3008, amoadd_w_x2_x3_x1).unwrap();
    }
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().pc = BASE + 0x3000;
    core.state_mut().sync_csr_mode();
    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::TrapEntered(_)),
        "expected TrapEntered, got {outcome:?}, scause={:#x}, mcause={:#x}",
        core.read_csr_as_machine(supervisor::SCAUSE).unwrap(),
        core.read_csr_as_machine(machine::MCAUSE).unwrap(),
    );
    assert_eq!(core.state().pc, vs_handler);
    assert!(core.state().virtualized);
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        2
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSTVAL).unwrap(),
        0xFFFF_FFFF
    );

    // 5b. 16-bit compressed illegal instruction in VU-mode -> VS-mode writes vstval = 16-bit parcel.
    core.state_mut().privilege = PrivilegeMode::User;
    core.state_mut().virtualized = true;
    core.state_mut().pc = BASE + 0x3004;
    core.state_mut().sync_csr_mode();
    core.write_csr_as_machine(virtualization::VSTVAL, 0xDEAD_BEEF)
        .unwrap();
    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::TrapEntered(_)),
        "expected TrapEntered, got {outcome:?}, scause={:#x}, mcause={:#x}",
        core.read_csr_as_machine(supervisor::SCAUSE).unwrap(),
        core.read_csr_as_machine(machine::MCAUSE).unwrap(),
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        2
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSTVAL).unwrap(),
        0x6101
    );

    // 5c. Misaligned AMO in VS-mode -> VS-mode writes vstval = misaligned address.
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().pc = BASE + 0x3008;
    core.state_mut().regs[1] = BASE + 0x4002;
    core.state_mut().sync_csr_mode();
    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::TrapEntered(_)),
        "expected TrapEntered, got {outcome:?}, scause={:#x}, mcause={:#x}",
        core.read_csr_as_machine(supervisor::SCAUSE).unwrap(),
        core.read_csr_as_machine(machine::MCAUSE).unwrap(),
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        6
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSTVAL).unwrap(),
        BASE + 0x4002
    );

    // 5d. Shvstvecd Vectored mode (mode=1) for delegated VS interrupt (VSSI -> VS cause 1 -> BASE + 4).
    core.write_csr_as_machine(machine::MIE, 1 << 2).unwrap();
    core.write_csr_as_machine(hypervisor::HIDELEG, 1 << 2)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HVIP, 1 << 2).unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, crate::csr::mstatus::SIE)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut().pc = BASE + 0x3010;
    core.state_mut().sync_csr_mode();
    let outcome = core.step_outcome();
    assert!(
        matches!(outcome, StepOutcome::TrapEntered(_)),
        "expected TrapEntered, got {outcome:?}, scause={:#x}, mcause={:#x}",
        core.read_csr_as_machine(supervisor::SCAUSE).unwrap(),
        core.read_csr_as_machine(machine::MCAUSE).unwrap(),
    );
    assert_eq!(
        core.read_csr_as_machine(virtualization::VSCAUSE).unwrap(),
        (1u64 << 63) | 1
    );
    assert_eq!(core.state().pc, vs_handler + 4);

    // 6. Standalone CsrFile::set_hypervisor must not leak ssstateen/sscofpmf override provenance.
    let mut csr_on = crate::csr::CsrFile::new(0);
    csr_on.set_hypervisor(true);
    csr_on.set_isa(IsaProfile::Rva23S64);
    assert_eq!((csr_on.ssstateen(), csr_on.sscofpmf()), (true, true));
    let mut csr_off = crate::csr::CsrFile::new(0);
    csr_off.set_hypervisor(false);
    csr_off.set_isa(IsaProfile::Rva23S64);
    assert_eq!((csr_off.ssstateen(), csr_off.sscofpmf()), (true, true));
    assert!(!csr_off.hypervisor());
}

#[test]
fn hfence_gvma_gstage_superpages_backing_vs_pt() {
    const LARGE_RAM: usize = 0x80_0000; // 8 MiB: covers 0x8000_0000..0x8080_0000
    const G_ROOT: u64 = BASE + 0x1_0000;
    const G_L1: u64 = BASE + 0x1_4000;
    const G_L0_NAPOT: u64 = BASE + 0x1_5000;
    const DATA_PA: u64 = BASE + 0x4_0000;
    const DATA_VAL: u64 = 0xDEAD_BEEF_CAFE_BABE;
    const HOST_ROOT: u64 = BASE + 0x2_0000;

    // 2 MiB G-stage superpage (G_L1[1]: GPA 0x8020_0000..0x8040_0000 -> HPA 0x8020_0000..0x8040_0000)
    const VS_2M_ROOT: u64 = BASE + 0x20_4000;
    const VS_2M_L1: u64 = BASE + 0x20_5000;
    const VS_2M_L0: u64 = BASE + 0x20_6000;

    // 64 KiB SvNapot G-stage leaf (G_L0_NAPOT[0x10..0x20]: GPA 0x8041_0000..0x8042_0000)
    const VS_N_ROOT: u64 = BASE + 0x41_4000;
    const VS_N_L1: u64 = BASE + 0x41_5000;
    const VS_N_L0: u64 = BASE + 0x41_6000;

    // 1 GiB G-stage gigapage (G_ROOT[0]: GPA 0x0000_0000..0x4000_0000 -> HPA 0x8000_0000..0xC000_0000)
    const VS_1G_ROOT_GPA: u64 = 0x0060_4000;
    const VS_1G_L1_GPA: u64 = 0x0060_5000;
    const VS_1G_L0_GPA: u64 = 0x0060_6000;
    const VS_1G_ROOT_HPA: u64 = BASE + 0x60_4000;
    const VS_1G_L1_HPA: u64 = BASE + 0x60_5000;
    const VS_1G_L0_HPA: u64 = BASE + 0x60_6000;

    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23S64, LARGE_RAM);
    mem.lock()
        .unwrap()
        .write_dword(DATA_PA - BASE, DATA_VAL)
        .unwrap();

    // Host Sv39 1 GiB identity leaf for HS code execution.
    write_pte(
        &mem,
        HOST_ROOT + 2 * 8,
        pte_leaf(BASE, PTE_R | PTE_W | PTE_X | PTE_A | PTE_D),
    );

    // G-stage Sv39x4:
    // - G_ROOT[0] -> 1 GiB leaf mapping GPA 0x0000_0000..0x4000_0000 -> BASE (0x8000_0000..)
    // - G_ROOT[2] -> G_L1
    // - G_L1[0]   -> 2 MiB leaf mapping GPA 0x8000_0000..0x8020_0000 -> BASE (code + DATA_PA)
    // - G_L1[1]   -> 2 MiB leaf mapping GPA 0x8020_0000..0x8040_0000 -> BASE + 0x20_0000 (VS_2M PTs)
    // - G_L1[2]   -> G_L0_NAPOT (covers GPA 0x8040_0000..0x8060_0000)
    // - G_L0_NAPOT[0x10..0x20] -> 64 KiB SvNapot leaf (GPA 0x8041_0000..0x8042_0000, VS_N PTs)
    // - G_L0_NAPOT[0x20]       -> 4 KiB neighbor leaf (GPA 0x8042_0000)
    write_pte(
        &mem,
        G_ROOT,
        pte_leaf(BASE, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
    );
    write_pte(&mem, G_ROOT + 2 * 8, pte_branch(G_L1));
    write_pte(
        &mem,
        G_L1,
        pte_leaf(BASE, PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D),
    );
    write_pte(
        &mem,
        G_L1 + 8,
        pte_leaf(BASE + 0x20_0000, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
    );
    write_pte(&mem, G_L1 + 2 * 8, pte_branch(G_L0_NAPOT));
    let napot_pte = pte_leaf(
        BASE + 0x41_8000,
        PTE_R | PTE_W | PTE_U | PTE_A | PTE_D | PTE_NAPOT,
    );
    for idx in 0x10usize..0x20 {
        write_pte(&mem, G_L0_NAPOT + (idx as u64) * 8, napot_pte);
    }
    write_pte(
        &mem,
        G_L0_NAPOT + 0x20 * 8,
        pte_leaf(BASE + 0x42_0000, PTE_R | PTE_W | PTE_U | PTE_A | PTE_D),
    );

    // Three VS-stage page-table trees all mapping VA 0x8000_0000 -> GPA 0x8000_0000 (2 MiB X|R)
    // and VA 0x1_0000 -> GPA DATA_PA (4 KiB R|W, inside G_L1[0] — NOT in the VS PT's G-stage leaf).
    let setup_vs_tree = |root_hpa: u64, l1_hpa: u64, l0_hpa: u64, l1_gpa: u64, l0_gpa: u64| {
        write_pte(
            &mem,
            root_hpa + 2 * 8,
            pte_leaf(BASE, PTE_R | PTE_X | PTE_A | PTE_D),
        );
        write_pte(&mem, root_hpa, pte_branch(l1_gpa));
        write_pte(&mem, l1_hpa, pte_branch(l0_gpa));
        write_pte(
            &mem,
            l0_hpa + 16 * 8,
            pte_leaf(DATA_PA, PTE_R | PTE_W | PTE_A | PTE_D),
        );
    };
    setup_vs_tree(VS_2M_ROOT, VS_2M_L1, VS_2M_L0, VS_2M_L1, VS_2M_L0);
    setup_vs_tree(VS_N_ROOT, VS_N_L1, VS_N_L0, VS_N_L1, VS_N_L0);
    setup_vs_tree(
        VS_1G_ROOT_HPA,
        VS_1G_L1_HPA,
        VS_1G_L0_HPA,
        VS_1G_L1_GPA,
        VS_1G_L0_GPA,
    );

    // Program at BASE:
    // +0x00: ld x5, 0(x6)        (0x0003_3283)
    // +0x04: hfence.gvma x7, x8  (0x6283_8073)
    write_insn(&mem, BASE, 0x0003_3283);
    write_insn(&mem, BASE + 0x04, 0x6283_8073);

    core.write_csr_as_machine(supervisor::SATP, satp_val(8, HOST_ROOT))
        .unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, hgatp_val(8, 1, G_ROOT))
        .unwrap();
    let gen_after_setup = mem.lock().unwrap().write_generation();

    let run_guest_load = |core: &mut RiscvCore| {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = true;
        core.state_mut().sync_csr_mode();
        core.state_mut().pc = BASE;
        core.state_mut().regs[5] = 0;
        core.state_mut().regs[6] = 0x1_0000;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[5], DATA_VAL);
    };
    let run_hfence = |core: &mut RiscvCore, gpa: u64, vmid: u64| {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = false;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[7] = gpa >> 2;
        core.state_mut().regs[8] = vmid;
        core.state_mut().pc = BASE + 0x04;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
    };

    let cases: &[(&str, u64, &[u64], &[u64])] = &[
        (
            "2m_superpage",
            VS_2M_ROOT,
            &[0x8040_0000, 0x8060_0000],
            &[0x8020_0000, 0x8020_1000, 0x8020_5000],
        ),
        (
            "svnapot_64k",
            VS_N_ROOT,
            &[0x8040_F000, 0x8042_0000],
            &[0x8041_0000, 0x8041_9000, 0x8041_5000],
        ),
        (
            "1g_gigapage",
            VS_1G_ROOT_GPA,
            &[0x4000_0000],
            &[0x0000_0000, 0x2000_0000, 0x0060_5000],
        ),
    ];

    for &(label, vs_root, unrelated_gpas, matching_gpas) in cases {
        core.write_csr_as_machine(virtualization::VSATP, satp_val(8, vs_root))
            .unwrap();
        // Warm once, then verify the second guest load hits SoftwareTlb.
        run_guest_load(&mut core);
        let warm = core.software_tlb.as_ref().unwrap().stats();
        run_guest_load(&mut core);
        let hit = core.software_tlb.as_ref().unwrap().stats();
        assert_eq!(hit.misses, warm.misses, "{label}: warm hit missed");
        assert!(
            hit.hits >= warm.hits + 2,
            "{label}: expected fetch+data hits"
        );

        // Wrong VMID must not evict VMID=1 entries.
        run_hfence(&mut core, matching_gpas[0], 2);
        let after_wrong_vmid = core.software_tlb.as_ref().unwrap().stats();
        run_guest_load(&mut core);
        assert_eq!(
            core.software_tlb.as_ref().unwrap().stats().misses,
            after_wrong_vmid.misses,
            "{label}: wrong-VMID hfence.gvma evicted VMID=1 entry"
        );

        // Unrelated GPAs outside the VS-PT G-stage leaf must not over-invalidate.
        for &gpa in unrelated_gpas {
            run_hfence(&mut core, gpa, 1);
            let after_unrelated = core.software_tlb.as_ref().unwrap().stats();
            run_guest_load(&mut core);
            assert_eq!(
                core.software_tlb.as_ref().unwrap().stats().misses,
                after_unrelated.misses,
                "{label}: unrelated hfence.gvma({gpa:#x}) over-invalidated entry"
            );
        }

        // Base, interior non-PTE, and exact PTE GPAs within the leaf must all invalidate.
        for &gpa in matching_gpas {
            run_guest_load(&mut core);
            run_hfence(&mut core, gpa, 1);
            let misses_before = core.software_tlb.as_ref().unwrap().stats().misses;
            run_guest_load(&mut core);
            assert!(
                core.software_tlb.as_ref().unwrap().stats().misses > misses_before,
                "{label}: hfence.gvma({gpa:#x}) failed to invalidate VS-PT entry"
            );
        }
    }

    assert_eq!(
        mem.lock().unwrap().write_generation(),
        gen_after_setup,
        "zero RAM writes must occur during fence checks so PT-write snooping cannot mask bugs"
    );
}

#[test]
fn hfence_gvma_bare_gstage_preserves_vs_pt_gpa_tracking() {
    const VS_ROOT: u64 = BASE + 0x2_0000;
    const VS_L1: u64 = BASE + 0x2_2000;
    const VS_L0: u64 = BASE + 0x2_4000;
    const DATA_PA: u64 = BASE + 0x4_0000;
    const DATA_VAL: u64 = 0xCAFE_F00D_1234_5678;

    let (mut core, mem) = new_h_core_with_ram(IsaProfile::Rva23S64, RAM_SIZE);
    mem.lock()
        .unwrap()
        .write_dword(DATA_PA - BASE, DATA_VAL)
        .unwrap();

    // VS-stage Sv39 maps VA 0x8000_0000 -> 0x8000_0000 (1 GiB R|X) and VA 0x1_0000 -> DATA_PA (4 KiB R|W).
    write_pte(
        &mem,
        VS_ROOT + 2 * 8,
        pte_leaf(BASE, PTE_R | PTE_X | PTE_A | PTE_D),
    );
    write_pte(&mem, VS_ROOT, pte_branch(VS_L1));
    write_pte(&mem, VS_L1, pte_branch(VS_L0));
    write_pte(
        &mem,
        VS_L0 + 16 * 8,
        pte_leaf(DATA_PA, PTE_R | PTE_W | PTE_A | PTE_D),
    );

    // +0x00: ld x5, 0(x6)       (0x0003_3283)
    // +0x04: hfence.gvma x7, x0 (0x6203_8073)
    write_insn(&mem, BASE, 0x0003_3283);
    write_insn(&mem, BASE + 0x04, 0x6203_8073);

    core.write_csr_as_machine(supervisor::SATP, 0).unwrap();
    core.write_csr_as_machine(hypervisor::HGATP, 0).unwrap(); // G-stage Bare
    core.write_csr_as_machine(virtualization::VSATP, satp_val(8, VS_ROOT))
        .unwrap();
    let gen_after_setup = mem.lock().unwrap().write_generation();

    let run_guest_load = |core: &mut RiscvCore| {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = true;
        core.state_mut().sync_csr_mode();
        core.state_mut().pc = BASE;
        core.state_mut().regs[5] = 0;
        core.state_mut().regs[6] = 0x1_0000;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        assert_eq!(core.state().regs[5], DATA_VAL);
    };
    let run_hfence = |core: &mut RiscvCore, gpa: u64| {
        core.state_mut().privilege = PrivilegeMode::Supervisor;
        core.state_mut().virtualized = false;
        core.state_mut().sync_csr_mode();
        core.state_mut().regs[7] = gpa >> 2;
        core.state_mut().pc = BASE + 0x04;
        assert!(matches!(
            core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
    };

    // Warm TLB and confirm subsequent guest load hits.
    run_guest_load(&mut core);
    let warm = core.software_tlb.as_ref().unwrap().stats();
    run_guest_load(&mut core);
    let hit = core.software_tlb.as_ref().unwrap().stats();
    assert_eq!(hit.misses, warm.misses);
    assert!(hit.hits >= warm.hits + 2);

    // Adjacent 4 KiB pages must NOT evict the cached entry (shift=0 exact 4 KiB match).
    for adj_gpa in [VS_L0 - 0x1000, VS_L0 + 0x1000] {
        run_hfence(&mut core, adj_gpa);
        let after_adj = core.software_tlb.as_ref().unwrap().stats();
        run_guest_load(&mut core);
        assert_eq!(
            core.software_tlb.as_ref().unwrap().stats().misses,
            after_adj.misses,
            "adjacent hfence.gvma({adj_gpa:#x}) over-invalidated Bare G-stage entry"
        );
    }

    // Exact VS-PT GPA (VS_L0) MUST evict the cached entry.
    run_hfence(&mut core, VS_L0);
    let misses_before = core.software_tlb.as_ref().unwrap().stats().misses;
    run_guest_load(&mut core);
    assert!(
        core.software_tlb.as_ref().unwrap().stats().misses > misses_before,
        "hfence.gvma({VS_L0:#x}) failed to invalidate Bare G-stage VS-PT entry"
    );

    assert_eq!(
        mem.lock().unwrap().write_generation(),
        gen_after_setup,
        "zero RAM writes must occur during fence checks"
    );
}
