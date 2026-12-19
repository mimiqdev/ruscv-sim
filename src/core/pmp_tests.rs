use super::*;
use crate::core::{CoreState, ExceptionCause, RiscvCore, StepOutcome, Trap};
use crate::csr::{machine, pmpcfg, supervisor, CsrError, CsrFile, PMPADDR_MASK};
use crate::elf::LoadImage;
use crate::isa::{InvalidPmpEntriesError, IsaProfile, MaxPagingMode, PmpEntries};
use crate::machine::{Machine, MachineConfig, OwnedMachine, PlatformKind};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::flags;
use crate::physical::{NativeRamBackend, PhysicalAccessKind, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const BASE: u64 = 0x8000_0000;

fn pmpaddr(i: u16) -> u16 {
    machine::PMPADDR0 + i
}

fn encode_napot(base: u64, size: u64) -> u64 {
    assert!(size >= 8 && size.is_power_of_two() && base.is_multiple_of(size));
    (base >> 2) | ((size >> 3) - 1)
}

fn jal_zero(offset: i32) -> u32 {
    let imm = offset as u32;
    let bit20 = ((imm >> 20) & 1) << 31;
    let bits10_1 = ((imm >> 1) & 0x3FF) << 21;
    let bit11 = ((imm >> 11) & 1) << 20;
    let bits19_12 = ((imm >> 12) & 0xFF) << 12;
    bit20 | bits10_1 | bit11 | bits19_12 | 0x6F
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x13
}

fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x13
}

fn li32(rd: u32, val: u64) -> [u32; 4] {
    let v = val as u32;
    let lo = ((v as i32) << 20) >> 20;
    let hi = (v.wrapping_sub(lo as u32)) >> 12;
    [
        lui(rd, hi),
        addi(rd, rd, lo),
        slli(rd, rd, 32),
        srli(rd, rd, 32),
    ]
}

fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
}

fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x03
}

fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    (((imm >> 5) & 0x7F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b011 << 12)
        | ((imm & 0x1F) << 7)
        | 0x23
}

fn bne(rs1: u32, rs2: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = ((imm >> 12) & 1) << 31;
    let b10_5 = ((imm >> 5) & 0x3F) << 25;
    let b4_1 = ((imm >> 1) & 0xF) << 8;
    let b11 = ((imm >> 11) & 1) << 7;
    b12 | b10_5 | (rs2 << 20) | (rs1 << 15) | (0b001 << 12) | b4_1 | b11 | 0x63
}

fn csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((u32::from(csr)) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
}

fn mret_insn() -> u32 {
    0x3020_0073
}

fn cbo_zero(rs1: u32) -> u32 {
    (0x004u32 << 20) | (rs1 << 15) | (0b010 << 12) | 0x0F
}

fn cbo_inval(rs1: u32) -> u32 {
    (rs1 << 15) | (0b010 << 12) | 0x0F
}

fn new_bare_pmp_core(ram_size: usize) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), BASE, ram_size),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), BASE, ram_size),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data)
        .with_pmp_entries(PmpEntries::Sixteen);
    core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    core.set_ram_window(BASE, ram_size);
    core.set_physical_storage_alignment(BASE, ram_size);
    core.reset(BASE, 0);
    (core, ram)
}

#[test]
fn pmp_entries_validation_rejects_illegal_counts() {
    assert_eq!(PmpEntries::from_count(0), Ok(PmpEntries::Disabled));
    assert_eq!(PmpEntries::from_count(16), Ok(PmpEntries::Sixteen));
    for bad in [1u8, 2, 4, 8, 15, 17, 32, 64, 255] {
        assert_eq!(PmpEntries::try_from(bad), Err(InvalidPmpEntriesError(bad)));
    }
    assert_eq!(PmpEntries::parse("0"), Some(PmpEntries::Disabled));
    assert_eq!(PmpEntries::parse("16"), Some(PmpEntries::Sixteen));
    assert_eq!(PmpEntries::parse("64"), None);
    assert_eq!(PmpEntries::parse("8"), None);
}

#[test]
fn pmp_csrs_enforce_warl_locking_ro_zero_odd_illegal_and_reset() {
    let mut csr = CsrFile::new(0);
    csr.set_pmp_entries(PmpEntries::Sixteen);

    // Odd pmpcfg1..pmpcfg15 remain illegal on RV64.
    for addr in (0x3A1u16..=0x3AF).step_by(2) {
        assert_eq!(csr.read(addr), Err(CsrError::InvalidAddress(addr)));
        assert_eq!(csr.write(addr, 1), Err(CsrError::InvalidAddress(addr)));
    }

    // Unimplemented even pmpcfg4..14 and pmpaddr16..63 remain read-only zero.
    for addr in (0x3A4u16..=0x3AE).step_by(2) {
        csr.write(addr, u64::MAX).unwrap();
        assert_eq!(csr.read(addr).unwrap(), 0);
    }
    for addr in 0x3C0u16..=0x3EF {
        csr.write(addr, u64::MAX).unwrap();
        assert_eq!(csr.read(addr).unwrap(), 0);
    }

    // pmpaddr0..15 mask bits [63:54] to 0 (PHYS_ADDR_WIDTH = 56).
    for i in 0..16u16 {
        let addr = pmpaddr(i);
        let epoch_before = csr.translation_epoch();
        csr.write(addr, u64::MAX).unwrap();
        assert_eq!(csr.read(addr).unwrap(), PMPADDR_MASK);
        assert!(csr.translation_epoch() > epoch_before);
        assert!(csr.take_fast_cache_invalidation());
    }

    // Clear pmpaddr0..15 back to 0.
    for i in 0..16u16 {
        csr.write(pmpaddr(i), 0).unwrap();
    }
    let _ = csr.take_fast_cache_invalidation();

    // Reserved bits [6:5] clear to 0, and reserved R=0,W=1 clears W to 0.
    let e0 = u64::from(pmpcfg::RESERVED | pmpcfg::W | pmpcfg::X | pmpcfg::A_NAPOT); // R=0,W=1,X=1 -> X=1,W=0,R=0
    let e1 = u64::from(pmpcfg::RESERVED | pmpcfg::W); // R=0,W=1,X=0 -> 0
    let e2 = u64::from(pmpcfg::R | pmpcfg::W | pmpcfg::A_NA4);
    csr.write(machine::PMPCFG0, e0 | (e1 << 8) | (e2 << 16))
        .unwrap();
    let cfg0 = csr.read(machine::PMPCFG0).unwrap();
    assert_eq!(
        (cfg0 & 0xFF) as u8,
        pmpcfg::X | pmpcfg::A_NAPOT,
        "R=0,W=1 must clear W while clearing reserved bits [6:5]"
    );
    assert_eq!(((cfg0 >> 8) & 0xFF) as u8, 0);
    assert_eq!(
        ((cfg0 >> 16) & 0xFF) as u8,
        pmpcfg::R | pmpcfg::W | pmpcfg::A_NA4
    );

    // Lock bit L=1 locks pmpcfg[i], pmpaddr[i], and when A==TOR also pmpaddr[i-1].
    csr.write(pmpaddr(0), 0x100).unwrap();
    csr.write(pmpaddr(1), 0x200).unwrap();
    csr.write(pmpaddr(2), 0x300).unwrap();
    // Entry 1: L=1, TOR, R; Entry 2: L=1, NAPOT, R.
    let lock_tor_e1 = u64::from(pmpcfg::L | pmpcfg::A_TOR | pmpcfg::R) << 8;
    let lock_napot_e2 = u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R) << 16;
    csr.write(machine::PMPCFG0, lock_tor_e1 | lock_napot_e2)
        .unwrap();

    // Entry 0 is unlocked, so pmpcfg0 byte 0 can change, but entry 1 & 2 cannot, and pmpaddr0 is locked by entry 1 TOR!
    csr.write(pmpaddr(0), 0x999).unwrap();
    csr.write(pmpaddr(1), 0x999).unwrap();
    csr.write(pmpaddr(2), 0x999).unwrap();
    assert_eq!(csr.read(pmpaddr(0)).unwrap(), 0x100);
    assert_eq!(csr.read(pmpaddr(1)).unwrap(), 0x200);
    assert_eq!(csr.read(pmpaddr(2)).unwrap(), 0x300);

    // Entry 3 (unlocked) can still write pmpaddr3, and pmpcfg0 byte 0 (unlocked) can still update.
    csr.write(pmpaddr(3), 0x400).unwrap();
    assert_eq!(csr.read(pmpaddr(3)).unwrap(), 0x400);
    csr.write(machine::PMPCFG0, u64::from(pmpcfg::R | pmpcfg::A_NA4))
        .unwrap();
    let after_cfg0 = csr.read(machine::PMPCFG0).unwrap();
    assert_eq!((after_cfg0 & 0xFF) as u8, pmpcfg::R | pmpcfg::A_NA4);
    assert_eq!(
        ((after_cfg0 >> 8) & 0xFF) as u8,
        pmpcfg::L | pmpcfg::A_TOR | pmpcfg::R
    );
    assert_eq!(
        ((after_cfg0 >> 16) & 0xFF) as u8,
        pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R
    );

    // Also test entry 8..15 via pmpcfg2 and pmpaddr15 lock.
    csr.write(pmpaddr(15), 0x555).unwrap();
    csr.write(
        machine::PMPCFG2,
        u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R) << (7 * 8),
    )
    .unwrap();
    csr.write(pmpaddr(15), 0x777).unwrap();
    assert_eq!(csr.read(pmpaddr(15)).unwrap(), 0x555);

    // Reset clears all pmpcfg* (including L bits) and pmpaddr* while preserving pmp_entries == 16.
    csr.reset();
    assert_eq!(csr.pmp_entries(), PmpEntries::Sixteen);
    assert_eq!(csr.read(machine::PMPCFG0).unwrap(), 0);
    assert_eq!(csr.read(machine::PMPCFG2).unwrap(), 0);
    for i in 0..16u16 {
        assert_eq!(csr.read(pmpaddr(i)).unwrap(), 0);
    }
    csr.write(pmpaddr(0), 0x123).unwrap();
    assert_eq!(csr.read(pmpaddr(0)).unwrap(), 0x123);
}

#[test]
fn pmp_matching_modes_priority_partial_overlap_and_uniform_page_query() {
    let mut bank = PmpBank::default();

    // Entry 0: OFF (ignored even with nonzero addr)
    bank.addr[0] = 0x100;
    bank.cfg[0] = u64::from(pmpcfg::R | pmpcfg::W | pmpcfg::X);

    // Entry 1: TOR [0x100<<2, 0x200<<2) = [0x400, 0x800) with R only (L=0)
    bank.addr[1] = 0x200;
    bank.cfg[0] |= u64::from(pmpcfg::A_TOR | pmpcfg::R) << 8;

    // Entry 2: TOR with base >= top (0x200 >= 0x150) -> matches nothing
    bank.addr[2] = 0x150;
    bank.cfg[0] |= u64::from(pmpcfg::A_TOR | pmpcfg::R | pmpcfg::W) << 16;

    // Entry 3: NA4 at 0x1000..0x1004, L=1, RWX
    bank.addr[3] = 0x1000 >> 2;
    bank.cfg[0] |= u64::from(pmpcfg::L | pmpcfg::A_NA4 | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 24;

    // Entry 4: NAPOT covering [0x1000, 0x2000) (4 KiB), L=1, R only (overlapped by entry 3 at 0x1000..0x1004!)
    bank.addr[4] = encode_napot(0x1000, 4096);
    bank.cfg[0] |= u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R) << 32;

    // Entry 15: Full 56-bit NAPOT background [0, 2^57), L=0, RWX
    bank.addr[15] = PMPADDR_MASK;
    bank.cfg[1] |= u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << (7 * 8);

    // Entry 1 TOR matches [0x400, 0x800) in S-mode for R only.
    assert!(check_pmp_access(
        &bank,
        0x400,
        4,
        PhysicalAccessKind::DataRead,
        PrivilegeMode::Supervisor
    )
    .is_ok());
    assert!(check_pmp_access(
        &bank,
        0x400,
        4,
        PhysicalAccessKind::DataWrite,
        PrivilegeMode::Supervisor
    )
    .is_err());

    // Partial overlap at [0x7FC, 0x804) fails even in M-mode with L=0!
    assert!(check_pmp_access(
        &bank,
        0x7FC,
        8,
        PhysicalAccessKind::DataRead,
        PrivilegeMode::Machine
    )
    .is_err());
    assert!(check_pmp_access(
        &bank,
        0x7FC,
        8,
        PhysicalAccessKind::DataRead,
        PrivilegeMode::Supervisor
    )
    .is_err());

    // Priority: entry 3 (NA4 RWX) wins over entry 4 (NAPOT R) on [0x1000, 0x1004).
    assert!(check_pmp_access(
        &bank,
        0x1000,
        4,
        PhysicalAccessKind::DataWrite,
        PrivilegeMode::Supervisor
    )
    .is_ok());
    // Crossing [0x1002, 0x1006) hits entry 3 first and fails partial-match!
    assert!(check_pmp_access(
        &bank,
        0x1002,
        4,
        PhysicalAccessKind::DataRead,
        PrivilegeMode::Supervisor
    )
    .is_err());
    // [0x1004, 0x1008) hits entry 4 (R only, L=1) -> denied for write even in M-mode.
    assert!(check_pmp_access(
        &bank,
        0x1004,
        4,
        PhysicalAccessKind::DataWrite,
        PrivilegeMode::Machine
    )
    .is_err());

    // Full 56-bit NAPOT background covers high physical address (e.g. 0x00FF_FFFF_FFFF_F000).
    assert!(check_pmp_access(
        &bank,
        0x00FF_FFFF_FFFF_F000,
        8,
        PhysicalAccessKind::DataWrite,
        PrivilegeMode::User
    )
    .is_ok());

    // Uniform page queries:
    assert_eq!(
        pmp_uniform_page_perms(&bank, 0x0000, PrivilegeMode::Supervisor),
        None
    );
    assert_eq!(
        pmp_uniform_page_perms(&bank, 0x1000, PrivilegeMode::Supervisor),
        None
    );
    assert_eq!(
        pmp_uniform_page_perms(&bank, 0x2000, PrivilegeMode::Supervisor),
        Some(PmpPagePerms::ALL)
    );
    bank.cfg[1] = 0;
    assert_eq!(
        pmp_uniform_page_perms(&bank, 0x2000, PrivilegeMode::Machine),
        Some(PmpPagePerms::ALL)
    );
    assert_eq!(
        pmp_uniform_page_perms(&bank, 0x2000, PrivilegeMode::Supervisor),
        Some(PmpPagePerms::NONE)
    );
}

#[test]
fn pmp_enforces_mprv_data_privilege_and_cbo_permissions() {
    let (mut core, ram) = new_bare_pmp_core(0x4000);
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, ld(5, 10, 0)).unwrap();
        mem.write_word(0x04, sd(6, 10, 0)).unwrap();
        mem.write_word(0x08, cbo_inval(10)).unwrap();
        mem.write_word(0x0C, cbo_zero(10)).unwrap();
        mem.write_dword(0x2000, 0xCAFE_BABE_1234_5678).unwrap();
    }

    // Entry 0: code page BASE..BASE+4K (L=1, RX)
    // Entry 1: data page BASE+0x2000..BASE+0x3000 (L=0, R only)
    core.write_csr(pmpaddr(0), encode_napot(BASE, 4096))
        .unwrap();
    core.write_csr(pmpaddr(1), encode_napot(BASE + 0x2000, 4096))
        .unwrap();
    let cfg = u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R) << 8);
    core.write_csr(machine::PMPCFG0, cfg).unwrap();

    // M-mode with MPRV=1, MPP=S: data accesses check S-mode PMP (R allowed, W denied)!
    let mprv_s = (1u64 << 17) | (1u64 << 11);
    core.write_csr(machine::MSTATUS, mprv_s).unwrap();
    core.state_mut().regs[10] = BASE + 0x2000;

    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0xCAFE_BABE_1234_5678);

    // Store denied by S-mode PMP (W=0) under MPRV=1, MPP=S.
    core.state_mut().pc = BASE + 0x04;
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, BASE + 0x2000);
        }
        other => panic!("expected StoreAccessFault under MPRV=1, got {other:?}"),
    }

    // Back to M-mode MPRV=0, L=1 on entry 1 (R only) -> cbo.inval allowed (R=1), cbo.zero denied (W=0).
    core.write_csr(machine::MSTATUS, 0).unwrap();
    core.write_csr(
        machine::PMPCFG0,
        u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X)
            | (u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R) << 8),
    )
    .unwrap();
    core.state_mut().pc = BASE + 0x08;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    core.state_mut().pc = BASE + 0x0C;
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, BASE + 0x2000);
        }
        other => panic!("expected StoreAccessFault for cbo.zero on W=0 PMP, got {other:?}"),
    }
}

#[test]
fn pmp_checks_implicit_pte_walk_with_supervisor_privilege() {
    const RAM_SIZE: usize = 0x8000;
    const ROOT_PT: u64 = BASE + 0x2000;
    const DATA_PA: u64 = BASE + 0x4000;

    let (mut core, ram) = new_bare_pmp_core(RAM_SIZE);
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, ld(5, 10, 0)).unwrap();
        mem.write_word(0x04, sd(6, 10, 0)).unwrap();
        let root_pte = ((BASE + 0x3000) >> 12) << 10 | flags::V;
        let l1_pte = ((BASE + 0x5000) >> 12) << 10 | flags::V;
        // Leaf PTE at L0[4] with A=0, D=0 so step-9 A/D update requires PTE write.
        let leaf_pte = (DATA_PA >> 12) << 10 | flags::V | flags::R | flags::W | flags::U;
        mem.write_dword(0x2000, root_pte).unwrap();
        mem.write_dword(0x3000, l1_pte).unwrap();
        mem.write_dword(0x5000 + 4 * 8, leaf_pte).unwrap();
        mem.write_dword(0x4000, 0x1122_3344_5566_7788).unwrap();
    }

    let satp_val = (8u64 << 60) | (ROOT_PT >> 12);
    core.write_csr(supervisor::SATP, satp_val).unwrap();

    core.write_csr(pmpaddr(0), encode_napot(BASE + 0x5000, 4096))
        .unwrap();
    core.write_csr(pmpaddr(1), encode_napot(ROOT_PT, 8192))
        .unwrap();
    core.write_csr(pmpaddr(2), encode_napot(DATA_PA, 4096))
        .unwrap();
    core.write_csr(pmpaddr(3), encode_napot(BASE, RAM_SIZE as u64))
        .unwrap();
    let cfg = u64::from(pmpcfg::A_NAPOT | pmpcfg::R)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R) << 8)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W) << 16)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 24);
    core.write_csr(machine::PMPCFG0, cfg).unwrap();

    // Execute in M-mode with MPRV=1, MPP=User (implicit PTE checks still use Supervisor!).
    core.write_csr(machine::MSTATUS, 1u64 << 17).unwrap();
    core.state_mut().regs[10] = 0x4000;
    core.state_mut().pc = BASE;

    // Step-9 A/D write to L0_PT (R-only in S-mode PMP) must raise LoadAccessFault.
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
        }
        other => panic!(
            "expected LoadAccessFault when implicit A/D write hits R-only PMP, got {other:?}"
        ),
    }

    // Grant W on entry 0 -> A/D update succeeds and load completes.
    // Restore MSTATUS (MPRV=1, MPP=User) since the trap above set MPP=Machine.
    let cfg_rw = (cfg & !0xFF) | u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W);
    core.write_csr(machine::PMPCFG0, cfg_rw).unwrap();
    core.write_csr(machine::MSTATUS, 1u64 << 17).unwrap();
    core.state_mut().pc = BASE;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1122_3344_5566_7788);

    // Deny R on entry 0 -> implicit PTE read in S-mode must raise LoadAccessFault.
    core.invalidate_tlb();
    let cfg_none = cfg & !0xFF;
    core.write_csr(machine::PMPCFG0, cfg_none | u64::from(pmpcfg::A_NAPOT))
        .unwrap();
    core.write_csr(machine::MSTATUS, 1u64 << 17).unwrap();
    core.state_mut().pc = BASE;
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
        }
        other => {
            panic!("expected LoadAccessFault when implicit PTE read hits 000 PMP, got {other:?}")
        }
    }
}

#[test]
fn fast_batch_preserves_performance_on_uniform_pages_and_parity_on_subpage_and_dynamic_pmp() {
    const RAM_SIZE: usize = 0x10000;
    const TOHOST_PA: u64 = BASE + 0x1800;

    let mut setup_code = Vec::new();
    // mtvec = BASE + 0x1400
    setup_code.extend_from_slice(&li32(5, BASE + 0x1400));
    setup_code.push(csrrw(0, machine::MTVEC, 5));

    // Entry 0: NAPOT 4K at BASE (L=1, RX)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE, 4096)));
    setup_code.push(csrrw(0, pmpaddr(0), 5));

    // Entry 1: NAPOT 4K at BASE + 0x2000 (L=1, RW)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x2000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(1), 5));

    // Entry 2: NA4 at BASE + 0x3000 (L=1, R)
    setup_code.extend_from_slice(&li32(5, (BASE + 0x3000) >> 2));
    setup_code.push(csrrw(0, pmpaddr(2), 5));

    // Entry 3: NAPOT 4K at BASE + 0x3000 (L=1, RW)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x3000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(3), 5));

    // Entry 4: NAPOT 4K at BASE + 0x1000 (L=1, RWX)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x1000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(4), 5));

    // Entry 5: NAPOT 4K at BASE + 0x4000 (unlocked initially, RWX; dynamically updated to L=1 R-only later)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x4000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(5), 5));

    // Load pmpcfg0 from BASE + 0x200 and write pmpcfg0
    setup_code.extend_from_slice(&li32(5, BASE + 0x200));
    setup_code.push(ld(6, 5, 0));
    setup_code.push(csrrw(0, machine::PMPCFG0, 6));

    // Jump to BASE + 0x1000
    setup_code.push(jal_zero(
        (BASE + 0x1000 - (BASE + (setup_code.len() as u64) * 4)) as i32,
    ));

    let mut ram_bytes = vec![0u8; RAM_SIZE];
    for (i, w) in setup_code.iter().enumerate() {
        ram_bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let cfg_val = u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X)
        | (u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W) << 8)
        | (u64::from(pmpcfg::L | pmpcfg::A_NA4 | pmpcfg::R) << 16)
        | (u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W) << 24)
        | (u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 32)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 40);
    ram_bytes[0x200..0x208].copy_from_slice(&cfg_val.to_le_bytes());

    let cfg_val_e5_ro =
        (cfg_val & !(0xFFu64 << 40)) | (u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R) << 40);
    ram_bytes[0x208..0x210].copy_from_slice(&cfg_val_e5_ro.to_le_bytes());

    ram_bytes[0x3000..0x3008].copy_from_slice(&0x1234u64.to_le_bytes());
    ram_bytes[0x3008..0x3010].copy_from_slice(&0x5678u64.to_le_bytes());
    ram_bytes[0x4000..0x4008].copy_from_slice(&0xABCDu64.to_le_bytes());

    // Code at BASE + 0x1000:
    let mut loop_code = Vec::new();
    loop_code.extend_from_slice(&li32(10, BASE + 0x2000));
    loop_code.push(addi(11, 0, 200));
    loop_code.push(addi(12, 0, 0));
    let loop_head_idx = loop_code.len();
    loop_code.push(sd(11, 10, 0));
    loop_code.push(ld(13, 10, 0));
    loop_code.push(addi(12, 12, 1));
    loop_code.push(addi(11, 11, -1));
    let bne_off = -(((loop_code.len() - loop_head_idx) as i32) * 4);
    loop_code.push(bne(11, 0, bne_off));

    // Sub-page boundary checks on BASE + 0x3000:
    loop_code.extend_from_slice(&li32(14, BASE + 0x3000));
    loop_code.push(lw(15, 14, 0)); // OK (NA4 R) via single-step fallback
    loop_code.push(ld(16, 14, 8)); // OK (NAPOT RW) via single-step fallback
    loop_code.push(sd(12, 14, 0)); // Faults (StoreAccessFault on NA4 R-only) -> x17 += 1

    // Dynamic pmpcfg update on unlocked entry 5 (BASE + 0x4000):
    loop_code.extend_from_slice(&li32(20, BASE + 0x4000));
    loop_code.push(sd(12, 20, 0)); // Allowed before update
    loop_code.extend_from_slice(&li32(5, BASE + 0x208));
    loop_code.push(ld(6, 5, 0));
    loop_code.push(csrrw(0, machine::PMPCFG0, 6)); // Lock entry 5 as R-only -> invalidates caches
    loop_code.push(ld(21, 20, 0)); // Reads 200
    loop_code.push(sd(19, 20, 0)); // Now faults (StoreAccessFault) -> x17 += 1

    // Exit via tohost = 1
    loop_code.extend_from_slice(&li32(18, TOHOST_PA));
    loop_code.push(addi(19, 0, 1));
    loop_code.push(sd(19, 18, 0));
    loop_code.push(jal_zero(0));

    for (i, w) in loop_code.iter().enumerate() {
        let off = 0x1000 + i * 4;
        ram_bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }

    // Trap handler at 0x1400: increments x17, advances mepc += 4, mret.
    let handler = [
        addi(17, 17, 1),
        csrrw(5, machine::MEPC, 0),
        addi(5, 5, 4),
        csrrw(0, machine::MEPC, 5),
        mret_insn(),
    ];
    for (i, w) in handler.iter().enumerate() {
        let off = 0x1400 + i * 4;
        ram_bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }

    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &ram_bytes).unwrap());
    let config = MachineConfig::new(PlatformKind::Native).with_pmp_entries(PmpEntries::Sixteen);
    let mut fast_machine = OwnedMachine::new(config.clone(), image.clone()).unwrap();
    fast_machine.select_signal(TOHOST_PA);
    assert_eq!(fast_machine.pmp_entries(), PmpEntries::Sixteen);

    let mut slow_machine = OwnedMachine::new(config, image).unwrap();
    slow_machine.select_signal(TOHOST_PA);

    let mut fast_executed = 0u64;
    let mut fast_steps = 0u64;
    for _ in 0..500 {
        let batch = fast_machine.run_fast_batch(2048, TOHOST_PA).unwrap();
        if batch.outcome.executed > 0 {
            fast_executed += batch.outcome.executed;
            fast_steps += batch.outcome.executed;
            if batch.outcome.hit_tohost {
                break;
            }
            continue;
        }
        let turn = fast_machine.step(false).unwrap();
        fast_steps += 1;
        if matches!(turn.hart().outcome, StepOutcome::TrapEntered(_)) {
            continue;
        }
        if fast_machine
            .memory()
            .lock()
            .unwrap()
            .read_dword(TOHOST_PA - BASE)
            .ok()
            .is_some_and(|val| val != 0)
        {
            break;
        }
    }

    let mut slow_steps = 0u64;
    for _ in 0..2000 {
        let _turn = slow_machine.step(true).unwrap();
        slow_steps += 1;
        if slow_machine
            .memory()
            .lock()
            .unwrap()
            .read_dword(TOHOST_PA - BASE)
            .ok()
            .is_some_and(|val| val != 0)
        {
            break;
        }
    }

    assert!(
        fast_executed >= 900,
        "expected 200-iteration loop on 4 KiB-uniform PMP regions to run predominantly in fast batches, got fast_executed={fast_executed}"
    );
    assert_eq!(fast_steps, slow_steps);
    assert_eq!(fast_machine.state().pc, slow_machine.state().pc);
    assert_eq!(fast_machine.state().regs, slow_machine.state().regs);
    assert_eq!(fast_machine.state().regs[12], 200);
    assert_eq!(fast_machine.state().regs[15], 0x1234);
    assert_eq!(fast_machine.state().regs[16], 0x5678);
    assert_eq!(fast_machine.state().regs[21], 200);
    assert_eq!(fast_machine.state().regs[17], 2);
}

#[test]
fn machine_set_hart_state_synchronizes_pmp_entries_and_flushes_caches() {
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &[0u8; 4096]).unwrap());
    let config = MachineConfig::new(PlatformKind::Native).with_pmp_entries(PmpEntries::Disabled);
    let machine = Machine::new(config);
    machine.install(image).unwrap();

    // Attempt to import a CoreState claiming 16 PMP entries onto a 0-entry Machine.
    let mut imported = CoreState::default();
    imported.csr.set_pmp_entries(PmpEntries::Sixteen);
    imported.csr.write(pmpaddr(0), 0x1234).unwrap();
    imported
        .csr
        .write(
            machine::PMPCFG0,
            u64::from(pmpcfg::L | pmpcfg::A_NAPOT | pmpcfg::R),
        )
        .unwrap();

    machine.set_hart_state(imported).unwrap();
    let after = machine.inspect().unwrap().hart;
    assert_eq!(after.csr.pmp_entries(), PmpEntries::Disabled);
    assert_eq!(after.csr.read(pmpaddr(0)).unwrap(), 0);
    assert_eq!(after.csr.read(machine::PMPCFG0).unwrap(), 0);

    // And MaxPagingMode + PmpEntries stay orthogonal on MachineConfig.
    let cfg_both = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv48)
        .with_pmp_entries(PmpEntries::Sixteen);
    assert_eq!(cfg_both.effective_max_paging_mode(), MaxPagingMode::Sv48);
    assert_eq!(cfg_both.effective_pmp_entries(), PmpEntries::Sixteen);
}

#[test]
fn paged_sv39_fast_batch_clips_superpages_and_matches_single_step() {
    // 4 MiB RAM starting at 0x8000_0000 so a 2 MiB identity megapage covers all code/data.
    const RAM_SIZE: usize = 0x40_0000;
    const ROOT_PT: u64 = BASE + 0x20_0000;
    const L1_PT: u64 = BASE + 0x20_1000;
    const TOHOST_PA: u64 = BASE + 0x1800;

    // Sv39 megapage mapping for VA/PA 0x8000_0000..0x8040_0000 (two 2 MiB megapages: 0..2M and 2M..4M).
    // vpn2(0x8000_0000) = 2.
    let mut ram_bytes = vec![0u8; RAM_SIZE];
    let root_pte = (L1_PT >> 12) << 10 | flags::V;
    ram_bytes[0x20_0000 + 2 * 8..0x20_0000 + 2 * 8 + 8].copy_from_slice(&root_pte.to_le_bytes());

    let meg0 = (BASE >> 12) << 10 | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
    let meg1 = ((BASE + 0x20_0000) >> 12) << 10
        | flags::V
        | flags::R
        | flags::W
        | flags::X
        | flags::A
        | flags::D;
    ram_bytes[0x20_1000..0x20_1008].copy_from_slice(&meg0.to_le_bytes());
    ram_bytes[0x20_1008..0x20_1010].copy_from_slice(&meg1.to_le_bytes());

    let mut setup_code = Vec::new();
    // mtvec = BASE + 0x1400
    setup_code.extend_from_slice(&li32(5, BASE + 0x1400));
    setup_code.push(csrrw(0, machine::MTVEC, 5));
    // medeleg = 0 -> let StoreAccessFault / LoadAccessFault trap cleanly to M-mode handler
    // Set PMP entries (all L=0 so S-mode enforces them while M-mode setup runs freely):
    // 0: code page BASE + 0x1000 (RX)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x1000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(0), 5));
    // 1: data page BASE + 0x2000 (RW)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x2000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(1), 5));
    // 2: NA4 at BASE + 0x3000 (R-only) over entry 3
    setup_code.extend_from_slice(&li32(5, (BASE + 0x3000) >> 2));
    setup_code.push(csrrw(0, pmpaddr(2), 5));
    // 3: NAPOT 4K at BASE + 0x3000 (RW)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE + 0x3000, 4096)));
    setup_code.push(csrrw(0, pmpaddr(3), 5));
    // 4: Page table window [BASE + 0x20_0000, BASE + 0x20_2000) (R-only for S-mode implicit PTW)
    setup_code.extend_from_slice(&li32(5, encode_napot(ROOT_PT, 8192)));
    setup_code.push(csrrw(0, pmpaddr(4), 5));
    // 5: Base M-mode code at BASE (RX)
    setup_code.extend_from_slice(&li32(5, encode_napot(BASE, 4096)));
    setup_code.push(csrrw(0, pmpaddr(5), 5));

    // pmpcfg0 from RAM 0x200
    setup_code.extend_from_slice(&li32(5, BASE + 0x200));
    setup_code.push(ld(6, 5, 0));
    setup_code.push(csrrw(0, machine::PMPCFG0, 6));

    // satp = Sv39 | (ROOT_PT >> 12)
    let satp_val = (8u64 << 60) | (ROOT_PT >> 12);
    // Load satp_val from RAM 0x208
    setup_code.push(ld(6, 5, 8));
    setup_code.push(csrrw(0, supervisor::SATP, 6));

    // mepc = BASE + 0x1000; mstatus.MPP = Supervisor (1 << 11); mret into S-mode!
    setup_code.extend_from_slice(&li32(5, BASE + 0x1000));
    setup_code.push(csrrw(0, machine::MEPC, 5));
    setup_code.extend_from_slice(&li32(5, 1u64 << 11));
    setup_code.push(csrrw(0, machine::MSTATUS, 5));
    setup_code.push(mret_insn());

    for (i, w) in setup_code.iter().enumerate() {
        ram_bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let cfg_val = u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W) << 8)
        | (u64::from(pmpcfg::A_NA4 | pmpcfg::R) << 16)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W) << 24)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R) << 32)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X) << 40);
    ram_bytes[0x200..0x208].copy_from_slice(&cfg_val.to_le_bytes());
    ram_bytes[0x208..0x210].copy_from_slice(&satp_val.to_le_bytes());
    ram_bytes[0x3000..0x3008].copy_from_slice(&0x9988u64.to_le_bytes());
    ram_bytes[0x3008..0x3010].copy_from_slice(&0x7766u64.to_le_bytes());

    // S-mode code at BASE + 0x1000 (covered by uniform PMP entry 0):
    let mut s_code = Vec::new();
    s_code.extend_from_slice(&li32(10, BASE + 0x2000));
    s_code.push(addi(11, 0, 200));
    s_code.push(addi(12, 0, 0));
    let head = s_code.len();
    s_code.push(sd(11, 10, 0));
    s_code.push(ld(13, 10, 0));
    s_code.push(addi(12, 12, 1));
    s_code.push(addi(11, 11, -1));
    let bne_off = -(((s_code.len() - head) as i32) * 4);
    s_code.push(bne(11, 0, bne_off));

    // Access sub-page split 0x3000 inside the SAME 2 MiB Sv39 megapage!
    s_code.extend_from_slice(&li32(14, BASE + 0x3000));
    s_code.push(lw(15, 14, 0)); // OK (NA4 R-only) via fallback
    s_code.push(ld(16, 14, 8)); // OK (NAPOT RW) via fallback
    s_code.push(sd(12, 14, 0)); // StoreAccessFault on NA4 R-only -> M-mode trap handler x17 += 1

    // Store to TOHOST_PA (inside page BASE + 0x1000, RX-only -> StoreAccessFault in S-mode!
    // Wait: use BASE + 0x2008 as TOHOST_PA inside RW data page 1 so S-mode write exits cleanly!)
    s_code.extend_from_slice(&li32(18, BASE + 0x2008));
    s_code.push(addi(19, 0, 1));
    s_code.push(sd(19, 18, 0));
    s_code.push(jal_zero(0));
    for (i, w) in s_code.iter().enumerate() {
        let off = 0x1000 + i * 4;
        ram_bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }

    // M-mode trap handler at BASE + 0x1400: x17 += 1, mepc += 4, mret (returns to S-mode!)
    let handler = [
        addi(17, 17, 1),
        csrrw(5, machine::MEPC, 0),
        addi(5, 5, 4),
        csrrw(0, machine::MEPC, 5),
        mret_insn(),
    ];
    for (i, w) in handler.iter().enumerate() {
        let off = 0x1400 + i * 4;
        ram_bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    let _ = TOHOST_PA;
    const S_TOHOST_PA: u64 = BASE + 0x2008;

    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &ram_bytes).unwrap());
    let config = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv39)
        .with_pmp_entries(PmpEntries::Sixteen);
    let mut fast_m = OwnedMachine::new(config.clone(), image.clone()).unwrap();
    fast_m.select_signal(S_TOHOST_PA);
    let mut slow_m = OwnedMachine::new(config, image).unwrap();
    slow_m.select_signal(S_TOHOST_PA);

    let mut fast_executed = 0u64;
    let mut fast_steps = 0u64;
    for _ in 0..500 {
        let batch = fast_m.run_fast_batch(2048, S_TOHOST_PA).unwrap();
        if batch.outcome.executed > 0 {
            fast_executed += batch.outcome.executed;
            fast_steps += batch.outcome.executed;
            if batch.outcome.hit_tohost {
                break;
            }
            continue;
        }
        let turn = fast_m.step(false).unwrap();
        fast_steps += 1;
        if matches!(turn.hart().outcome, StepOutcome::TrapEntered(_)) {
            continue;
        }
        if fast_m
            .memory()
            .lock()
            .unwrap()
            .read_dword(S_TOHOST_PA - BASE)
            .ok()
            .is_some_and(|val| val != 0)
        {
            break;
        }
    }

    let mut slow_steps = 0u64;
    for _ in 0..2000 {
        let _turn = slow_m.step(true).unwrap();
        slow_steps += 1;
        if slow_m
            .memory()
            .lock()
            .unwrap()
            .read_dword(S_TOHOST_PA - BASE)
            .ok()
            .is_some_and(|val| val != 0)
        {
            break;
        }
    }

    assert!(
        fast_executed >= 900,
        "expected S-mode Sv39 loop over 2 MiB megapage + 16-entry PMP to hit fast batches, got {fast_executed}"
    );
    assert_eq!(fast_steps, slow_steps);
    assert_eq!(fast_m.state().pc, slow_m.state().pc);
    assert_eq!(fast_m.state().regs, slow_m.state().regs);
    assert_eq!(fast_m.state().regs[12], 200);
    assert_eq!(fast_m.state().regs[15], 0x9988);
    assert_eq!(fast_m.state().regs[16], 0x7766);
    assert_eq!(fast_m.state().regs[17], 1);
}

#[test]
fn bare_fast_batch_enforces_pmp_for_u_mode_s_mode_and_mprv() {
    // Regression test for P1-1: Bare-mode fast path must check PMP using the effective
    // fetch_priv/data_priv (U, S, or M+MPRV), never hardcoded Machine privilege.
    const RAM_SIZE: usize = 0x2_0000; // 128 KiB
    const CODE_PA: u64 = BASE; // 0x8000_0000..0x8000_2000 (8 KiB NAPOT R|X)
    const RO_DATA_PA: u64 = BASE + 0x2000; // 0x8000_2000..0x8000_3000 (4 KiB NAPOT R-only)
    const UNMATCHED_PA: u64 = BASE + 0x4000; // no PMP entry matches
    const HANDLER_PA: u64 = BASE + 0x1000;
    const SENTINEL_PC: u64 = BASE + 0x0024;

    // Code at CODE_PA:
    //   x10 = RO_DATA_PA, x11 = 0x55, x12 = 10, x13 = UNMATCHED_PA
    //   0x00: ld   x14, 0(x10)      # allowed (R-only page)
    //   0x04: addi x14, x14, 1
    //   0x08: sd   x11, 0(x10)      # MUST fault (StoreAccessFault: R-only page, L=0)
    //   0x0C: addi x12, x12, -1
    //   0x10: bne  x12, x0, -16     # loop 10 times
    //   0x14: ld   x15, 0(x13)      # MUST fault (LoadAccessFault: unmatched address)
    //   0x18: sd   x11, 0(x13)      # MUST fault (StoreAccessFault: unmatched address)
    //   0x1C: addi x16, x0, 42
    //   0x20: addi x0, x0, 0
    let mut ram_bytes = vec![0u8; RAM_SIZE];
    let code = [
        ld(14, 10, 0),
        addi(14, 14, 1),
        sd(11, 10, 0),
        addi(12, 12, -1),
        bne(12, 0, -16),
        ld(15, 13, 0),
        sd(11, 13, 0),
        addi(16, 0, 42),
        addi(0, 0, 0),
    ];
    for (i, w) in code.iter().enumerate() {
        ram_bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }

    // M-mode trap handler at HANDLER_PA: count traps in x17, advance mepc += 4, mret.
    let handler = [
        addi(17, 17, 1),
        csrrw(5, machine::MEPC, 0),
        addi(5, 5, 4),
        csrrw(0, machine::MEPC, 5),
        mret_insn(),
    ];
    for (i, w) in handler.iter().enumerate() {
        let off = (HANDLER_PA - BASE) as usize + i * 4;
        ram_bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }

    for (label, priv_mode, mstatus_bits) in [
        ("U-mode Bare", PrivilegeMode::User, 0u64),
        ("S-mode Bare", PrivilegeMode::Supervisor, 0u64),
        (
            "M-mode MPRV=1 MPP=U Bare",
            PrivilegeMode::Machine,
            crate::csr::mstatus::MPRV, // MPP = 0 (User)
        ),
    ] {
        let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &ram_bytes).unwrap());
        let mut config =
            MachineConfig::new(PlatformKind::Native).with_pmp_entries(PmpEntries::Sixteen);
        config.ram_size_override = Some(RAM_SIZE);

        let mut fast_m = OwnedMachine::new(config.clone(), image.clone()).unwrap();
        let mut slow_m = OwnedMachine::new(config, image).unwrap();

        let napot = |base: u64, size: u64| (base >> 2) | ((size >> 3) - 1);
        for m in [&mut fast_m, &mut slow_m] {
            let st = m.state_mut();
            st.csr.set_privilege(PrivilegeMode::Machine);
            // Entry 0: 8 KiB NAPOT at CODE_PA, R|X (L=0)
            st.csr.write(pmpaddr(0), napot(CODE_PA, 0x2000)).unwrap();
            // Entry 1: 4 KiB NAPOT at RO_DATA_PA, R-only (L=0)
            st.csr.write(pmpaddr(1), napot(RO_DATA_PA, 0x1000)).unwrap();
            let cfg0 = u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::X)
                | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R) << 8);
            st.csr.write(machine::PMPCFG0, cfg0).unwrap();
            st.csr.write(machine::MTVEC, HANDLER_PA).unwrap();
            if mstatus_bits != 0 {
                st.csr.write(machine::MSTATUS, mstatus_bits).unwrap();
            }
            st.csr.set_privilege(priv_mode);
            st.privilege = priv_mode;
            st.pc = CODE_PA;
            st.regs[10] = RO_DATA_PA;
            st.regs[11] = 0x55;
            st.regs[12] = 10;
            st.regs[13] = UNMATCHED_PA;
            st.regs[17] = 0;
        }

        let mut fast_executed = 0u64;
        for _ in 0..500 {
            if fast_m.state().pc == SENTINEL_PC {
                break;
            }
            let batch = fast_m.run_fast_batch(64, BASE + 0x1_F000).unwrap();
            if batch.outcome.executed > 0 {
                fast_executed += batch.outcome.executed;
            } else {
                fast_m.step(false).unwrap();
            }
        }
        for _ in 0..500 {
            if slow_m.state().pc == SENTINEL_PC {
                break;
            }
            slow_m.step(true).unwrap();
        }

        let fast_ro_mem = fast_m
            .memory()
            .lock()
            .unwrap()
            .read_dword(RO_DATA_PA - BASE)
            .unwrap();
        let slow_ro_mem = slow_m
            .memory()
            .lock()
            .unwrap()
            .read_dword(RO_DATA_PA - BASE)
            .unwrap();
        let fast_unmatched_mem = fast_m
            .memory()
            .lock()
            .unwrap()
            .read_dword(UNMATCHED_PA - BASE)
            .unwrap();

        assert!(
            fast_executed > 0,
            "{label}: expected Bare fast path to execute allowed instructions, got 0"
        );
        assert_eq!(
            fast_m.state().pc,
            SENTINEL_PC,
            "{label}: fast path did not reach sentinel PC"
        );
        assert_eq!(
            fast_m.state().regs[17],
            12,
            "{label}: expected 10 RO-page store faults + 2 unmatched-page faults"
        );
        assert_eq!(fast_ro_mem, 0, "{label}: RO page must not be modified");
        assert_eq!(
            fast_unmatched_mem, 0,
            "{label}: unmatched page must not be modified"
        );
        assert_eq!(fast_ro_mem, slow_ro_mem, "{label}: RO memory parity");
        assert_eq!(
            fast_m.state().regs,
            slow_m.state().regs,
            "{label}: register parity"
        );
    }
}

#[test]
fn pmp_uniform_allowed_span_widens_clips_and_handles_edge_cases() {
    let mut bank = PmpBank::default();

    // 1. Default M-mode allow (no active entries) widens to the entire window,
    //    including `win_hi_incl == u64::MAX` without overflow.
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_5000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Machine,
        ),
        Some((0x8000_0000, 0x801F_FFFF))
    );
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0xFFFF_FFFF_FFFF_0000,
            u64::MAX,
            0xFFFF_FFFF_FFFF_8000,
            PhysicalAccessKind::Fetch,
            PrivilegeMode::Machine,
        ),
        Some((0xFFFF_FFFF_FFFF_0000, u64::MAX))
    );
    // Default S/U-mode deny returns None.
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_5000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Supervisor,
        ),
        None
    );

    // 2. Degenerate TOR (start >= end) and OFF entries are ignored cleanly.
    bank.addr[0] = 0x8001_0000 >> 2;
    bank.cfg[0] = u64::from(pmpcfg::A_OFF);
    bank.addr[1] = 0x8001_0000 >> 2; // start == end -> empty TOR
    bank.cfg[0] |= u64::from(pmpcfg::A_TOR | pmpcfg::R) << 8;
    // Entry 2: NAPOT covering [0x8000_0000, 0x801F_FFFF] (2 MiB, RWX)
    bank.addr[2] = (0x8000_0000u64 >> 2) | ((0x0020_0000u64 >> 3) - 1);
    bank.cfg[0] |= u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 16;
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8005_0000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::User,
        ),
        Some((0x8000_0000, 0x801F_FFFF))
    );

    // 3. Higher-priority NA4 at 0x8001_0000..=0x8001_0003 clips entry 2 on both sides!
    //    (Using entry 0 so it outranks entry 2.)
    bank.addr[0] = 0x8001_0000 >> 2;
    bank.cfg[0] = (bank.cfg[0] & !0xFF) | u64::from(pmpcfg::A_NA4 | pmpcfg::L | pmpcfg::R);
    // Below NA4: [0x8000_0000, 0x8000_FFFF].
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_0000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::Supervisor,
        ),
        Some((0x8000_0000, 0x8000_FFFF))
    );
    // Page containing NA4 itself is split -> None (forces single-step fallback).
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8001_0000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Supervisor,
        ),
        None
    );
    // Above NA4: [0x8001_1000, 0x801F_FFFF].
    assert_eq!(
        pmp_uniform_allowed_span(
            &bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8001_1000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::Supervisor,
        ),
        Some((0x8001_1000, 0x801F_FFFF))
    );

    // 4. Locked (L=1) RO entry covering a full 2 MiB region enforces R/W/X in M-mode.
    let mut locked_bank = PmpBank::default();
    locked_bank.addr[0] = (0x8000_0000u64 >> 2) | ((0x0020_0000u64 >> 3) - 1);
    locked_bank.cfg[0] = u64::from(pmpcfg::A_NAPOT | pmpcfg::L | pmpcfg::R);
    assert_eq!(
        pmp_uniform_allowed_span(
            &locked_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_0000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Machine,
        ),
        Some((0x8000_0000, 0x801F_FFFF))
    );
    assert_eq!(
        pmp_uniform_allowed_span(
            &locked_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_0000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::Machine,
        ),
        None
    );
    assert_eq!(
        pmp_uniform_allowed_span(
            &locked_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_0000,
            PhysicalAccessKind::Fetch,
            PrivilegeMode::Machine,
        ),
        None
    );

    // 5. Sub-4 KiB TOR entry [0, 0x8000_0800) splits page 0x8000_0000, leaves 0x8000_1000+ clean.
    let mut tor_bank = PmpBank::default();
    tor_bank.addr[0] = 0x8000_0800 >> 2;
    tor_bank.cfg[0] = u64::from(pmpcfg::A_TOR | pmpcfg::R | pmpcfg::W | pmpcfg::X);
    assert_eq!(
        pmp_uniform_allowed_span(
            &tor_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_0000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Machine,
        ),
        None
    );
    assert_eq!(
        pmp_uniform_allowed_span(
            &tor_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_1000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Machine,
        ),
        Some((0x8000_1000, 0x801F_FFFF))
    );
    // In S-mode, default deny rejects 0x8000_1000+ outside the TOR entry.
    assert_eq!(
        pmp_uniform_allowed_span(
            &tor_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_1000,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Supervisor,
        ),
        None
    );

    // 6. Unlocked M-mode entry with R=W=X=0 still allows all, clipped to its boundary.
    let mut m_allow_bank = PmpBank::default();
    m_allow_bank.addr[0] = (0x8000_0000u64 >> 2) | ((0x0001_0000u64 >> 3) - 1);
    m_allow_bank.cfg[0] = u64::from(pmpcfg::A_NAPOT); // L=0, R=W=X=0
    assert_eq!(
        pmp_uniform_allowed_span(
            &m_allow_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8000_4000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::Machine,
        ),
        Some((0x8000_0000, 0x8000_FFFF))
    );
    // Outside entry 0, M-mode default allow covers [0x8001_0000, 0x801F_FFFF].
    assert_eq!(
        pmp_uniform_allowed_span(
            &m_allow_bank,
            0x8000_0000,
            0x801F_FFFF,
            0x8001_0000,
            PhysicalAccessKind::DataWrite,
            PrivilegeMode::Machine,
        ),
        Some((0x8001_0000, 0x801F_FFFF))
    );
}
