use super::*;
use crate::core::fast::FastRamSlice;
use crate::core::DebugExecOutcome;
use crate::csr::{machine, supervisor};
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::physical::{
    AtomicBackend, AtomicBackendResult, NativeRamBackend, PhysicalAccessKind, PhysicalBackend,
    PhysicalBackendResult, ValidatedPhysicalAccess,
};
use std::sync::{Arc, Mutex};

const PAGE: u64 = 0x1000;
const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x40_0000; // 4 MiB (enough for 2 MiB superpage testing)
const ROOT_PPN: u64 = 0x80000;
const MID_PPN: u64 = 0x80001;
const LEAF_PPN: u64 = 0x80002;
const ROOT2_PPN: u64 = 0x80003;
const MID2_PPN: u64 = 0x80004;
const LEAF2_PPN: u64 = 0x80005;
const PROG_PA: u64 = 0x8001_0000;
const DATA_PA: u64 = 0x8001_1000;
const DATA2_PA: u64 = 0x8001_2000;
const BARE_PA: u64 = 0x8001_3000;
const MEGA_PA: u64 = 0x8020_0000; // 2 MiB-aligned inside 4 MiB RAM
const PROG_VA: u64 = 0x1000;
const DATA_VA: u64 = 0x2000;
const DATA2_VA: u64 = 0x3000;
const MEGA_VA: u64 = 0x0020_0000;
const GIGA_VA: u64 = 0x8000_0000; // Identity 1 GiB superpage base
const MTVEC: u64 = 0x8001_4000;

fn satp_sv39(ppn: u64) -> u64 {
    (SATP_MODE_SV39 << 60) | ppn
}

fn pte_leaf(ppn: u64, perm_flags: u64) -> PageTableEntry {
    PageTableEntry::from_raw((ppn << 10) | perm_flags | flags::V)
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

fn csrw(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (1 << 12) | 0x73
}

fn csrs(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (2 << 12) | 0x73
}

fn csrc(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (3 << 12) | 0x73
}

fn sfence_vma(rs1: u8, rs2: u8) -> u32 {
    (0b000_1001u32 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | 0x73
}

/// `sc.d rd, rs2, (rs1)`: funct5 = 00011, funct3 = 011 (D), opcode = 0x2f.
fn sc_d(rd: u8, rs2: u8, rs1: u8) -> u32 {
    (0b00011u32 << 27)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (3 << 12)
        | (u32::from(rd) << 7)
        | 0x2f
}

#[derive(Debug, Default, Clone)]
struct PortLog {
    fetches: Vec<u64>,
    data_reads: Vec<u64>,
    data_writes: Vec<u64>,
    atomics: usize,
}

/// Guest-physical MMIO address outside `[BASE, BASE + RAM_SIZE)` served
/// directly by `CountingBackend` for non-RAM store regression tests.
const MOCK_MMIO_PA: u64 = BASE + (RAM_SIZE as u64) + 0x1000;

type CompetingHook = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

struct CountingBackend {
    inner: NativeRamBackend,
    log: Arc<Mutex<PortLog>>,
    on_mmio_write: CompetingHook,
    on_sc: CompetingHook,
}

impl PhysicalBackend for CountingBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let desc = request.descriptor();
        match desc.category {
            PhysicalAccessKind::DataRead => {
                self.log.lock().unwrap().data_reads.push(desc.paddr);
            }
            PhysicalAccessKind::DataWrite => {
                self.log.lock().unwrap().data_writes.push(desc.paddr);
                if desc.paddr == MOCK_MMIO_PA - BASE {
                    if let Some(hook) = self.on_mmio_write.lock().unwrap().as_mut() {
                        hook();
                    }
                    return Ok(crate::physical::PhysicalResponse::new(
                        desc,
                        crate::physical::PhysicalResponseCompletion::WriteAcknowledgement,
                    ));
                }
            }
            PhysicalAccessKind::Fetch => {
                self.log.lock().unwrap().fetches.push(desc.paddr);
            }
        }
        self.inner.transact(request)
    }
}

impl AtomicBackend for CountingBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.log.lock().unwrap().atomics += 1;
        let result = self.inner.transact_atomic(request);
        if request.kind() == crate::physical::AtomicAccessKind::StoreConditional {
            if let Some(hook) = self.on_sc.lock().unwrap().as_mut() {
                hook();
            }
        }
        result
    }
}

struct Harness {
    core: RiscvCore,
    ram: Arc<Mutex<SimpleMemory>>,
    log: Arc<Mutex<PortLog>>,
    on_mmio_write: CompetingHook,
    on_sc: CompetingHook,
}

impl Harness {
    fn new(enable_tlb: bool) -> Self {
        let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
        let log = Arc::new(Mutex::new(PortLog::default()));
        let on_mmio_write: CompetingHook = Arc::new(Mutex::new(None));
        let on_sc: CompetingHook = Arc::new(Mutex::new(None));
        let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
        let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
            inner: NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
            log: log.clone(),
            on_mmio_write: Arc::new(Mutex::new(None)),
            on_sc: Arc::new(Mutex::new(None)),
        })));
        let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
            inner: NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
            log: log.clone(),
            on_mmio_write: on_mmio_write.clone(),
            on_sc: on_sc.clone(),
        })));
        let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
        core.reset(0, BASE);
        core.state_mut().csr.write(machine::MTVEC, MTVEC).unwrap();
        if enable_tlb {
            let gen = ram.lock().unwrap().write_generation_counter();
            core.enable_native_ram_tlb(gen, BASE, RAM_SIZE);
        }
        Self {
            core,
            ram,
            log,
            on_mmio_write,
            on_sc,
        }
    }

    fn gp_write(&self, guest: u64, value: u64) {
        self.ram
            .lock()
            .unwrap()
            .write_dword(guest - BASE, value)
            .unwrap();
    }

    fn gp_read(&self, guest: u64) -> u64 {
        self.ram.lock().unwrap().read_dword(guest - BASE).unwrap()
    }

    fn store_code(&self, guest: u64, words: &[u32]) {
        let mut ram = self.ram.lock().unwrap();
        let base = guest - BASE;
        for (i, &w) in words.iter().enumerate() {
            ram.write_word(base + (i as u64) * 4, w).unwrap();
        }
    }

    fn install_4k_in(&self, root: u64, mid: u64, leaf: u64, va: u64, pa: u64, perm: u64) -> u64 {
        let vpn = [(va >> 12) & 0x1ff, (va >> 21) & 0x1ff, (va >> 30) & 0x1ff];
        self.gp_write(root * PAGE + vpn[2] * 8, (mid << 10) | flags::V);
        self.gp_write(mid * PAGE + vpn[1] * 8, (leaf << 10) | flags::V);
        let leaf_addr = leaf * PAGE + vpn[0] * 8;
        self.gp_write(leaf_addr, ((pa >> 12) << 10) | perm | flags::V);
        leaf_addr
    }

    fn install_4k(&self, va: u64, pa: u64, perm: u64) -> u64 {
        self.install_4k_in(ROOT_PPN, MID_PPN, LEAF_PPN, va, pa, perm)
    }

    fn install_2m(&self, va: u64, pa: u64, perm: u64) -> u64 {
        let vpn2 = (va >> 30) & 0x1ff;
        let vpn1 = (va >> 21) & 0x1ff;
        self.gp_write(ROOT_PPN * PAGE + vpn2 * 8, (MID_PPN << 10) | flags::V);
        let pte_addr = MID_PPN * PAGE + vpn1 * 8;
        self.gp_write(pte_addr, ((pa >> 12) << 10) | perm | flags::V);
        pte_addr
    }

    fn install_1g(&self, va: u64, pa: u64, perm: u64) -> u64 {
        let vpn2 = (va >> 30) & 0x1ff;
        let pte_addr = ROOT_PPN * PAGE + vpn2 * 8;
        self.gp_write(pte_addr, ((pa >> 12) << 10) | perm | flags::V);
        pte_addr
    }

    fn enter_sv39(&mut self, mode: PrivilegeMode, pc: u64) {
        self.core
            .state_mut()
            .csr
            .set_privilege(PrivilegeMode::Machine);
        self.core
            .state_mut()
            .csr
            .write(supervisor::SATP, satp_sv39(ROOT_PPN))
            .unwrap();
        self.core.state_mut().privilege = mode;
        self.core.state_mut().csr.set_privilege(mode);
        self.core.state_mut().pc = pc;
    }

    fn clear_log(&self) {
        *self.log.lock().unwrap() = PortLog::default();
    }

    /// Count data-port reads targeting the page-table pages (`ROOT_PPN..=LEAF2_PPN`).
    fn walk_reads(&self) -> usize {
        let pt_end = ((LEAF2_PPN + 1) * PAGE) - BASE;
        self.log
            .lock()
            .unwrap()
            .data_reads
            .iter()
            .filter(|&&addr| addr < pt_end)
            .count()
    }

    fn atomics(&self) -> usize {
        self.log.lock().unwrap().atomics
    }
}

#[test]
fn software_tlb_4k_2m_1g_and_sv48_sv57_page_shifts() {
    let mut tlb = SoftwareTlb::new();

    // 4 KiB page
    let pte_4k = pte_leaf(
        0x80010,
        flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    assert!(tlb.admit(
        0x0000_0000_0000_1234,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_4k,
        12,
        &[0x80000, 0x80001, 0x80002],
    ));
    let hit = tlb
        .lookup(
            0x0000_0000_0000_1ABC,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .expect("4 KiB hit");
    assert_eq!(hit.paddr, 0x8001_0ABC);
    assert_eq!(hit.page_shift, 12);
    assert_eq!(hit.ppn, 0x80010);

    // Non-canonical Sv39 VA must never alias canonical VA 0x1000.
    assert!(tlb
        .lookup(
            0x0000_0080_0000_1ABC,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .is_none());

    // AccessKind isolation on the same VPN.
    assert!(tlb
        .lookup(
            0x0000_0000_0000_1ABC,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
        )
        .is_none());
    assert!(tlb.admit(
        0x0000_0000_0000_1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Fetch,
        pte_4k,
        12,
        &[0x80000, 0x80001, 0x80002],
    ));
    assert!(tlb.admit(
        0x0000_0000_0000_1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        pte_4k,
        12,
        &[0x80000, 0x80001, 0x80002],
    ));
    // All three access kinds coexist without evicting one another.
    for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
        assert_eq!(
            tlb.lookup(0x1008, 0, PrivilegeMode::Supervisor, false, false, kind)
                .unwrap()
                .paddr,
            0x8001_0008
        );
    }

    // 2 MiB megapage (page_shift = 21)
    let pte_2m = pte_leaf(0x80200, flags::R | flags::W | flags::A | flags::D);
    assert!(tlb.admit(
        0x0020_3456,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_2m,
        21,
        &[0x80000, 0x80001],
    ));
    // Different 4 KiB page inside the same 2 MiB megapage hits!
    let hit_2m = tlb
        .lookup(
            0x003F_E789,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .expect("2 MiB superpage hit across 4 KiB pages");
    assert_eq!(hit_2m.paddr, 0x803F_E789);
    assert_eq!(hit_2m.page_shift, 21);

    // Misaligned 2 MiB PPN (PPN[0] != 0) is rejected.
    let bad_2m = pte_leaf(0x80201, flags::R | flags::A);
    assert!(!tlb.admit(
        0x0040_0000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        bad_2m,
        21,
        &[],
    ));

    // 1 GiB gigapage (page_shift = 30), including negative canonical Sv39 VA.
    let pte_1g = pte_leaf(0x80000, flags::R | flags::X | flags::A);
    let neg_va = 0xFFFF_FFC0_1234_5678u64;
    assert!(tlb.admit(
        neg_va,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Fetch,
        pte_1g,
        30,
        &[0x80000],
    ));
    let hit_1g = tlb
        .lookup(
            0xFFFF_FFC0_3FFF_F004,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Fetch,
        )
        .expect("1 GiB negative-canonical hit");
    assert_eq!(hit_1g.paddr, 0xBFFF_F004);
    assert_eq!(hit_1g.page_shift, 30);
    // Non-canonical counterpart with high bits cleared must miss.
    assert!(tlb
        .lookup(
            0x0000_0040_3FFF_F004,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Fetch,
        )
        .is_none());

    // Future Sv48 (512 GiB, page_shift = 39) & Sv57 (256 TiB, page_shift = 48)
    let pte_512g = pte_leaf(1u64 << 27, flags::R | flags::A);
    assert!(tlb.admit(
        0x0000_0080_0000_0000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_512g,
        39,
        &[],
    ));
    let hit_512g = tlb
        .lookup(
            0x0000_00FF_ABCD_EF00,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .expect("Sv48 512 GiB superpage hit");
    assert_eq!(hit_512g.paddr, (1u64 << 39) | 0x007F_ABCD_EF00);
    assert_eq!(hit_512g.page_shift, 39);

    let pte_256t = pte_leaf(1u64 << 36, flags::R | flags::A);
    assert!(tlb.admit(
        0x0001_0000_0000_0000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_256t,
        48,
        &[],
    ));
    let hit_256t = tlb
        .lookup(
            0x0001_1234_5678_9000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .expect("Sv57 256 TiB superpage hit");
    assert_eq!(hit_256t.paddr, (1u64 << 48) | 0x1234_5678_9000);
    assert_eq!(hit_256t.page_shift, 48);
}

#[test]
fn software_tlb_asid_isolation_and_selective_invalidation() {
    let mut tlb = SoftwareTlb::new();
    let pte_a = pte_leaf(0x80010, flags::R | flags::A);
    let pte_b = pte_leaf(0x80020, flags::R | flags::A);
    let pte_super = pte_leaf(0x80200, flags::R | flags::A);

    assert!(tlb.admit(
        0x1000,
        1,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_a,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x2000,
        1,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_a,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x1000,
        2,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_b,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x0020_0000,
        1,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_super,
        21,
        &[]
    ));
    assert!(tlb.admit(
        0x0020_0000,
        2,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_super,
        21,
        &[]
    ));

    assert_eq!(
        tlb.lookup(
            0x1040,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .unwrap()
        .paddr,
        0x8001_0040
    );
    assert_eq!(
        tlb.lookup(
            0x1040,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .unwrap()
        .paddr,
        0x8002_0040
    );
    assert!(tlb
        .lookup(
            0x1040,
            3,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());

    // invalidate_va_asid clears only (0x1000, asid=1).
    tlb.invalidate_va_asid(0x1000, 1);
    assert!(tlb
        .lookup(
            0x1040,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());
    assert!(tlb
        .lookup(
            0x2040,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_some());
    assert!(tlb
        .lookup(
            0x1040,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_some());

    // invalidate_va clears superpage across all ASIDs for any VA inside it.
    tlb.invalidate_va(0x003F_F000);
    assert!(tlb
        .lookup(
            0x0020_0000,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());
    assert!(tlb
        .lookup(
            0x0020_0000,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());

    // invalidate_asid clears remaining ASID 1 entries while preserving ASID 2.
    tlb.invalidate_asid(1);
    assert!(tlb
        .lookup(
            0x2040,
            1,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());
    assert!(tlb
        .lookup(
            0x1040,
            2,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_some());
}

#[test]
fn software_tlb_ad_admission_and_permission_guards() {
    let mut tlb = SoftwareTlb::new();

    // A=0 rejected for all access kinds.
    let pte_no_a = pte_leaf(0x80010, flags::R | flags::W | flags::X);
    for kind in [AccessKind::Fetch, AccessKind::Load, AccessKind::Store] {
        assert!(!tlb.admit(
            0x1000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            kind,
            pte_no_a,
            12,
            &[]
        ));
    }

    // A=1, D=0 admitted for Fetch/Load, rejected for Store.
    let pte_a_only = pte_leaf(0x80010, flags::R | flags::W | flags::X | flags::A);
    assert!(tlb.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Fetch,
        pte_a_only,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_a_only,
        12,
        &[]
    ));
    assert!(!tlb.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        pte_a_only,
        12,
        &[]
    ));

    // A=1, D=1 admitted for Store.
    let pte_ad = pte_leaf(0x80010, flags::R | flags::W | flags::A | flags::D);
    assert!(tlb.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        pte_ad,
        12,
        &[]
    ));

    // Permission checks: U=1 page in S requires SUM=1 for data, never allowed for Fetch.
    let pte_u = pte_leaf(
        0x80011,
        flags::R | flags::W | flags::X | flags::U | flags::A | flags::D,
    );
    assert!(!tlb.admit(
        0x2000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_u,
        12,
        &[]
    ));
    assert!(!tlb.admit(
        0x2000,
        0,
        PrivilegeMode::Supervisor,
        true,
        false,
        AccessKind::Fetch,
        pte_u,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x2000,
        0,
        PrivilegeMode::Supervisor,
        true,
        false,
        AccessKind::Load,
        pte_u,
        12,
        &[]
    ));
    // Keyed by SUM: lookup with SUM=0 misses.
    assert!(tlb
        .lookup(
            0x2000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());
    assert!(tlb
        .lookup(
            0x2000,
            0,
            PrivilegeMode::Supervisor,
            true,
            false,
            AccessKind::Load
        )
        .is_some());

    // MXR: X-only page requires MXR=1 for Load.
    let pte_x = pte_leaf(0x80012, flags::X | flags::A);
    assert!(!tlb.admit(
        0x3000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_x,
        12,
        &[]
    ));
    assert!(tlb.admit(
        0x3000,
        0,
        PrivilegeMode::Supervisor,
        false,
        true,
        AccessKind::Load,
        pte_x,
        12,
        &[]
    ));
    assert!(tlb
        .lookup(
            0x3000,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load
        )
        .is_none());
    assert!(tlb
        .lookup(
            0x3000,
            0,
            PrivilegeMode::Supervisor,
            false,
            true,
            AccessKind::Load
        )
        .is_some());

    // Machine privilege, reserved W|!R, non-leaf pointer, and reserved high bits are rejected.
    assert!(!tlb.admit(
        0x4000,
        0,
        PrivilegeMode::Machine,
        false,
        false,
        AccessKind::Load,
        pte_ad,
        12,
        &[]
    ));
    let bad_w = pte_leaf(0x80013, flags::W | flags::A | flags::D);
    assert!(!tlb.admit(
        0x4000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        bad_w,
        12,
        &[]
    ));
    let ptr = PageTableEntry::new_pointer(0x80013);
    assert!(!tlb.admit(
        0x4000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        ptr,
        12,
        &[]
    ));
    let reserved_hi = PageTableEntry::from_raw(pte_ad.bits() | (1u64 << 63));
    assert!(!tlb.admit(
        0x4000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        reserved_hi,
        12,
        &[]
    ));
}

#[test]
fn hart_tlb_hit_miss_superpages_and_non_pt_store_preservation() {
    let mut h = Harness::new(true);
    // 4 KiB code page (A=1), 4 KiB data page (A=1, D=1), 2 MiB megapage, 1 GiB gigapage.
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.install_2m(MEGA_VA, MEGA_PA, flags::R | flags::W | flags::A | flags::D);
    h.install_1g(GIGA_VA, BASE, flags::R | flags::W | flags::A | flags::D);

    h.gp_write(DATA_PA, 0x1111_2222);
    h.gp_write(MEGA_PA, 0xAAAA_0001);
    h.gp_write(MEGA_PA + 0x5000, 0xAAAA_0002); // different 4 KiB page inside same 2 MiB page
    h.gp_write(DATA2_PA, 0xBBBB_0001); // inside 1 GiB identity superpage

    // Program:
    // 0: ld x5, 0(x1)   (4 KiB miss: 3 fetch + 3 data = 6 walk reads)
    // 1: ld x6, 0(x1)   (4 KiB hit:  0 fetch + 0 data = 0 walk reads)
    // 2: sd x5, 8(x1)   (4 KiB store miss: 0 fetch + 3 data = 3 walk reads; non-PT store!)
    // 3: sd x5, 16(x1)  (4 KiB store hit:  0 walk reads!)
    // 4: ld x7, 0(x2)   (2 MiB miss: 0 fetch + 2 data = 2 walk reads)
    // 5: ld x8, 0(x3)   (2 MiB hit at +0x5000 offset: 0 walk reads!)
    // 6: ld x9, 0(x4)   (1 GiB miss: 0 fetch + 1 data = 1 walk read)
    // 7: ld x10, 0(x11) (1 GiB hit at different 4 KiB page: 0 walk reads!)
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0),
            ld(6, 1, 0),
            sd(5, 1, 8),
            sd(5, 1, 16),
            ld(7, 2, 0),
            ld(8, 3, 0),
            ld(9, 4, 0),
            ld(10, 11, 0),
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = MEGA_VA;
    h.core.state_mut().regs[3] = MEGA_VA + 0x5000;
    h.core.state_mut().regs[4] = DATA2_PA; // via 1 GiB identity map
    h.core.state_mut().regs[11] = DATA_PA; // different 4 KiB page inside same 1 GiB map
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    let expected_walk_reads = [6usize, 0, 3, 0, 2, 0, 1, 0];
    for (step, &expected) in expected_walk_reads.iter().enumerate() {
        h.clear_log();
        let outcome = h.core.step_outcome();
        assert!(
            matches!(outcome, StepOutcome::InstructionRetired(_)),
            "step {step} failed: {outcome:?}"
        );
        assert_eq!(
            h.walk_reads(),
            expected,
            "step {step} walk read count mismatch"
        );
    }

    assert_eq!(h.core.state().regs[5], 0x1111_2222);
    assert_eq!(h.core.state().regs[6], 0x1111_2222);
    assert_eq!(h.gp_read(DATA_PA + 8), 0x1111_2222);
    assert_eq!(h.gp_read(DATA_PA + 16), 0x1111_2222);
    assert_eq!(h.core.state().regs[7], 0xAAAA_0001);
    assert_eq!(h.core.state().regs[8], 0xAAAA_0002);
    assert_eq!(h.core.state().regs[9], 0xBBBB_0001);
    assert_eq!(h.core.state().regs[10], 0x1111_2222);

    // Verify U3 internal lookup interface and page-table-page queries.
    let u3_hit = h
        .core
        .lookup_software_tlb(MEGA_VA + 0x12_3456, AccessKind::Load)
        .expect("U3 lookup should hit 2 MiB superpage");
    assert_eq!(u3_hit.paddr, MEGA_PA + 0x12_3456);
    assert_eq!(u3_hit.page_shift, 21);
    let u3_synced = h
        .core
        .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
        .expect("U3 synced lookup should hit 4 KiB store entry");
    assert_eq!(u3_synced.paddr, DATA_PA + 0x20);
    assert!(h.core.tlb_is_page_table_page(ROOT_PPN));
    assert!(h.core.tlb_is_page_table_page(MID_PPN));
    assert!(h.core.tlb_is_page_table_page(LEAF_PPN));
    assert!(!h.core.tlb_is_page_table_page(DATA_PA >> 12));

    let stats = h.core.software_tlb_stats().unwrap();
    assert!(stats.hits >= 10);
    assert!(stats.admissions >= 5);

    // Exercise U3 coherence-bound hooks (Should-Fix #5):
    // 1. Checked generation advance succeeds when `expected_prev` matches.
    let cur_gen = h
        .ram
        .lock()
        .unwrap()
        .write_generation_counter()
        .load(Ordering::Acquire);
    assert!(h.core.tlb_advance_ram_write_gen(cur_gen, cur_gen));
    assert!(h
        .core
        .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
        .is_some());

    // 2. Observation active or Debug Mode active forces `lookup_software_tlb_synced` -> None.
    h.core.observation_demand = true;
    assert!(h
        .core
        .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
        .is_none());
    h.core.observation_demand = false;
    h.core.debug.halted = true;
    assert!(h
        .core
        .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
        .is_none());
    h.core.debug.halted = false;

    // 3. An intervening RAM write without resync forces `lookup_software_tlb_synced` -> None,
    //    and a mismatched `tlb_advance_ram_write_gen` flushes and returns false.
    h.gp_write(DATA_PA + 64, 0x1234);
    assert!(
        h.core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .is_none(),
        "intervening RAM write must force lookup_software_tlb_synced to miss"
    );
    let new_gen = h
        .ram
        .lock()
        .unwrap()
        .write_generation_counter()
        .load(Ordering::Acquire);
    assert!(
        !h.core
            .tlb_advance_ram_write_gen(cur_gen.wrapping_add(99), new_gen),
        "mismatched expected_prev_gen must flush and return false"
    );
    assert!(
        h.core
            .lookup_software_tlb_synced(DATA_VA + 0x20, AccessKind::Store)
            .is_none(),
        "mismatched advance must have invalidated cached entries"
    );
}

#[test]
fn svade_load_tlb_hit_does_not_authorize_first_store() {
    let mut h = Harness::new(true);
    h.core.set_svade(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let leaf = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A);
    h.gp_write(DATA_PA, 0xCAFE);
    h.store_code(PROG_PA, &[ld(5, 1, 0), ld(6, 1, 0), sd(5, 1, 8)]);
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0, "second load must hit the TLB");

    assert!(matches!(h.core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(h.core.read_csr_as_machine(machine::MCAUSE).unwrap(), 15);
    assert_eq!(
        h.core.read_csr_as_machine(machine::MTVAL).unwrap(),
        DATA_VA + 8
    );
    assert_eq!(h.atomics(), 0);
    assert_eq!(h.gp_read(leaf) & (flags::A | flags::D), flags::A);
    assert_eq!(h.gp_read(DATA_PA + 8), 0);
}

#[test]
fn clearing_adue_invalidates_warm_caches_and_rewalks_under_svade() {
    let mut h = Harness::new(true);
    h.core.set_svadu(true);
    h.core
        .write_csr_as_machine(machine::MENVCFG, crate::csr::envcfg::ADUE)
        .unwrap();
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let leaf = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A);
    h.gp_write(DATA_PA, 0xCAFE);
    h.store_code(PROG_PA, &[ld(5, 1, 0), ld(6, 1, 0), sd(5, 1, 8)]);
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let batch = h
        .ram
        .lock()
        .unwrap()
        .with_fast_slice(|bytes, track_writes, write_gen, rec| {
            let out = h.core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes,
                    base: BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                1,
                rec,
            );
            (out, out.wrote_ram)
        });
    assert_eq!(batch.executed, 1);
    assert_eq!(h.core.state().regs[6], 0xCAFE);
    assert!(h.core.fast_cache_has_block(PROG_PA + 4));
    assert!(h
        .core
        .lookup_software_tlb(PROG_VA + 8, AccessKind::Fetch)
        .is_some());

    let (global_epoch, ..) = h.core.state().csr.tlb_epochs();
    h.core.write_csr_as_machine(machine::MENVCFG, 0).unwrap();
    assert_eq!(h.core.state().csr.tlb_epochs().0, global_epoch + 1);
    assert!(!h.core.fast_cache_has_block(PROG_PA + 4));

    h.clear_log();
    assert!(matches!(h.core.step_outcome(), StepOutcome::TrapEntered(_)));
    assert_eq!(h.walk_reads(), 6, "both fetch and store must rewalk");
    assert_eq!(h.core.read_csr_as_machine(machine::MCAUSE).unwrap(), 15);
    assert_eq!(
        h.core.read_csr_as_machine(machine::MTVAL).unwrap(),
        DATA_VA + 8
    );
    assert_eq!(h.atomics(), 0);
    assert_eq!(h.gp_read(leaf) & flags::D, 0);
    assert_eq!(h.gp_read(DATA_PA + 8), 0);
}

#[test]
fn hart_tlb_ad_admission_on_fresh_pages() {
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    // Data page starts with A=0, D=0!
    let leaf_addr = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W);
    h.gp_write(DATA_PA, 0xCAFE_BABE);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0),  // Load #1: A=0 -> walks & commits A=1 (not admitted yet)
            ld(6, 1, 0),  // Load #2: A=1 already satisfied -> walks & admits Load
            ld(7, 1, 0),  // Load #3: TLB hit! 0 walk reads
            sd(5, 1, 8),  // Store #1: Store misses Load entry -> walks & commits D=1
            sd(5, 1, 16), // Store #2: A=1&D=1 already satisfied -> walks & admits Store
            sd(5, 1, 24), // Store #3: TLB hit! 0 walk reads
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    // Step 0: Fetch (miss, A=1 -> admitted) + Load #1 (miss, A=0 -> atomic A update).
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6);
    assert_eq!(h.atomics(), 2, "LR+SC for A bit");
    assert_eq!(h.gp_read(leaf_addr) & (flags::A | flags::D), flags::A);

    // Step 1: Load #2 sees A=1 already set -> admits Load (no atomic).
    // (Note: step 0's A-bit atomic bumped RAM write_gen so fetch also re-admits here.)
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6);
    assert_eq!(h.atomics(), 0);

    // Step 2: Load #3 -> BOTH fetch and load hit TLB!
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0, "Load #3 must be a pure TLB hit");
    assert_eq!(h.atomics(), 0);

    // Step 3: Store #1 -> MUST miss Load TLB entry, walk, and set D=1!
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 3, "Store #1 must walk data page for D bit");
    assert_eq!(h.atomics(), 2, "LR+SC for D bit");
    assert_eq!(
        h.gp_read(leaf_addr) & (flags::A | flags::D),
        flags::A | flags::D
    );

    // Step 4: Store #2 -> sees A=1 && D=1 already set -> admits Store (0 atomics).
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6);
    assert_eq!(h.atomics(), 0);

    // Step 5: Store #3 -> BOTH fetch and store hit TLB!
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0, "Store #3 must be a pure TLB hit");
    assert_eq!(h.gp_read(DATA_PA + 24), 0xCAFE_BABE);
}

#[test]
fn hart_tlb_sum_mxr_mprv_invalidation_and_enforcement() {
    // 1. SUM toggle via sstatus in S-mode on a U=1 page.
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    h.install_4k(
        DATA_VA,
        DATA_PA,
        flags::R | flags::W | flags::U | flags::A | flags::D,
    );
    h.gp_write(DATA_PA, 0x55AA);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0),                  // SUM=1: miss -> admit
            ld(6, 1, 0),                  // SUM=1: hit (0 walk reads)
            csrc(supervisor::SSTATUS, 2), // clear SUM -> must invalidate TLB!
            ld(7, 1, 0),                  // SUM=0: must LoadPageFault (no stale hit!)
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = mstatus::SUM;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::SUM)
        .unwrap();
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6);
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0);
    assert_eq!(h.core.state().regs[6], 0x55AA);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
        panic!("clearing SUM must trap on U=1 load");
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
    assert_eq!(trap.mtval, DATA_VA);

    // 2. MXR toggle via sstatus in S-mode on an X-only page.
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    h.install_4k(DATA_VA, DATA_PA, flags::X | flags::A);
    h.gp_write(DATA_PA, 0x7788);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0),                  // MXR=1: miss -> admit
            ld(6, 1, 0),                  // MXR=1: hit (0 walk reads)
            csrc(supervisor::SSTATUS, 2), // clear MXR -> must invalidate TLB!
            ld(7, 1, 0),                  // MXR=0: must LoadPageFault
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = mstatus::MXR;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MXR)
        .unwrap();
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0);
    assert_eq!(h.core.state().regs[6], 0x7788);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
        panic!("clearing MXR must trap on X-only load");
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));

    // 3. M-mode MPRV=1, MPP=S -> hit -> change MPP to U (U=0 page must fault!).
    let mut h = Harness::new(true);
    h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D); // U=0
    h.gp_write(DATA_PA, 0x99AA);
    h.store_code(
        BARE_PA,
        &[
            ld(5, 1, 0),               // MPRV=1, MPP=S: fetch bare, data translated (3 walks)
            ld(6, 1, 0),               // MPRV=1, MPP=S: data TLB hit (0 walks)
            csrc(machine::MSTATUS, 2), // clear MPP bit 11 -> MPP becomes U!
            ld(7, 1, 0),               // MPRV=1, MPP=U: U=0 page -> LoadPageFault!
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = mstatus::MPP;
    h.core.state_mut().privilege = PrivilegeMode::Machine;
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    h.core
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MPRV | (1 << mstatus::MPP_SHIFT))
        .unwrap();
    h.core.state_mut().pc = BARE_PA;

    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.walk_reads(),
        3,
        "only data translates under MPRV, fetch is bare"
    );
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0, "MPRV data load hits TLB");
    assert_eq!(h.core.state().regs[6], 0x99AA);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let StepOutcome::TrapEntered(trap) = h.core.step_outcome() else {
        panic!("changing MPP from S to U must invalidate and fault on U=0 page");
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
    assert_eq!(trap.mtval, DATA_VA);
}

#[test]
fn hart_tlb_every_invalidation_trigger() {
    // Test SFENCE.VMA (all 4 forms + non-canonical VA), satp write,
    // mstatus translation-control vs non-translation writes, reset,
    // competing external RAM write, Hart PT-page write, and debug_physical_store.
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.install_4k(
        DATA2_VA,
        DATA2_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    // Map leaf table itself at VA 0x4000 so S-mode guest can rewrite leaf_data via store!
    const PT_VA: u64 = 0x4000;
    h.install_4k(
        PT_VA,
        LEAF_PPN * PAGE,
        flags::R | flags::W | flags::A | flags::D,
    );
    // Second page table mapping DATA_VA -> DATA2_PA.
    h.install_4k_in(
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    h.install_4k_in(
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        DATA_VA,
        DATA2_PA,
        flags::R | flags::W | flags::A | flags::D,
    );

    h.gp_write(DATA_PA, 0x1111);
    h.gp_write(DATA2_PA, 0x2222);

    h.store_code(
        PROG_PA,
        &[
            // 0-1: warm PROG_VA, DATA_VA, DATA2_VA
            ld(5, 1, 0),
            ld(6, 2, 0),
            // 2: sfence.vma rs1=x1 (DATA_VA), rs2=x0 -> invalidates DATA_VA only!
            sfence_vma(1, 0),
            // 3: ld DATA2_VA -> STILL hits (0 walk reads)!
            ld(6, 2, 0),
            // 4: ld DATA_VA -> misses (3 walk reads)!
            ld(5, 1, 0),
            // 5: sfence.vma rs1=x1 (DATA_VA), rs2=x3 (ASID) -> invalidates DATA_VA only!
            sfence_vma(1, 3),
            // 6: ld DATA2_VA -> STILL hits (0 walk reads)!
            ld(6, 2, 0),
            // 7: ld DATA_VA -> misses (3 walk reads)!
            ld(5, 1, 0),
            // 8: sfence.vma x0, x3 (ASID form) -> invalidates all ASID 0 entries!
            sfence_vma(0, 3),
            // 9: ld DATA_VA -> fetch + data both miss (6 walk reads)!
            ld(5, 1, 0),
            // 10: sfence.vma x0, x0 (global form)
            sfence_vma(0, 0),
            // 11: ld DATA_VA -> fetch + data both miss (6 walk reads)!
            ld(5, 1, 0),
            // 12: sfence.vma with non-canonical rs1 (x4) -> no exception, DATA_VA stays warm!
            sfence_vma(4, 0),
            // 13: ld DATA_VA -> hits (0 walk reads)!
            ld(5, 1, 0),
            // 14: csrw satp, x10 (same satp value) -> invalidates deterministically!
            csrw(supervisor::SATP, 10),
            // 15: ld DATA_VA -> fetch + data both miss (6 walk reads)!
            ld(5, 1, 0),
            // 16: csrs sstatus, x11 (SIE only, non-translation bit) -> does NOT invalidate!
            csrs(supervisor::SSTATUS, 11),
            // 17: ld DATA_VA -> hits (0 walk reads)!
            ld(5, 1, 0),
            // 18: csrw satp, x12 (switch to ROOT2_PPN where DATA_VA -> DATA2_PA)!
            csrw(supervisor::SATP, 12),
            // 19: ld DATA_VA -> misses (6 walk reads) and observes 0x2222!
            ld(5, 1, 0),
            // 20: csrw satp, x10 (back to ROOT_PPN)
            csrw(supervisor::SATP, 10),
            // 21: ld DATA_VA -> 0x1111
            ld(5, 1, 0),
            // 22: Hart guest store to leaf_table (PT_VA + offset) remapping DATA_VA -> DATA2_PA!
            sd(13, 14, 0),
            // 23: ld DATA_VA without SFENCE -> PT-page store invalidated TLB -> observes 0x2222!
            ld(5, 1, 0),
        ],
    );

    let leaf_offset = leaf_data - (LEAF_PPN * PAGE);
    let new_pte = ((DATA2_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;

    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = DATA2_VA;
    h.core.state_mut().regs[3] = 0;
    h.core.state_mut().regs[4] = 1u64 << 63; // non-canonical VA
    h.core.state_mut().regs[10] = satp_sv39(ROOT_PPN);
    h.core.state_mut().regs[11] = mstatus::SIE;
    h.core.state_mut().regs[12] = satp_sv39(ROOT2_PPN);
    h.core.state_mut().regs[13] = new_pte;
    h.core.state_mut().regs[14] = PT_VA + leaf_offset;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    let expected: &[(usize, Option<usize>, Option<u64>)] = &[
        (0, Some(6), Some(0x1111)), // warm PROG + DATA
        (1, Some(3), None),         // warm DATA2
        (2, Some(0), None),         // sfence.vma DATA_VA, x0
        (3, Some(0), None),         // DATA2 still warm!
        (4, Some(3), Some(0x1111)), // DATA_VA missed!
        (5, Some(0), None),         // sfence.vma DATA_VA, x3
        (6, Some(0), None),         // DATA2 still warm!
        (7, Some(3), Some(0x1111)), // DATA_VA missed!
        (8, Some(0), None),         // sfence.vma x0, x3
        (9, Some(6), Some(0x1111)), // all invalidated
        (10, Some(0), None),        // sfence.vma x0, x0
        (11, Some(6), Some(0x1111)),
        (12, Some(0), None), // non-canonical sfence.vma
        (13, Some(0), Some(0x1111)),
        (14, Some(0), None), // csrw satp, same
        (15, Some(6), Some(0x1111)),
        (16, Some(0), None), // csrs sstatus, SIE (non-translation)
        (17, Some(0), Some(0x1111)),
        (18, Some(0), None), // csrw satp, ROOT2_PPN
        (19, Some(6), Some(0x2222)),
        (20, Some(0), None), // csrw satp, ROOT_PPN
        (21, Some(6), Some(0x1111)),
        (22, Some(3), None), // sd to PT_VA (misses PT_VA, writes leaf_table -> flushes!)
        (23, Some(6), Some(0x2222)),
    ];

    for &(step, exp_walks, exp_x5) in expected {
        h.clear_log();
        let outcome = h.core.step_outcome();
        assert!(
            matches!(outcome, StepOutcome::InstructionRetired(_)),
            "step {step} failed: {outcome:?}"
        );
        if let Some(w) = exp_walks {
            assert_eq!(h.walk_reads(), w, "step {step} walk_reads mismatch");
        }
        if let Some(val) = exp_x5 {
            assert_eq!(h.core.state().regs[5], val, "step {step} x5 mismatch");
        }
    }

    // Competing external RAM write (simulating host write_mem / SBA) must invalidate TLB!
    // Re-map DATA_VA back to DATA_PA directly in RAM and re-execute step 23.
    let orig_pte = ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    h.gp_write(leaf_data, orig_pte);
    h.core.state_mut().pc = PROG_VA + 23 * 4;
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6, "competing RAM write must invalidate TLB");
    assert_eq!(h.core.state().regs[5], 0x1111);

    // Confirm warm hit before testing debug_physical_store invalidation.
    h.core.state_mut().pc = PROG_VA + 23 * 4;
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0);

    // debug_physical_store must invalidate TLB.
    h.core.debug_physical_store(leaf_data, 8, new_pte).unwrap();
    h.core.state_mut().pc = PROG_VA + 23 * 4;
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.walk_reads(),
        6,
        "debug_physical_store must invalidate TLB"
    );
    assert_eq!(h.core.state().regs[5], 0x2222);

    // core.reset() must invalidate TLB.
    h.core.reset(PROG_VA, BASE);
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6, "reset must invalidate TLB");
}

#[test]
fn hart_tlb_zero_bypass_on_observe_debug_and_unattached_port() {
    // 1. Observed step (`observe == true`) must NEVER bypass physical walks even when TLB is hot!
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.gp_write(DATA_PA, 0xABCD);
    h.store_code(PROG_PA, &[ld(5, 1, 0), ld(6, 1, 0), ld(7, 1, 0)]);
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    // Step 0 (unobserved): populates TLB (6 walk reads).
    h.clear_log();
    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 6);

    // Step 1 (unobserved): hits TLB (0 walk reads).
    h.clear_log();
    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.walk_reads(), 0);
    assert_eq!(h.core.state().regs[6], 0xABCD);

    // Step 2 (OBSERVED): MUST issue all 6 walk reads with zero bypass!
    h.clear_log();
    assert!(matches!(
        h.core.step_transition(true).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.walk_reads(),
        6,
        "observe=true must never bypass page-table walks"
    );
    assert_eq!(h.core.state().regs[7], 0xABCD);

    // 2. Debug Mode program-buffer execution must NEVER bypass physical walks even when
    //    controls are unchanged across repeated executions (Should-Fix #4).
    h.core.set_haltreq(true);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::DebugHalted { .. }
    ));
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MPRV | (1 << mstatus::MPP_SHIFT))
        .unwrap();
    for attempt in 0..2 {
        h.clear_log();
        assert_eq!(
            h.core.debug_execute(ld(8, 1, 0)),
            DebugExecOutcome::Completed
        );
        assert_eq!(
            h.walk_reads(),
            3,
            "debug_execute attempt {attempt} must never bypass page-table walks"
        );
        assert_eq!(h.core.state().regs[8], 0xABCD);
    }

    // 3. Replacing ports via `set_physical_access` on a warm core must clear the TLB
    //    and force all subsequent translations to walk through the replacement port.
    let mut warmed = Harness::new(true);
    warmed.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    warmed.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    warmed.gp_write(DATA_PA, 0xBEEF);
    warmed.store_code(
        PROG_PA,
        &[ld(5, 1, 0), ld(6, 1, 0), ld(7, 1, 0), ld(8, 1, 0)],
    );
    warmed.core.state_mut().regs[1] = DATA_VA;
    warmed.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    // Warm the TLB and prove hit (0 walk reads) before port replacement.
    assert!(matches!(
        warmed.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    warmed.clear_log();
    assert!(matches!(
        warmed.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        warmed.walk_reads(),
        0,
        "TLB should be warm before replacement"
    );

    // Replace fetch/data ports with a fresh counting backend via `set_physical_access`.
    let replaced_log = Arc::new(Mutex::new(PortLog::default()));
    let new_fetch: crate::core::SharedPhysicalAccess = Arc::new(Mutex::new(
        ValidatedPhysicalAccess::new(NativeRamBackend::new(warmed.ram.clone(), 0, RAM_SIZE)),
    ));
    let new_data: crate::core::SharedDataAccess =
        Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
            inner: NativeRamBackend::new(warmed.ram.clone(), 0, RAM_SIZE),
            log: replaced_log.clone(),
            on_mmio_write: Arc::new(Mutex::new(None)),
            on_sc: Arc::new(Mutex::new(None)),
        })));
    warmed.core.set_physical_access(new_fetch, new_data);
    assert!(!warmed.core.software_tlb_enabled());

    let pt_end = ((LEAF2_PPN + 1) * PAGE) - BASE;
    for step in 0..2 {
        replaced_log.lock().unwrap().data_reads.clear();
        assert!(matches!(
            warmed.core.step_outcome(),
            StepOutcome::InstructionRetired(_)
        ));
        let walks = replaced_log
            .lock()
            .unwrap()
            .data_reads
            .iter()
            .filter(|&&addr| addr < pt_end)
            .count();
        assert_eq!(
            walks, 6,
            "replacement port step {step} must issue all 6 physical walk reads"
        );
    }
    assert_eq!(warmed.core.state().regs[7], 0xBEEF);
    assert_eq!(warmed.core.state().regs[8], 0xBEEF);
}

#[test]
fn hart_tlb_failed_sc_and_mmio_store_cannot_hide_competing_pte_write() {
    // Must-Fix #2 regression:
    // (a) A failed `sc.d` at ordinary data RAM does NOT write RAM. If a competing
    //     host PTE write supplies the sole `+1` RAM write-generation increment during
    //     that failed SC, the Hart must NOT advance `ram_write_gen` and must
    //     invalidate the stale TLB entry.
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.gp_write(DATA_PA, 0x1111_0001);
    h.gp_write(DATA2_PA, 0x2222_0002);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0),   // 0: warm TLB with DATA_VA -> DATA_PA
            sc_d(6, 7, 1), // 1: no reservation -> SC fails; hook rewrites leaf_data -> DATA2_PA
            ld(8, 1, 0),   // 2: must miss stale TLB and read DATA2_PA (0x2222_0002)!
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[7] = 0x9999;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    // Step 0: populate TLB.
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[5], 0x1111_0001);

    // Install competing host PTE write triggered during SC (the sole `+1` write_gen bump).
    let ram_clone = h.ram.clone();
    let remapped_pte =
        ((DATA2_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    *h.on_sc.lock().unwrap() = Some(Box::new(move || {
        ram_clone
            .lock()
            .unwrap()
            .write_dword(leaf_data - BASE, remapped_pte)
            .unwrap();
    }));

    // Step 1: SC fails conditionally (rd = 1), host hook bumped RAM write_gen by +1.
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.core.state().regs[6],
        1,
        "SC without reservation must fail"
    );

    // Step 2: Next load MUST see the remapped PTE (0x2222_0002), not stale DATA_PA!
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.walk_reads(),
        6,
        "competing PTE write during failed SC must invalidate TLB"
    );
    assert_eq!(h.core.state().regs[8], 0x2222_0002);

    // (b) A successful store to MMIO (outside native RAM) does NOT write SimpleMemory.
    //     If a competing host PTE write supplies the sole `+1` generation increment
    //     during that MMIO store, the Hart must NOT advance `ram_write_gen`.
    const MMIO_VA: u64 = 0x6000;
    let mut h = Harness::new(true);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let leaf_data = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.install_4k(
        MMIO_VA,
        MOCK_MMIO_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    h.gp_write(DATA_PA, 0x3333_0003);
    h.gp_write(DATA2_PA, 0x4444_0004);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 1, 0), // 0: warm TLB with DATA_VA -> DATA_PA
            sd(7, 2, 0), // 1: MMIO store to MOCK_MMIO_PA; hook rewrites leaf_data -> DATA2_PA
            ld(8, 1, 0), // 2: must miss stale TLB and read DATA2_PA (0x4444_0004)!
        ],
    );
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[2] = MMIO_VA;
    h.core.state_mut().regs[7] = 0x55;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[5], 0x3333_0003);

    let ram_clone = h.ram.clone();
    *h.on_mmio_write.lock().unwrap() = Some(Box::new(move || {
        ram_clone
            .lock()
            .unwrap()
            .write_dword(leaf_data - BASE, remapped_pte)
            .unwrap();
    }));

    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    h.clear_log();
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.walk_reads(),
        6,
        "competing PTE write during MMIO store must invalidate TLB"
    );
    assert_eq!(h.core.state().regs[8], 0x4444_0004);
}

#[test]
fn software_tlb_clean_store_subrange_clips_around_pt_pages() {
    let mut tlb = SoftwareTlb::new();
    let pa_lo = 0x8000_0000u64;
    let pa_hi_incl = pa_lo + (2 * 1024 * 1024) - 1;
    let target = pa_lo + 0x10_0000;

    // With no tracked PT pages, the entire 2 MiB superpage is clean.
    assert_eq!(
        tlb.clean_store_subrange(pa_lo, pa_hi_incl, target),
        Some((pa_lo, pa_hi_incl))
    );

    // Record PT pages below (`+0x08_0000`) and above (`+0x14_0000`) target.
    let pte = PageTableEntry::from_raw(
        ((pa_lo >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V,
    );
    let pt_below = (pa_lo + 0x08_0000) >> 12;
    let pt_above = (pa_lo + 0x14_0000) >> 12;
    assert!(tlb.admit(
        0x1_0000_0000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        pte,
        21,
        &[pt_below, pt_above],
    ));

    assert_eq!(
        tlb.clean_store_subrange(pa_lo, pa_hi_incl, target),
        Some((pa_lo + 0x08_1000, pa_lo + 0x13_FFFF))
    );
    // Target landing directly on a tracked PT page must be rejected (`None`).
    assert_eq!(
        tlb.clean_store_subrange(pa_lo, pa_hi_incl, pa_lo + 0x08_0000),
        None
    );
    assert_eq!(
        tlb.clean_store_subrange(pa_lo, pa_hi_incl, pa_lo + 0x14_0000),
        None
    );
}

type DenyRule = (u64, u64, Option<PhysicalAccessKind>);
type PermissionCall = (u64, PhysicalAccessKind, PrivilegeMode);

#[derive(Debug)]
struct MockPermissionChecker {
    deny: Arc<Mutex<Vec<DenyRule>>>,
    calls: Arc<Mutex<Vec<PermissionCall>>>,
}

impl MockPermissionChecker {
    fn new() -> Self {
        Self {
            deny: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn deny_range(&self, start: u64, end_excl: u64, access: Option<PhysicalAccessKind>) {
        self.deny.lock().unwrap().push((start, end_excl, access));
    }

    fn clear_rules(&self) {
        self.deny.lock().unwrap().clear();
    }

    fn take_calls(&self) -> Vec<(u64, PhysicalAccessKind, PrivilegeMode)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl PhysicalPermissionChecker for MockPermissionChecker {
    fn check_physical(
        &self,
        paddr: u64,
        len: usize,
        access: PhysicalAccessKind,
        privilege: PrivilegeMode,
    ) -> Result<(), PhysicalPermissionFault> {
        self.calls.lock().unwrap().push((paddr, access, privilege));
        let access_end = paddr.saturating_add(len.max(1) as u64);
        let mut earliest_offending: Option<u64> = None;
        for &(start, end_excl, kind) in self.deny.lock().unwrap().iter() {
            if kind.is_none_or(|k| k == access) && paddr < end_excl && access_end > start {
                let first_byte = paddr.max(start);
                earliest_offending = Some(match earliest_offending {
                    Some(prev) => prev.min(first_byte),
                    None => first_byte,
                });
            }
        }
        if let Some(offending_paddr) = earliest_offending {
            return Err(PhysicalPermissionFault {
                paddr: offending_paddr,
                access,
                privilege,
            });
        }
        Ok(())
    }
}

#[test]
fn paging_mode_sv39_geometry_and_satp_warl_invariants() {
    assert_eq!(PagingMode::MAX_LEVELS, 5);
    assert_eq!(PagingMode::Bare.levels(), 0);
    assert!(!PagingMode::Bare.is_paged());
    assert_eq!(PagingMode::Bare.va_bits(), 64);
    assert_eq!(PagingMode::Bare.max_walk_reads(), 0);
    assert!(PagingMode::Bare.is_canonical(0x0000_0040_0000_0000));
    assert!(PagingMode::Bare.is_canonical(u64::MAX));

    let sv39 = PagingMode::Sv39;
    assert!(sv39.is_paged());
    assert_eq!(sv39.levels(), 3);
    assert_eq!(sv39.va_bits(), 39);
    assert_eq!(sv39.max_walk_reads(), 3);
    assert_eq!(sv39.level_shift(0), 12);
    assert_eq!(sv39.level_shift(1), 21);
    assert_eq!(sv39.level_shift(2), 30);
    assert_eq!(sv39.page_size(0), 4096);
    assert_eq!(sv39.page_size(1), 2 * 1024 * 1024);
    assert_eq!(sv39.page_size(2), 1024 * 1024 * 1024);

    assert!(sv39.is_canonical(0x0000_003F_FFFF_FFFF));
    assert!(sv39.is_canonical(0xFFFF_FFC0_0000_0000));
    assert!(!sv39.is_canonical(0x0000_0040_0000_0000));
    assert!(!sv39.is_canonical(0xFFFF_FFBF_FFFF_FFFF));

    let test_va = 0xFFFF_FFC0_4020_3456u64;
    assert_eq!(sv39.vpn(test_va, 2), 0x101);
    assert_eq!(sv39.vpn(test_va, 1), 0x001);
    assert_eq!(sv39.vpn(test_va, 0), 0x003);

    // 4 KiB leaf
    let pte_4k = pte_leaf(0x80011, flags::R);
    assert_eq!(
        sv39.build_physical_address(&pte_4k, test_va, 0),
        0x8001_1456
    );
    // 2 MiB megapage leaf (PPN[0] == 0)
    let pte_2m = pte_leaf(0x80200, flags::R);
    assert_eq!(
        sv39.build_physical_address(&pte_2m, test_va, 1),
        0x8020_3456
    );
    // 1 GiB gigapage leaf (PPN[1:0] == 0)
    let pte_1g = pte_leaf(0x80000, flags::R);
    assert_eq!(
        sv39.build_physical_address(&pte_1g, 0x0000_0000_8020_3456, 2),
        0x8020_3456
    );

    // satp.MODE decoding maps Bare=0, Sv39=8, Sv48=9, Sv57=10 gated by MaxPagingMode.
    assert_eq!(
        PagingMode::from_satp_capped(0, crate::isa::MaxPagingMode::Sv39),
        PagingMode::Bare
    );
    assert_eq!(
        PagingMode::from_satp_capped(SATP_MODE_SV39 << 60, crate::isa::MaxPagingMode::Sv39),
        PagingMode::Sv39
    );
    assert_eq!(
        PagingMode::from_satp_capped(SATP_MODE_SV48 << 60, crate::isa::MaxPagingMode::Sv39),
        PagingMode::Bare
    );
    assert_eq!(
        PagingMode::from_satp_capped(SATP_MODE_SV48 << 60, crate::isa::MaxPagingMode::Sv48),
        PagingMode::Sv48
    );
    assert_eq!(
        PagingMode::from_satp_capped(SATP_MODE_SV57 << 60, crate::isa::MaxPagingMode::Sv48),
        PagingMode::Bare
    );
    assert_eq!(
        PagingMode::from_satp_capped(SATP_MODE_SV57 << 60, crate::isa::MaxPagingMode::Sv57),
        PagingMode::Sv57
    );

    let mut h = Harness::new(false);
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, (9 << 60) | ROOT_PPN)
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), 0);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, (10 << 60) | ROOT_PPN)
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), 0);
}

#[test]
fn check_physical_denies_bare_fetch_load_store_with_zero_backend_access() {
    let mut h = Harness::new(false);
    let checker = Arc::new(MockPermissionChecker::new());
    h.core
        .set_physical_permission_checker(Some(checker.clone()));

    h.store_code(PROG_PA, &[ld(5, 1, 0), sd(6, 2, 0)]);
    h.gp_write(DATA_PA, 0xDEAD_BEEF);
    h.gp_write(DATA2_PA, 0x1111_2222);

    // 1. Bare fetch denial in Supervisor mode -> InstructionAccessFault, zero fetch issued.
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core.state_mut().pc = PROG_PA;
    h.core.state_mut().regs[1] = DATA_PA;
    h.core.state_mut().regs[2] = DATA2_PA;
    h.core.state_mut().regs[6] = 0xCAFE_BABE;

    checker.deny_range(PROG_PA, PROG_PA + PAGE, Some(PhysicalAccessKind::Fetch));
    h.clear_log();
    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::InstructionAccessFault)
            );
            assert_eq!(trap.mtval, PROG_PA);
        }
        other => panic!("expected InstructionAccessFault, got {other:?}"),
    }
    assert!(
        h.log.lock().unwrap().fetches.is_empty(),
        "denied Bare fetch must issue zero backend fetches"
    );

    // 2. Allow fetch, deny Bare Load -> LoadAccessFault, zero data_reads issued.
    checker.clear_rules();
    checker.deny_range(DATA_PA, DATA_PA + PAGE, Some(PhysicalAccessKind::DataRead));
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core.state_mut().pc = PROG_PA;
    h.clear_log();
    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
            assert_eq!(trap.mtval, DATA_PA);
        }
        other => panic!("expected LoadAccessFault, got {other:?}"),
    }
    assert!(
        h.log.lock().unwrap().data_reads.is_empty(),
        "denied Bare load must issue zero backend reads"
    );
    assert_eq!(h.core.state().regs[5], 0);

    // 3. Deny Bare Store -> StoreAccessFault, zero data_writes issued.
    checker.clear_rules();
    checker.deny_range(
        DATA2_PA,
        DATA2_PA + PAGE,
        Some(PhysicalAccessKind::DataWrite),
    );
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core.state_mut().pc = PROG_PA + 4;
    h.clear_log();
    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, DATA2_PA);
        }
        other => panic!("expected StoreAccessFault, got {other:?}"),
    }
    assert!(
        h.log.lock().unwrap().data_writes.is_empty(),
        "denied Bare store must issue zero backend writes"
    );
    assert_eq!(h.gp_read(DATA2_PA), 0x1111_2222);

    // 4. M-mode MPRV=1, MPP=User: fetch checks Machine, load checks User.
    checker.clear_rules();
    let _ = checker.take_calls();
    h.core.state_mut().privilege = PrivilegeMode::Machine;
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(machine::MSTATUS, mstatus::MPRV)
        .unwrap(); // MPP = 0 (User)
    h.core.state_mut().pc = PROG_PA;
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let calls = checker.take_calls();
    assert_eq!(
        calls,
        vec![
            (PROG_PA, PhysicalAccessKind::Fetch, PrivilegeMode::Machine),
            (DATA_PA, PhysicalAccessKind::DataRead, PrivilegeMode::User),
        ]
    );
}

#[test]
fn check_physical_denies_sv39_translated_final_pa_with_zero_backend_access() {
    for enable_tlb in [false, true] {
        let mut h = Harness::new(enable_tlb);
        h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
        h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
        h.install_4k(
            DATA2_VA,
            DATA2_PA,
            flags::R | flags::W | flags::A | flags::D,
        );
        h.gp_write(DATA_PA, 0xABCD_1234);
        h.gp_write(DATA2_PA, 0x5555_6666);
        h.store_code(PROG_PA, &[ld(5, 1, 0), sd(6, 2, 0)]);

        h.core.state_mut().regs[1] = DATA_VA;
        h.core.state_mut().regs[2] = DATA2_VA;
        h.core.state_mut().regs[6] = 0x7777_8888;
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);

        // Warm the TLB when enabled, then install checker (must invalidate TLB).
        if enable_tlb {
            assert!(matches!(
                h.core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert_eq!(h.core.state().regs[5], 0xABCD_1234);
            h.core.state_mut().regs[5] = 0;
        }

        let checker = Arc::new(MockPermissionChecker::new());
        h.core
            .set_physical_permission_checker(Some(checker.clone()));

        // Deny translated DATA_PA load -> LoadAccessFault, mtval == DATA_VA, zero read of DATA_PA.
        checker.deny_range(DATA_PA, DATA_PA + PAGE, Some(PhysicalAccessKind::DataRead));
        h.core.state_mut().pc = PROG_VA;
        h.clear_log();
        match h.core.step_outcome() {
            StepOutcome::TrapEntered(trap) => {
                assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
                assert_eq!(trap.mtval, DATA_VA);
            }
            other => panic!("expected LoadAccessFault (tlb={enable_tlb}), got {other:?}"),
        }
        assert!(
            !h.log.lock().unwrap().data_reads.contains(&(DATA_PA - BASE)),
            "denied Sv39 load must not read DATA_PA from backend"
        );
        assert_eq!(h.core.state().regs[5], 0);

        // Deny translated DATA2_PA store -> StoreAccessFault, mtval == DATA2_VA, zero writes.
        checker.clear_rules();
        checker.deny_range(
            DATA2_PA,
            DATA2_PA + PAGE,
            Some(PhysicalAccessKind::DataWrite),
        );
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA + 4);
        h.clear_log();
        match h.core.step_outcome() {
            StepOutcome::TrapEntered(trap) => {
                assert_eq!(
                    trap.cause,
                    Trap::Exception(ExceptionCause::StoreAccessFault)
                );
                assert_eq!(trap.mtval, DATA2_VA);
            }
            other => panic!("expected StoreAccessFault (tlb={enable_tlb}), got {other:?}"),
        }
        assert!(
            h.log.lock().unwrap().data_writes.is_empty(),
            "denied Sv39 store must not write DATA2_PA to backend"
        );
        assert_eq!(h.gp_read(DATA2_PA), 0x5555_6666);

        // Deny translated PROG_PA fetch -> InstructionAccessFault, mtval == PROG_VA, zero fetches.
        checker.clear_rules();
        checker.deny_range(PROG_PA, PROG_PA + PAGE, Some(PhysicalAccessKind::Fetch));
        h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
        h.clear_log();
        match h.core.step_outcome() {
            StepOutcome::TrapEntered(trap) => {
                assert_eq!(
                    trap.cause,
                    Trap::Exception(ExceptionCause::InstructionAccessFault)
                );
                assert_eq!(trap.mtval, PROG_VA);
            }
            other => panic!("expected InstructionAccessFault (tlb={enable_tlb}), got {other:?}"),
        }
        assert!(
            h.log.lock().unwrap().fetches.is_empty(),
            "denied Sv39 fetch must not fetch PROG_PA from backend"
        );

        // Even when TLB is already warm with the checker installed, flipping the
        // checker's policy dynamically still denies the TLB-hit physical address.
        if enable_tlb {
            checker.clear_rules();
            h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
            assert!(matches!(
                h.core.step_outcome(),
                StepOutcome::InstructionRetired(_)
            ));
            assert_eq!(h.core.state().regs[5], 0xABCD_1234);

            checker.deny_range(DATA_PA, DATA_PA + PAGE, Some(PhysicalAccessKind::DataRead));
            h.core.state_mut().pc = PROG_VA;
            h.core.state_mut().regs[5] = 0;
            h.clear_log();
            match h.core.step_outcome() {
                StepOutcome::TrapEntered(trap) => {
                    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
                    assert_eq!(trap.mtval, DATA_VA);
                }
                other => panic!("expected LoadAccessFault on TLB hit, got {other:?}"),
            }
            assert!(h.log.lock().unwrap().data_reads.is_empty());
            assert_eq!(h.core.state().regs[5], 0);
        }
    }

    // U-mode translated Load checks PTE reads as Supervisor and final PA as User.
    let mut h = Harness::new(false);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::U | flags::A);
    h.install_4k(DATA_VA, DATA_PA, flags::R | flags::U | flags::A);
    h.gp_write(DATA_PA, 0x42);
    h.store_code(PROG_PA, &[ld(5, 1, 0)]);
    h.core.state_mut().regs[1] = DATA_VA;
    h.enter_sv39(PrivilegeMode::User, PROG_VA);

    let checker = Arc::new(MockPermissionChecker::new());
    h.core
        .set_physical_permission_checker(Some(checker.clone()));
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    let calls = checker.take_calls();
    assert_eq!(calls.len(), 8); // 3 PTE reads + 1 PA for fetch, 3 PTE reads + 1 PA for load
    for &(pa, kind, priv_mode) in &calls[0..3] {
        assert!(pa < PROG_PA);
        assert_eq!(kind, PhysicalAccessKind::DataRead);
        assert_eq!(priv_mode, PrivilegeMode::Supervisor);
    }
    assert_eq!(
        calls[3],
        (PROG_PA, PhysicalAccessKind::Fetch, PrivilegeMode::User)
    );
    for &(pa, kind, priv_mode) in &calls[4..7] {
        assert!(pa < PROG_PA);
        assert_eq!(kind, PhysicalAccessKind::DataRead);
        assert_eq!(priv_mode, PrivilegeMode::Supervisor);
    }
    assert_eq!(
        calls[7],
        (DATA_PA, PhysicalAccessKind::DataRead, PrivilegeMode::User)
    );
}

#[test]
fn check_physical_denies_sv39_implicit_pte_read_and_ad_write_with_zero_pte_backend_access() {
    // 1. Deny root PTE read during U-mode fetch -> InstructionAccessFault, zero PTE reads.
    let mut h = Harness::new(false);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::U | flags::A);
    h.store_code(PROG_PA, &[ld(5, 1, 0)]);
    let checker = Arc::new(MockPermissionChecker::new());
    let root_pte_pa = ROOT_PPN * PAGE + ((PROG_VA >> 30) & 0x1ff) * 8;
    checker.deny_range(
        root_pte_pa,
        root_pte_pa + 8,
        Some(PhysicalAccessKind::DataRead),
    );
    h.core
        .set_physical_permission_checker(Some(checker.clone()));
    h.enter_sv39(PrivilegeMode::User, PROG_VA);
    h.clear_log();

    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::InstructionAccessFault)
            );
            assert_eq!(trap.mtval, PROG_VA);
        }
        other => panic!("expected InstructionAccessFault on root PTE denial, got {other:?}"),
    }
    assert!(
        h.log.lock().unwrap().data_reads.is_empty(),
        "denied root PTE read must issue zero backend reads"
    );
    assert!(h.log.lock().unwrap().fetches.is_empty());
    assert_eq!(
        checker.take_calls(),
        vec![(
            root_pte_pa,
            PhysicalAccessKind::DataRead,
            PrivilegeMode::Supervisor
        )]
    );

    // 2. Allow root/mid PTEs, deny leaf PTE read during load -> LoadAccessFault (not PageFault).
    let mut h = Harness::new(false);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let data_leaf_pte_pa =
        h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W | flags::A | flags::D);
    h.store_code(PROG_PA, &[ld(5, 1, 0)]);
    h.core.state_mut().regs[1] = DATA_VA;

    let checker = Arc::new(MockPermissionChecker::new());
    checker.deny_range(
        data_leaf_pte_pa,
        data_leaf_pte_pa + 8,
        Some(PhysicalAccessKind::DataRead),
    );
    h.core
        .set_physical_permission_checker(Some(checker.clone()));
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.clear_log();

    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
            assert_eq!(trap.mtval, DATA_VA);
        }
        other => panic!("expected LoadAccessFault on leaf PTE denial, got {other:?}"),
    }
    assert!(
        !h.log
            .lock()
            .unwrap()
            .data_reads
            .contains(&(data_leaf_pte_pa - BASE)),
        "denied leaf PTE read must not be issued to backend"
    );

    // 3. PTE has A=0, D=0: allow DataRead of PTE, deny DataWrite (implicit A/D update).
    let mut h = Harness::new(false);
    h.install_4k(PROG_VA, PROG_PA, flags::R | flags::X | flags::A);
    let ad_leaf_pte_pa = h.install_4k(DATA_VA, DATA_PA, flags::R | flags::W); // A=0, D=0
    let initial_pte = h.gp_read(ad_leaf_pte_pa);
    h.gp_write(DATA_PA, 0x9999);
    h.store_code(PROG_PA, &[ld(5, 1, 0), sd(6, 1, 0)]);
    h.core.state_mut().regs[1] = DATA_VA;
    h.core.state_mut().regs[6] = 0x1234;

    let checker = Arc::new(MockPermissionChecker::new());
    checker.deny_range(
        ad_leaf_pte_pa,
        ad_leaf_pte_pa + 8,
        Some(PhysicalAccessKind::DataWrite),
    );
    h.core
        .set_physical_permission_checker(Some(checker.clone()));

    // 3a. Load requires A=1 -> implicit A/D write denied -> LoadAccessFault, zero atomics.
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.clear_log();
    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
            assert_eq!(trap.mtval, DATA_VA);
        }
        other => panic!("expected LoadAccessFault on A/D write denial, got {other:?}"),
    }
    assert_eq!(
        h.log.lock().unwrap().atomics,
        0,
        "denied A/D update must issue zero LR/SC atomics"
    );
    assert_eq!(h.gp_read(ad_leaf_pte_pa), initial_pte);

    // 3b. Store requires A=1 && D=1 -> implicit A/D write denied -> StoreAccessFault, zero atomics.
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA + 4);
    h.clear_log();
    match h.core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, DATA_VA);
        }
        other => panic!("expected StoreAccessFault on A/D write denial, got {other:?}"),
    }
    assert_eq!(h.log.lock().unwrap().atomics, 0);
    assert_eq!(h.gp_read(ad_leaf_pte_pa), initial_pte);
    assert_eq!(h.gp_read(DATA_PA), 0x9999);
}

#[test]
fn physical_permission_checker_disables_fast_batch_and_restores_when_cleared() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.reset(0, 0);
    let gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(gen, 0, RAM_SIZE);

    assert!(
        core.can_run_fast_batch(),
        "fast batch should be eligible by default when no checker is installed"
    );

    let checker = Arc::new(MockPermissionChecker::new());
    core.set_physical_permission_checker(Some(checker));
    assert!(
        !core.can_run_fast_batch(),
        "installing a PhysicalPermissionChecker must disable run_fast_batch"
    );

    core.set_physical_permission_checker(None);
    assert!(
        core.can_run_fast_batch(),
        "clearing PhysicalPermissionChecker must restore fast batch eligibility"
    );
}

#[test]
fn check_physical_enforces_full_byte_span_for_aligned_misaligned_cbo_and_rmw_amo() {
    const BASE: u64 = 0x8000_0000;
    const TARGET_BLOCK: u64 = BASE + 0x2000;
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x8000)));
    let log = Arc::new(Mutex::new(PortLog::default()));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
        inner: NativeRamBackend::new(ram.clone(), BASE, 0x8000),
        log: log.clone(),
        on_mmio_write: Arc::new(Mutex::new(None)),
        on_sc: Arc::new(Mutex::new(None)),
    })));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(CountingBackend {
        inner: NativeRamBackend::new(ram.clone(), BASE, 0x8000),
        log: log.clone(),
        on_mmio_write: Arc::new(Mutex::new(None)),
        on_sc: Arc::new(Mutex::new(None)),
    })));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.set_isa_profile(crate::IsaProfile::Rva23Scalar)
        .unwrap();
    core.set_ram_window(BASE, 0x8000);
    core.set_physical_storage_alignment(BASE, 0x8000);
    core.reset(BASE, 0);

    // Enable CBZE/CBCFE/CBIE in menvcfg so cbo.* executes cleanly.
    core.state_mut()
        .csr
        .write(crate::csr::machine::MENVCFG, 0xF0)
        .unwrap();

    // Instructions at BASE:
    // +0x00: ld x5, 0(x10)           (aligned 8B load crossing 4B boundary)
    // +0x04: sd x6, 0(x10)           (misaligned 8B Zicclsm store crossing denied range)
    // +0x08: cbo.zero 0(x10)         (64B block with denied tail [block+32..block+64))
    // +0x0C: cbo.clean 0(x10)        (64B block: Read denied, Write allowed -> OK; both denied -> fault)
    // +0x10: amoadd.d x7, x6, (x10)  (RMW AMO: Read denied, Write allowed -> StoreAccessFault)
    let ld_x5_x10: u32 = (10u32 << 15) | (0b011 << 12) | (5 << 7) | 0x03;
    let sd_x6_x10: u32 = (6u32 << 20) | (10 << 15) | (0b011 << 12) | 0x23;
    let cbo_zero_x10: u32 = (0x004u32 << 20) | (10 << 15) | (0b010 << 12) | 0x0F;
    let cbo_clean_x10: u32 = (0x001u32 << 20) | (10 << 15) | (0b010 << 12) | 0x0F;
    let amoadd_d_x7_x6_x10: u32 = (6u32 << 20) | (10 << 15) | (0b011 << 12) | (7 << 7) | 0x2F;
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, ld_x5_x10).unwrap();
        mem.write_word(0x04, sd_x6_x10).unwrap();
        mem.write_word(0x08, cbo_zero_x10).unwrap();
        mem.write_word(0x0C, cbo_clean_x10).unwrap();
        mem.write_word(0x10, amoadd_d_x7_x6_x10).unwrap();
        for off in (0x2000..0x2040).step_by(8) {
            mem.write_dword(off, 0xAAAA_AAAA_AAAA_AAAA).unwrap();
        }
    }

    let checker = Arc::new(MockPermissionChecker::new());
    core.set_physical_permission_checker(Some(checker.clone()));

    // 1. Aligned 8B load at TARGET_BLOCK crossing 4B denied granule [TARGET_BLOCK+4..TARGET_BLOCK+8).
    checker.deny_range(
        TARGET_BLOCK + 4,
        TARGET_BLOCK + 8,
        Some(PhysicalAccessKind::DataRead),
    );
    core.state_mut().pc = BASE;
    core.state_mut().regs[10] = TARGET_BLOCK;
    log.lock().unwrap().data_reads.clear();
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
            assert_eq!(trap.mtval, TARGET_BLOCK + 4);
        }
        other => panic!("expected LoadAccessFault at second 4B granule, got {other:?}"),
    }
    assert!(log.lock().unwrap().data_reads.is_empty());

    // 2. Misaligned 8B Zicclsm store at TARGET_BLOCK - 2 crossing denied [TARGET_BLOCK..TARGET_BLOCK+64).
    checker.clear_rules();
    checker.deny_range(
        TARGET_BLOCK,
        TARGET_BLOCK + 64,
        Some(PhysicalAccessKind::DataWrite),
    );
    core.state_mut().pc = BASE + 0x04;
    core.state_mut().regs[10] = TARGET_BLOCK - 2;
    core.state_mut().regs[6] = 0x1122_3344_5566_7788;
    log.lock().unwrap().data_writes.clear();
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, TARGET_BLOCK);
        }
        other => panic!("expected StoreAccessFault on misaligned tail, got {other:?}"),
    }
    assert!(log.lock().unwrap().data_writes.is_empty());

    // 3. cbo.zero at TARGET_BLOCK + 8 with denied tail [TARGET_BLOCK+32..TARGET_BLOCK+64).
    //    Must trap StoreAccessFault with mtval = original rs1 (TARGET_BLOCK + 8) and zero writes.
    checker.clear_rules();
    checker.deny_range(
        TARGET_BLOCK + 32,
        TARGET_BLOCK + 64,
        Some(PhysicalAccessKind::DataWrite),
    );
    core.state_mut().pc = BASE + 0x08;
    core.state_mut().regs[10] = TARGET_BLOCK + 8;
    log.lock().unwrap().data_writes.clear();
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, TARGET_BLOCK + 8);
        }
        other => panic!("expected StoreAccessFault on cbo.zero denied tail, got {other:?}"),
    }
    assert!(log.lock().unwrap().data_writes.is_empty());
    assert_eq!(
        ram.lock().unwrap().read_dword(0x2000).unwrap(),
        0xAAAA_AAAA_AAAA_AAAA
    );

    // 4a. cbo.clean with DataRead denied but DataWrite allowed across block -> must retire!
    checker.clear_rules();
    checker.deny_range(
        TARGET_BLOCK,
        TARGET_BLOCK + 64,
        Some(PhysicalAccessKind::DataRead),
    );
    core.state_mut().pc = BASE + 0x0C;
    core.state_mut().regs[10] = TARGET_BLOCK + 12;
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));

    // 4b. cbo.clean with both DataRead and DataWrite denied on tail -> StoreAccessFault(mtval = rs1).
    checker.deny_range(
        TARGET_BLOCK + 48,
        TARGET_BLOCK + 64,
        Some(PhysicalAccessKind::DataWrite),
    );
    core.state_mut().pc = BASE + 0x0C;
    core.state_mut().regs[10] = TARGET_BLOCK + 12;
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, TARGET_BLOCK + 12);
        }
        other => {
            panic!("expected StoreAccessFault when cbo.clean has neither R nor W, got {other:?}")
        }
    }

    // 5. Read-modify-write amoadd.d when DataRead is denied (DataWrite allowed) -> StoreAccessFault, zero atomics.
    checker.clear_rules();
    checker.deny_range(
        TARGET_BLOCK,
        TARGET_BLOCK + 8,
        Some(PhysicalAccessKind::DataRead),
    );
    core.state_mut().pc = BASE + 0x10;
    core.state_mut().regs[10] = TARGET_BLOCK;
    log.lock().unwrap().atomics = 0;
    match core.step_outcome() {
        StepOutcome::TrapEntered(trap) => {
            assert_eq!(
                trap.cause,
                Trap::Exception(ExceptionCause::StoreAccessFault)
            );
            assert_eq!(trap.mtval, TARGET_BLOCK);
        }
        other => panic!("expected StoreAccessFault on RMW AMO with DataRead denied, got {other:?}"),
    }
    assert_eq!(log.lock().unwrap().atomics, 0);
}

#[derive(Clone, Copy)]
enum ExternalAdMode {
    Normal,
    ScAlwaysFails,
    LrReturnsMutated(u64),
}

#[derive(Default)]
struct ExternalAdLog {
    data_reads: Vec<u64>,
    data_writes: Vec<u64>,
    lr_addrs: Vec<u64>,
    sc_addrs: Vec<u64>,
}

impl ExternalAdLog {
    fn total_transactions(&self) -> usize {
        self.data_reads.len() + self.data_writes.len() + self.lr_addrs.len() + self.sc_addrs.len()
    }
}

struct ExternalAdTargetBackend {
    inner: NativeRamBackend,
    mode: ExternalAdMode,
    log: Arc<Mutex<ExternalAdLog>>,
}

impl PhysicalBackend for ExternalAdTargetBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let desc = request.descriptor();
        match desc.category {
            PhysicalAccessKind::DataRead => self.log.lock().unwrap().data_reads.push(desc.paddr),
            PhysicalAccessKind::DataWrite => self.log.lock().unwrap().data_writes.push(desc.paddr),
            PhysicalAccessKind::Fetch => {}
        }
        self.inner.transact(request)
    }
}

impl AtomicBackend for ExternalAdTargetBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        let paddr = request.paddr();
        match request.kind() {
            crate::physical::AtomicAccessKind::LoadReserved => {
                self.log.lock().unwrap().lr_addrs.push(paddr);
                let result = self.inner.transact_atomic(request)?;
                if let ExternalAdMode::LrReturnsMutated(mutated) = self.mode {
                    let snapshot = result
                        .snapshot()
                        .expect("NativeRamBackend LR provides snapshot");
                    return Ok(crate::physical::AtomicResponse::load_reserved_for(
                        request,
                        &mutated.to_le_bytes(),
                        snapshot,
                    ));
                }
                Ok(result)
            }
            crate::physical::AtomicAccessKind::StoreConditional => {
                self.log.lock().unwrap().sc_addrs.push(paddr);
                if matches!(self.mode, ExternalAdMode::ScAlwaysFails) {
                    return Ok(crate::physical::AtomicResponse::store_conditional_for(
                        request,
                        ConditionalStatus::Failure,
                    ));
                }
                self.inner.transact_atomic(request)
            }
            crate::physical::AtomicAccessKind::Rmw => self.inner.transact_atomic(request),
        }
    }
}

fn setup_external_ad_core(
    mode: ExternalAdMode,
) -> (
    RiscvCore,
    Arc<Mutex<SimpleMemory>>,
    Arc<Mutex<ExternalAdLog>>,
    u64,
) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let log = Arc::new(Mutex::new(ExternalAdLog::default()));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        ExternalAdTargetBackend {
            inner: NativeRamBackend::new(ram.clone(), 0, RAM_SIZE),
            mode,
            log: log.clone(),
        },
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.reset(0, BASE);
    core.state_mut().csr.write(machine::MTVEC, MTVEC).unwrap();

    // Install Sv39 mappings for PROG_VA (A=1) and DATA_VA (A=0, D=0).
    let vpn_prog = [
        (PROG_VA >> 12) & 0x1ff,
        (PROG_VA >> 21) & 0x1ff,
        (PROG_VA >> 30) & 0x1ff,
    ];
    let vpn_data = [
        (DATA_VA >> 12) & 0x1ff,
        (DATA_VA >> 21) & 0x1ff,
        (DATA_VA >> 30) & 0x1ff,
    ];
    {
        let mut mem = ram.lock().unwrap();
        mem.write_dword(
            (ROOT_PPN * PAGE + vpn_prog[2] * 8) - BASE,
            (MID_PPN << 10) | flags::V,
        )
        .unwrap();
        mem.write_dword(
            (MID_PPN * PAGE + vpn_prog[1] * 8) - BASE,
            (LEAF_PPN << 10) | flags::V,
        )
        .unwrap();
        mem.write_dword(
            (LEAF_PPN * PAGE + vpn_prog[0] * 8) - BASE,
            ((PROG_PA >> 12) << 10) | flags::R | flags::W | flags::X | flags::A | flags::V,
        )
        .unwrap();
        mem.write_dword(
            (ROOT_PPN * PAGE + vpn_data[2] * 8) - BASE,
            (MID_PPN << 10) | flags::V,
        )
        .unwrap();
        mem.write_dword(
            (MID_PPN * PAGE + vpn_data[1] * 8) - BASE,
            (LEAF_PPN << 10) | flags::V,
        )
        .unwrap();
        let data_leaf = LEAF_PPN * PAGE + vpn_data[0] * 8;
        mem.write_dword(
            data_leaf - BASE,
            ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::V,
        )
        .unwrap();
        mem.write_dword(DATA_PA - BASE, 0x1122_3344_5566_7788)
            .unwrap();
        // Store `ld x5, 0(x1)` and `sd x6, 8(x1)` at both PROG_PA (S-mode) and BARE_PA (MPRV).
        for base in [PROG_PA, BARE_PA] {
            mem.write_word(base - BASE, ld(5, 1, 0)).unwrap();
            mem.write_word(base + 4 - BASE, sd(6, 1, 8)).unwrap();
        }
    }
    let data_leaf = LEAF_PPN * PAGE + vpn_data[0] * 8;
    (core, ram, log, data_leaf)
}

#[test]
fn step9_ad_sc_failure_terminates_single_attempt_and_rolls_back() {
    // (a) External target returning ConditionalStatus::Failure on step-9 SC
    // must terminate in 1 attempt with SimulatorFailureKind::HostBackend,
    // issuing <= 5 data-walk transactions (3 PTE reads + 1 LR + 1 SC, no extra
    // walk read) and rolling back architectural state cleanly.
    let (mut core, ram, log, data_leaf) = setup_external_ad_core(ExternalAdMode::ScAlwaysFails);
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut()
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    // Use MPRV=1, MPP=S so fetch is bare and the data walk is the sole walk
    // on the data port (exact 5 transactions total).
    core.state_mut()
        .csr
        .write(
            machine::MSTATUS,
            mstatus::MPRV | (1u64 << mstatus::MPP_SHIFT),
        )
        .unwrap();
    core.state_mut().csr.write(machine::MINSTRET, 7).unwrap();
    core.state_mut().pc = BARE_PA;
    core.state_mut().regs[1] = DATA_VA;
    core.state_mut().regs[5] = 0xDEAD_BEEF_CAFE_BABE;
    let saved_res = crate::isa::rv64a::lr_sc::ReservationSet::new(
        DATA_PA - BASE,
        PhysicalWidth::Doubleword,
        None,
    );
    core.state_mut().reservation = Some(saved_res.clone());

    let StepOutcome::SimulatorFailure(failure) = core.step_outcome() else {
        panic!("step-9 SC failure must return SimulatorFailure");
    };
    assert_eq!(failure.kind, SimulatorFailureKind::HostBackend);
    assert_eq!(failure.pc, BARE_PA);

    let recorded = log.lock().unwrap();
    assert_eq!(recorded.data_reads.len(), 3, "exact 3 PTE walk reads");
    assert_eq!(recorded.lr_addrs, vec![data_leaf - BASE]);
    assert_eq!(recorded.sc_addrs, vec![data_leaf - BASE]);
    assert!(recorded.data_writes.is_empty());
    assert!(
        recorded.total_transactions() <= 5,
        "walk must stay within 5 transactions, got {}",
        recorded.total_transactions()
    );
    drop(recorded);

    // Architectural state rolled back cleanly.
    assert_eq!(core.state().pc, BARE_PA);
    assert_eq!(core.state().privilege, PrivilegeMode::Machine);
    assert_eq!(core.state().regs[5], 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(core.state().reservation, Some(saved_res));
    assert_eq!(core.state().csr.minstret_value(), 7);
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0);
    assert_eq!(core.state().csr.read(machine::MTVAL).unwrap(), 0);
    assert_eq!(
        ram.lock().unwrap().read_dword(data_leaf - BASE).unwrap() & (flags::A | flags::D),
        0,
        "failed SC must leave A/D bits clear"
    );
}

#[test]
fn step9_ad_lr_mutated_pte_aborts_immediately_without_sc_or_retry() {
    // (b) External target whose LR observes a mutated PTE (current != checked)
    // must terminate immediately with SimulatorFailureKind::HostBackend
    // without issuing SC or retrying.
    let mutated_pte = ((DATA2_PA >> 12) << 10) | flags::R | flags::W | flags::V;
    let (mut core, ram, log, data_leaf) =
        setup_external_ad_core(ExternalAdMode::LrReturnsMutated(mutated_pte));
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut()
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().pc = PROG_VA;
    core.state_mut().regs[1] = DATA_VA;
    core.state_mut().regs[5] = 0x1234_5678_9ABC_DEF0;

    let StepOutcome::SimulatorFailure(failure) = core.step_outcome() else {
        panic!("mutated PTE on LR must return SimulatorFailure");
    };
    assert_eq!(failure.kind, SimulatorFailureKind::HostBackend);
    assert_eq!(failure.pc, PROG_VA);

    let recorded = log.lock().unwrap();
    assert_eq!(
        recorded.data_reads.len(),
        6,
        "3 fetch walk reads + 3 data walk reads, no extra retry read"
    );
    assert_eq!(recorded.lr_addrs, vec![data_leaf - BASE]);
    assert!(
        recorded.sc_addrs.is_empty(),
        "mutated LR must abort without issuing SC"
    );
    assert!(recorded.data_writes.is_empty());
    drop(recorded);

    // Architectural state rolled back cleanly.
    assert_eq!(core.state().pc, PROG_VA);
    assert_eq!(core.state().privilege, PrivilegeMode::Supervisor);
    assert_eq!(core.state().regs[5], 0x1234_5678_9ABC_DEF0);
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    assert_eq!(core.state().csr.read(machine::MCAUSE).unwrap(), 0);
    assert_eq!(core.state().csr.read(machine::MEPC).unwrap(), 0);
    assert_eq!(
        ram.lock().unwrap().read_dword(data_leaf - BASE).unwrap() & (flags::A | flags::D),
        0
    );
}

#[test]
fn step9_ad_normal_sc_success_commits_and_translates() {
    // (c) Normal Sv39 A/D update (SC returns Success) commits A/D bits and
    // translates load and store identically.
    let (mut core, ram, log, data_leaf) = setup_external_ad_core(ExternalAdMode::Normal);
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut()
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().pc = PROG_VA;
    core.state_mut().regs[1] = DATA_VA;
    core.state_mut().regs[6] = 0xCAFE_BABE_1234_5678;

    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().regs[5], 0x1122_3344_5566_7788);
    assert_eq!(core.state().pc, PROG_VA + 4);
    assert_eq!(
        ram.lock().unwrap().read_dword(data_leaf - BASE).unwrap() & (flags::A | flags::D),
        flags::A
    );
    {
        let recorded = log.lock().unwrap();
        assert_eq!(recorded.lr_addrs, vec![data_leaf - BASE]);
        assert_eq!(recorded.sc_addrs, vec![data_leaf - BASE]);
    }

    // Next instruction (`sd x6, 8(x1)`) sets D via one more LR/SC attempt.
    assert!(matches!(
        core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(core.state().pc, PROG_VA + 8);
    assert_eq!(
        ram.lock().unwrap().read_dword(DATA_PA + 8 - BASE).unwrap(),
        0xCAFE_BABE_1234_5678
    );
    assert_eq!(
        ram.lock().unwrap().read_dword(data_leaf - BASE).unwrap() & (flags::A | flags::D),
        flags::A | flags::D
    );
    let recorded = log.lock().unwrap();
    assert_eq!(recorded.lr_addrs.len(), 2);
    assert_eq!(recorded.sc_addrs.len(), 2);
}

#[test]
fn software_tlb_svpbmt_upper_bits_and_epoch_invalidation() {
    let pte_nc = PageTableEntry::from_raw(
        (1u64 << 61) | (0x8_0010u64 << 10) | flags::V | flags::R | flags::W | flags::A | flags::D,
    );
    let pte_io = PageTableEntry::from_raw(
        (2u64 << 61) | (0x8_0011u64 << 10) | flags::V | flags::R | flags::A,
    );
    let pte_res = PageTableEntry::from_raw(
        (3u64 << 61) | (0x8_0012u64 << 10) | flags::V | flags::R | flags::A,
    );

    let mut tlb_off = SoftwareTlb::with_epochs(0, 0, 0, 0, false, false);
    assert!(!tlb_off.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_nc,
        12,
        &[],
    ));
    assert!(!tlb_off.admit(
        0x2000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_io,
        12,
        &[],
    ));

    let mut tlb_on = SoftwareTlb::with_epochs(0, 0, 0, 0, true, false);
    assert!(tlb_on.admit(
        0x1000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Store,
        pte_nc,
        12,
        &[],
    ));
    assert!(tlb_on.admit(
        0x2000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_io,
        12,
        &[],
    ));
    assert!(!tlb_on.admit(
        0x3000,
        0,
        PrivilegeMode::Supervisor,
        false,
        false,
        AccessKind::Load,
        pte_res,
        12,
        &[],
    ));

    let hit_nc = tlb_on
        .lookup(
            0x1234,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store,
        )
        .expect("PBMT=1 TLB hit");
    assert_eq!(hit_nc.ppn, 0x8_0010);
    assert_eq!(hit_nc.paddr, 0x8001_0234);

    let hit_io = tlb_on
        .lookup(
            0x2345,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
        )
        .expect("PBMT=2 TLB hit");
    assert_eq!(hit_io.ppn, 0x8_0011);
    assert_eq!(hit_io.paddr, 0x8001_1345);

    // Flipping svpbmt_enabled to false alone (with csr_epoch held at 0) must
    // invalidate cached PBMT entries.
    tlb_on.sync_epochs(0, 0, 0, 0, false, false);
    assert!(tlb_on
        .lookup(
            0x1234,
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Store
        )
        .is_none());
}

fn satp_sv48(ppn: u64) -> u64 {
    (SATP_MODE_SV48 << 60) | ppn
}

fn satp_sv57(ppn: u64) -> u64 {
    (SATP_MODE_SV57 << 60) | ppn
}

#[test]
fn satp_mode_warl_respects_max_paging_mode_and_retains_prior_value() {
    use crate::isa::MaxPagingMode;

    let mut h = Harness::new(false);
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    let initial_sv39 = satp_sv39(ROOT_PPN);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, initial_sv39)
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), initial_sv39);

    // Under MaxPagingMode::Sv39, writes requesting Sv48 or Sv57 retain the ENTIRE old satp.
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv48(ROOT2_PPN))
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), initial_sv39);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT2_PPN))
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), initial_sv39);

    // Raise capability to Sv48: accepts Sv48, still rejects Sv57.
    h.core.set_max_paging_mode(MaxPagingMode::Sv48).unwrap();
    let sv48_val = satp_sv48(ROOT2_PPN);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, sv48_val)
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), sv48_val);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT_PPN))
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), sv48_val);

    // Raise capability to Sv57: accepts Sv57.
    h.core.set_max_paging_mode(MaxPagingMode::Sv57).unwrap();
    let sv57_val = satp_sv57(ROOT_PPN);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, sv57_val)
        .unwrap();
    assert_eq!(h.core.state().csr.satp(), sv57_val);
}

#[test]
fn sv48_four_level_walk_512g_superpage_and_noncanonical_faults() {
    use crate::isa::MaxPagingMode;

    let mut h = Harness::new(true);
    h.core.set_max_paging_mode(MaxPagingMode::Sv48).unwrap();

    // Root=ROOT_PPN (L3), L2=MID_PPN, L1=LEAF_PPN, L0=ROOT2_PPN
    const L2_PPN: u64 = MID_PPN;
    const L1_PPN: u64 = LEAF_PPN;
    const L0_PPN: u64 = ROOT2_PPN;
    let va_4k: u64 = 0xFFFF_8012_3456_7000; // canonical high-half VA (bit 47 == 1)
    let vpn3 = (va_4k >> 39) & 0x1FF;
    let vpn2 = (va_4k >> 30) & 0x1FF;
    let vpn1 = (va_4k >> 21) & 0x1FF;
    let vpn0 = (va_4k >> 12) & 0x1FF;
    h.gp_write(ROOT_PPN * PAGE + vpn3 * 8, (L2_PPN << 10) | flags::V);
    h.gp_write(L2_PPN * PAGE + vpn2 * 8, (L1_PPN << 10) | flags::V);
    h.gp_write(L1_PPN * PAGE + vpn1 * 8, (L0_PPN << 10) | flags::V);
    h.gp_write(
        L0_PPN * PAGE + vpn0 * 8,
        ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V,
    );

    // 512 GiB superpage at L3 mapping low canonical VA 0x0000_0080_0000_0000 -> PA 0x8000_0000.
    //Wait: PA 0x8000_0000 is not 512 GiB aligned! Only PA 0x0000_0000_0000_0000 is 512 GiB aligned (ppn[26:0] == 0).
    // Verify valid 512 GiB leaf arithmetic (PPN = 0 -> identity low window) AND misaligned L3 leaf fault!
    let va_512g: u64 = 0x0000_0080_0000_0000; // vpn3 = 1 -> PA will be 0x8001_1000 when base PA=0
    let misaligned_l3_va: u64 = 0x0000_0100_0000_0000; // vpn3 = 2
    h.gp_write(
        ROOT_PPN * PAGE + ((va_512g >> 39) & 0x1FF) * 8,
        // PPN = 0 => ppn[26:0] == 0 (512 GiB aligned), offset bits [38:0] supply 0x8001_1000!
        flags::R | flags::W | flags::X | flags::A | flags::D | flags::V,
    );
    h.gp_write(
        ROOT_PPN * PAGE + ((misaligned_l3_va >> 39) & 0x1FF) * 8,
        // Misaligned PPN = 1 at level 3 (ppn[26:0] != 0) MUST fault.
        (1u64 << 10) | flags::R | flags::W | flags::A | flags::D | flags::V,
    );

    // Identity-map PROG_PA (2 MiB misaligned check: 4 KiB page under vpn3=0, vpn2=2, vpn1=0, vpn0=16)
    const PROG_L2: u64 = MID2_PPN;
    const PROG_L1: u64 = LEAF2_PPN;
    const PROG_L0: u64 = ROOT_PPN + 6;
    h.gp_write(
        ROOT_PPN * PAGE + ((PROG_PA >> 39) & 0x1FF) * 8,
        (PROG_L2 << 10) | flags::V,
    );
    h.gp_write(
        PROG_L2 * PAGE + ((PROG_PA >> 30) & 0x1FF) * 8,
        (PROG_L1 << 10) | flags::V,
    );
    h.gp_write(
        PROG_L1 * PAGE + ((PROG_PA >> 21) & 0x1FF) * 8,
        (PROG_L0 << 10) | flags::V,
    );
    h.gp_write(
        PROG_L0 * PAGE + ((PROG_PA >> 12) & 0x1FF) * 8,
        ((PROG_PA >> 12) << 10) | flags::R | flags::X | flags::A | flags::V,
    );

    h.gp_write(DATA_PA, 0xCAFE_BABE_1234_5678);
    // Program at PROG_PA:
    //   ld x5, 0(x10)   # loads va_4k (4-level walk)
    //   ld x6, 0(x11)   # loads 512G superpage VA -> DATA_PA
    //   ld x7, 0(x12)   # loads misaligned 512G VA -> traps LoadPageFault
    //   ld x8, 0(x13)   # loads non-canonical VA (bit47=1, upper=0) -> traps LoadPageFault
    h.store_code(
        PROG_PA,
        &[ld(5, 10, 0), ld(6, 11, 0), ld(7, 12, 0), ld(8, 13, 0)],
    );

    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv48(ROOT_PPN))
        .unwrap();
    h.core
        .state_mut()
        .csr
        .write(supervisor::STVEC, PROG_PA + 0x200)
        .unwrap();
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core.state_mut().pc = PROG_PA;
    h.core.state_mut().regs[10] = va_4k;
    h.core.state_mut().regs[11] = va_512g | (DATA_PA & ((1u64 << 39) - 1));
    h.core.state_mut().regs[12] = misaligned_l3_va;
    h.core.state_mut().regs[13] = 0x0000_8000_0000_0000; // Non-canonical for Sv48!

    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[5], 0xCAFE_BABE_1234_5678);

    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[6], 0xCAFE_BABE_1234_5678);

    // Step 3: misaligned 512 GiB L3 superpage must raise LoadPageFault in Supervisor.
    let s3 = h.core.step_transition(false).outcome;
    assert!(matches!(
        s3,
        StepOutcome::TrapEntered(ref t) if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
    ));
    // Re-enter Supervisor mode for next instruction (`ld x8, 0(x13)`).
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core.state_mut().pc = PROG_PA + 12;
    let s4 = h.core.step_transition(false).outcome;
    assert!(matches!(
        s4,
        StepOutcome::TrapEntered(ref t) if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
    ));
}

#[test]
fn sv57_five_level_walk_256t_superpage_svpbmt_svadu_and_noncanonical_faults() {
    use crate::csr::envcfg;
    use crate::isa::MaxPagingMode;

    let mut h = Harness::new(false);
    h.core
        .set_isa_profile(crate::isa::IsaProfile::Rva23Scalar)
        .unwrap();
    assert_eq!(h.core.max_paging_mode(), MaxPagingMode::Sv57);

    // Enable menvcfg.PBMTE so Svpbmt leaf checks run under Sv57.
    h.core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    h.core
        .state_mut()
        .csr
        .write(machine::MENVCFG, envcfg::PBMTE)
        .unwrap();

    // 5-level hierarchy (L4=ROOT_PPN -> L3 -> L2 -> L1 -> L0) for high canonical VA.
    const L3_PPN: u64 = MID_PPN;
    const L2_PPN: u64 = LEAF_PPN;
    const L1_PPN: u64 = ROOT2_PPN;
    const L0_PPN: u64 = MID2_PPN;
    let va_4k: u64 = 0xFF00_0010_0000_2000; // Canonical for Sv57 (bits 63..56 all 1)
    let vpn4 = (va_4k >> 48) & 0x1FF;
    let vpn3 = (va_4k >> 39) & 0x1FF;
    let vpn2 = (va_4k >> 30) & 0x1FF;
    let vpn1 = (va_4k >> 21) & 0x1FF;
    let vpn0 = (va_4k >> 12) & 0x1FF;
    h.gp_write(ROOT_PPN * PAGE + vpn4 * 8, (L3_PPN << 10) | flags::V);
    h.gp_write(L3_PPN * PAGE + vpn3 * 8, (L2_PPN << 10) | flags::V);
    h.gp_write(L2_PPN * PAGE + vpn2 * 8, (L1_PPN << 10) | flags::V);
    h.gp_write(L1_PPN * PAGE + vpn1 * 8, (L0_PPN << 10) | flags::V);
    // Clear A/D bits + set PBMT=NC (bit 61): Svadu must update A and D via LR/SC under Sv57!
    let leaf_pte_addr = L0_PPN * PAGE + vpn0 * 8;
    h.gp_write(
        leaf_pte_addr,
        (1u64 << 61) | ((DATA_PA >> 12) << 10) | flags::R | flags::W | flags::V,
    );

    // 256 TiB superpage at L4 (ppn = 0 => ppn[35:0] == 0) + misaligned 256 TiB leaf at vpn4=2.
    let va_256t: u64 = 0x0001_0000_0000_0000; // vpn4 = 1
    let va_256t_misaligned: u64 = 0x0002_0000_0000_0000; // vpn4 = 2
    h.gp_write(
        ROOT_PPN * PAGE + 8,
        flags::R | flags::W | flags::X | flags::A | flags::D | flags::V,
    );
    h.gp_write(
        ROOT_PPN * PAGE + 2 * 8,
        (1u64 << 10) | flags::R | flags::W | flags::A | flags::D | flags::V,
    );

    // Identity 256 TiB leaf at vpn4 = 0 covers PROG_PA for fetch under Sv57.
    h.gp_write(
        ROOT_PPN * PAGE,
        flags::R | flags::W | flags::X | flags::A | flags::D | flags::V,
    );

    h.gp_write(DATA_PA, 0x1122_3344_5566_7788);
    h.store_code(
        PROG_PA,
        &[
            ld(5, 10, 0),
            sd(5, 10, 8),
            ld(6, 11, 0),
            ld(7, 12, 0),
            ld(8, 13, 0),
        ],
    );

    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT_PPN))
        .unwrap();
    h.core
        .state_mut()
        .csr
        .write(supervisor::STVEC, PROG_PA + 0x200)
        .unwrap();
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core.state_mut().pc = PROG_PA;
    h.core.state_mut().regs[10] = va_4k;
    h.core.state_mut().regs[11] = va_256t + DATA_PA;
    h.core.state_mut().regs[12] = va_256t_misaligned;
    h.core.state_mut().regs[13] = 0x0080_0000_0000_0000; // Non-canonical for Sv57 (bit 55=0, bit 56=1)

    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[5], 0x1122_3344_5566_7788);
    assert_ne!(
        h.gp_read(leaf_pte_addr) & flags::A,
        0,
        "Svadu must set A under Sv57"
    );
    assert_eq!(h.gp_read(leaf_pte_addr) & flags::D, 0);

    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.gp_read(DATA_PA + 8), 0x1122_3344_5566_7788);
    assert_ne!(
        h.gp_read(leaf_pte_addr) & flags::D,
        0,
        "Svadu must set D under Sv57"
    );

    // 256 TiB superpage load
    assert!(matches!(
        h.core.step_transition(false).outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[6], 0x1122_3344_5566_7788);

    // Misaligned 256 TiB leaf -> LoadPageFault
    let s4 = h.core.step_transition(false).outcome;
    assert!(matches!(
        s4,
        StepOutcome::TrapEntered(ref t) if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
    ));

    // Non-canonical Sv57 VA -> LoadPageFault (re-enter Supervisor after previous trap).
    h.core
        .state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    h.core.state_mut().privilege = PrivilegeMode::Supervisor;
    h.core.state_mut().pc = PROG_PA + 16;
    let s5 = h.core.step_transition(false).outcome;
    assert!(matches!(
        s5,
        StepOutcome::TrapEntered(ref t) if t.cause == Trap::Exception(ExceptionCause::LoadPageFault)
    ));
}

#[test]
fn lowering_max_paging_mode_sanitizes_satp_and_caps_paging_mode() {
    use crate::isa::{IsaProfile, MaxPagingMode};

    let mut h = Harness::new(true);
    h.core.set_max_paging_mode(MaxPagingMode::Sv57).unwrap();
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT_PPN))
        .unwrap();
    assert_eq!(
        h.core.paging_mode(PrivilegeMode::Supervisor),
        PagingMode::Sv57
    );

    // Downgrading max_paging_mode clears unsupported Sv57 satp back to Bare.
    h.core.set_max_paging_mode(MaxPagingMode::Sv39).unwrap();
    assert_eq!(h.core.state().csr.satp(), 0);
    assert_eq!(
        h.core.paging_mode(PrivilegeMode::Supervisor),
        PagingMode::Bare
    );

    // Switching ISA profile from Rva23Scalar (Sv57) down to Rv64imafdc (Sv39) also sanitizes satp.
    let mut h = Harness::new(true);
    h.core.set_isa_profile(IsaProfile::Rva23Scalar).unwrap();
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT_PPN))
        .unwrap();
    assert_eq!(
        h.core.paging_mode(PrivilegeMode::Supervisor),
        PagingMode::Sv57
    );
    h.core.set_isa_profile(IsaProfile::Rv64imafdc).unwrap();
    assert_eq!(h.core.max_paging_mode(), MaxPagingMode::Sv39);
    assert_eq!(h.core.state().csr.satp(), 0);
    assert_eq!(
        h.core.paging_mode(PrivilegeMode::Supervisor),
        PagingMode::Bare
    );

    // Defense-in-depth: even if state_mut().csr is mutated out of band, paging_mode() caps at max_paging_mode.
    h.core
        .state_mut()
        .csr
        .set_max_paging_mode(MaxPagingMode::Sv57);
    h.core
        .state_mut()
        .csr
        .write(supervisor::SATP, satp_sv57(ROOT_PPN))
        .unwrap();
    assert_eq!(
        h.core.paging_mode(PrivilegeMode::Supervisor),
        PagingMode::Bare
    );
}

#[test]
fn gpa_tracking_matches_per_level_vs_pt_g_page_shifts() {
    let tracking = GpaTracking {
        gpa_vpn: 0x90000,
        g_page_shift: 12,
        vs_pt_gpa_vpns: [
            (0x8020_5000 >> 12) & superpage_vpn_mask(21),
            (0x8041_5000 >> 12) & superpage_vpn_mask(16),
            (0x0060_5000 >> 12) & superpage_vpn_mask(30),
            0x8050_2000 >> 12,
            0x8050_3000 >> 12,
        ],
        vs_pt_g_page_shifts: [21, 16, 30, 12, 0],
        vs_pt_gpa_count: 5,
    };

    // 2 MiB entry (0x8020_0000..0x803F_FFFF)
    assert!(tracking.matches_gpa(0x8020_0000));
    assert!(tracking.matches_gpa(0x8020_1000));
    assert!(tracking.matches_gpa(0x803F_F000));
    assert!(!tracking.matches_gpa(0x801F_F000));
    assert!(!tracking.matches_gpa(0x8040_0000));

    // 64 KiB SvNapot entry (0x8041_0000..0x8041_FFFF)
    assert!(tracking.matches_gpa(0x8041_0000));
    assert!(tracking.matches_gpa(0x8041_F000));
    assert!(!tracking.matches_gpa(0x8040_F000));
    assert!(!tracking.matches_gpa(0x8042_0000));

    // 1 GiB entry (0x0000_0000..0x3FFF_FFFF)
    assert!(tracking.matches_gpa(0x0000_0000));
    assert!(tracking.matches_gpa(0x3FFF_F000));
    assert!(!tracking.matches_gpa(0x4000_0000));

    // 4 KiB (shift=12) and Bare-shift (shift=0) require exact 4 KiB VPN match.
    assert!(tracking.matches_gpa(0x8050_2000));
    assert!(!tracking.matches_gpa(0x8050_1000));
    assert!(tracking.matches_gpa(0x8050_3000));
    assert!(!tracking.matches_gpa(0x8050_4000));

    // Data leaf GPA (0x9000_0000) still matches exactly.
    assert!(tracking.matches_gpa(0x9000_0000));
    assert!(!tracking.matches_gpa(0x9000_1000));
}
