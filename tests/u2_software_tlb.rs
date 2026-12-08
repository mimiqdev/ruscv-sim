//! U2 integration tests: Hart-owned software TLB through public `Machine`
//! native and TLM routes (`docs/dev-plan.md` D2/U2).
//!
//! Proves:
//! 1. Bit-for-bit architectural parity across `Transport::Native` (`observe = false`,
//!    software TLB active), `Transport::Native` (`observe = true`, zero bypass),
//!    and `Transport::Tlm` (`observe = false`, zero bypass) on a rich Sv39 workload
//!    covering 4 KiB / 2 MiB / 1 GiB pages, `SUM`/`MXR`/`MPRV`, fresh A/D updates,
//!    all four `SFENCE.VMA` forms, and `satp` switching.
//! 2. Zero bypass on `Transport::Tlm`: every fetch and data access in an Sv39 loop
//!    issues all three physical page-table walk reads to the blocking TLM target.
//! 3. External invalidation triggers on native `Machine`: host `write_mem`,
//!    `set_hart_state`, and `fresh_reset`.

#[allow(dead_code)]
mod common;

use common::public_elf;
use ruscv_sim::blocking::{
    BlockingCommand, BlockingDebug, BlockingDirectMemQuery, BlockingDirectMemResponse,
    BlockingTarget, BlockingTransaction, Femtoseconds, Transport, ZeroDelayRam,
};
use ruscv_sim::core::{PrivilegeMode, StepOutcome};
use ruscv_sim::csr::{machine, mstatus, supervisor, SATP_MODE_SV39};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::machine::{Machine, MachineConfig, PlatformKind};
use ruscv_sim::mmu::pte::flags;
use std::sync::{Arc, Mutex};

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000; // 128 KiB; BASE is both 2 MiB- and 1 GiB-aligned
const PAGE: u64 = 0x1000;

const ROOT_PPN: u64 = 0x80000;
const MID_PPN: u64 = 0x80001;
const LEAF_PPN: u64 = 0x80002;
const ROOT2_PPN: u64 = 0x80003;
const MID2_PPN: u64 = 0x80004;
const LEAF2_PPN: u64 = 0x80005;

const PROG_PA: u64 = 0x8001_0000;
const DATA_A_PA: u64 = 0x8001_1000;
const DATA_B_PA: u64 = 0x8001_2000;
const FRESH_PA: u64 = 0x8001_3000;
const USER_PA: u64 = 0x8001_4000;
const XONLY_PA: u64 = 0x8001_5000;
const MEGA_PA: u64 = BASE; // 2 MiB-aligned base; offsets +0x1_6000 and +0x1_7000 test distinct 4 KiB pages inside the megapage
const MEGA_OFF_A: u64 = 0x1_6000;
const MEGA_OFF_B: u64 = 0x1_7000;

const PROG_VA: u64 = 0x1000;
const DATA_VA: u64 = 0x2000;
const FRESH_VA: u64 = 0x3000;
const USER_VA: u64 = 0x4000;
const XONLY_VA: u64 = 0x5000;
const MEGA_VA: u64 = 0x0020_0000;
const GIGA_VA: u64 = 0x8000_0000;

fn satp_sv39(ppn: u64) -> u64 {
    (SATP_MODE_SV39 << 60) | ppn
}

fn addi(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x13
}

fn add(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x33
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

fn bne(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (1 << 12)
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63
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

fn ecall() -> u32 {
    0x0000_0073
}

fn encode_words(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

fn write_u64(buf: &mut [u8], guest_addr: u64, value: u64) {
    let off = (guest_addr - BASE) as usize;
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn install_4k(buf: &mut [u8], root: u64, mid: u64, leaf: u64, va: u64, pa: u64, perm: u64) -> u64 {
    let vpn = [(va >> 12) & 0x1ff, (va >> 21) & 0x1ff, (va >> 30) & 0x1ff];
    write_u64(buf, root * PAGE + vpn[2] * 8, (mid << 10) | flags::V);
    write_u64(buf, mid * PAGE + vpn[1] * 8, (leaf << 10) | flags::V);
    let leaf_addr = leaf * PAGE + vpn[0] * 8;
    write_u64(buf, leaf_addr, ((pa >> 12) << 10) | perm | flags::V);
    leaf_addr
}

fn install_2m(buf: &mut [u8], root: u64, mid: u64, va: u64, pa: u64, perm: u64) {
    let vpn2 = (va >> 30) & 0x1ff;
    let vpn1 = (va >> 21) & 0x1ff;
    write_u64(buf, root * PAGE + vpn2 * 8, (mid << 10) | flags::V);
    write_u64(
        buf,
        mid * PAGE + vpn1 * 8,
        ((pa >> 12) << 10) | perm | flags::V,
    );
}

fn install_1g(buf: &mut [u8], root: u64, va: u64, pa: u64, perm: u64) {
    let vpn2 = (va >> 30) & 0x1ff;
    write_u64(
        buf,
        root * PAGE + vpn2 * 8,
        ((pa >> 12) << 10) | perm | flags::V,
    );
}

/// Counting TLM target wrapping `ZeroDelayRam` that records every `b_transport`
/// read address so we can assert zero TLB bypass on the TLM route.
struct CountingTlmTarget {
    inner: ZeroDelayRam,
    read_addrs: Mutex<Vec<u64>>,
}

impl CountingTlmTarget {
    fn new() -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            read_addrs: Mutex::new(Vec::new()),
        }
    }

    fn clear_reads(&self) {
        self.read_addrs.lock().unwrap().clear();
    }

    fn reads_in_range(&self, start: u64, end_exclusive: u64) -> usize {
        self.read_addrs
            .lock()
            .unwrap()
            .iter()
            .filter(|&&addr| addr >= start && addr < end_exclusive)
            .count()
    }
}

impl BlockingTarget for CountingTlmTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }

    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        if transaction.command() == BlockingCommand::Read {
            self.read_addrs.lock().unwrap().push(transaction.address());
        }
        self.inner.b_transport(transaction);
    }

    fn transport_dbg(&self, transaction: &mut BlockingDebug<'_>) -> usize {
        self.inner.transport_dbg(transaction)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }

    fn get_direct_mem_ptr(&self, query: BlockingDirectMemQuery) -> BlockingDirectMemResponse {
        self.inner.get_direct_mem_ptr(query)
    }
}

/// Builds a 128 KiB RAM image rooted at `BASE` (`0x8000_0000`) with zeroed BSS,
/// then tests write their page tables, code, and data via `Machine::write_mem`
/// (which uses debug transport on TLM and direct storage on Native).
fn blank_test_image() -> Arc<LoadImage> {
    let elf = public_elf::elf_with_signature(&[0x0000_0013], 0, BASE, None, None, RAM_SIZE);
    Arc::new(LoadImage::parse(&elf).expect("parse 128 KiB test ELF"))
}

fn populate_machine_ram(machine: &Machine, image_ram: &[u8]) {
    // Write only non-zero 8-byte words so TLM debug writes stay O(written words).
    let mem = machine.memory().expect("machine host memory");
    let mut mem = mem.lock().expect("lock host memory");
    for (idx, chunk) in image_ram.as_chunks::<8>().0.iter().enumerate() {
        let word = u64::from_le_bytes(*chunk);
        if word != 0 {
            mem.write_dword((idx as u64) * 8, word)
                .expect("write test word");
        }
    }
}

#[test]
fn native_unobserved_observed_and_tlm_sv39_parity() {
    let mut ram = vec![0u8; RAM_SIZE];
    // Root table 1: 4 KiB code, 4 KiB data_a, fresh page (A=0,D=0), U=1 page, X-only page,
    // 2 MiB megapage, and 1 GiB identity superpage.
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        DATA_VA,
        DATA_A_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    let fresh_leaf = install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        FRESH_VA,
        FRESH_PA,
        flags::R | flags::W,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        USER_VA,
        USER_PA,
        flags::R | flags::W | flags::U | flags::A | flags::D,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        XONLY_VA,
        XONLY_PA,
        flags::X | flags::A,
    );
    install_2m(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        MEGA_VA,
        MEGA_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    install_1g(
        &mut ram,
        ROOT_PPN,
        GIGA_VA,
        BASE,
        flags::R | flags::W | flags::A | flags::D,
    );

    // Root table 2: maps DATA_VA -> DATA_B_PA instead of DATA_A_PA.
    install_4k(
        &mut ram,
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    install_4k(
        &mut ram,
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        DATA_VA,
        DATA_B_PA,
        flags::R | flags::W | flags::A | flags::D,
    );

    write_u64(&mut ram, DATA_A_PA, 10);
    write_u64(&mut ram, DATA_B_PA, 200);
    write_u64(&mut ram, FRESH_PA, 33);
    write_u64(&mut ram, USER_PA, 77);
    write_u64(&mut ram, XONLY_PA, 99);
    write_u64(&mut ram, MEGA_PA + MEGA_OFF_A, 400);
    write_u64(&mut ram, MEGA_PA + MEGA_OFF_B, 500);

    // S-mode workload exercising loops (TLB hits), fresh A/D updates, SUM/MXR,
    // superpages (2 MiB + 1 GiB), all 4 SFENCE.VMA forms, and satp switch.
    let code = [
        // Loop 4 times: accumulate DATA_VA (10 * 4 = 40) and store running sum to DATA_VA + 8.
        ld(10, 1, 0),    // 0: x10 = *DATA_VA
        add(11, 11, 10), // 1: x11 += x10
        sd(11, 1, 8),    // 2: *(DATA_VA + 8) = x11
        addi(2, 2, -1),  // 3: counter--
        bne(2, 0, -16),  // 4: loop back to 0
        // Fresh A/D page: load twice (sets A, then caches), store twice (sets D, then caches).
        ld(12, 3, 0),  // 5: x12 = *FRESH_VA (33)
        ld(13, 3, 0),  // 6: x13 = *FRESH_VA (33)
        sd(11, 3, 8),  // 7: *(FRESH_VA + 8) = 40
        sd(12, 3, 16), // 8: *(FRESH_VA + 16) = 33
        // 2 MiB megapage across two 4 KiB pages + 1 GiB identity superpage.
        ld(14, 4, 0), // 9: x14 = *MEGA_VA (400)
        ld(15, 5, 0), // 10: x15 = *(MEGA_VA + 0x4000) (500)
        ld(16, 6, 0), // 11: x16 = *DATA_B_PA via 1 GiB map (200)
        // Enable SUM, read USER_VA, clear SUM.
        csrs(supervisor::SSTATUS, 20), // 12: SUM=1
        ld(17, 7, 0),                  // 13: x17 = *USER_VA (77)
        csrc(supervisor::SSTATUS, 20), // 14: SUM=0
        // Enable MXR, read XONLY_VA, clear MXR.
        csrs(supervisor::SSTATUS, 21), // 15: MXR=1
        ld(18, 8, 0),                  // 16: x18 = *XONLY_VA (99)
        csrc(supervisor::SSTATUS, 21), // 17: MXR=0
        // Exercise all four SFENCE.VMA forms.
        sfence_vma(0, 0),  // 18
        sfence_vma(0, 22), // 19
        sfence_vma(1, 0),  // 20
        sfence_vma(1, 22), // 21
        // Switch satp to ROOT2_PPN and load DATA_VA -> must see DATA_B_PA (200)!
        csrw(supervisor::SATP, 23), // 22
        ld(19, 1, 0),               // 23: x19 = 200
        ecall(),                    // 24: end marker trap
    ];
    let code_bytes = encode_words(&code);
    let prog_off = (PROG_PA - BASE) as usize;
    ram[prog_off..prog_off + code_bytes.len()].copy_from_slice(&code_bytes);

    let image = blank_test_image();

    let run_machine = |config: MachineConfig, observe: bool| {
        let machine = Machine::new(config);
        machine.install(image.clone()).expect("install");
        let mut state = machine.inspect().unwrap().hart;
        state.privilege = PrivilegeMode::Supervisor;
        state.csr.set_privilege(PrivilegeMode::Machine);
        state
            .csr
            .write(supervisor::SATP, satp_sv39(ROOT_PPN))
            .unwrap();
        state.csr.set_privilege(PrivilegeMode::Supervisor);
        state.pc = PROG_VA;
        state.regs[1] = DATA_VA;
        state.regs[2] = 4; // loop iterations
        state.regs[3] = FRESH_VA;
        state.regs[4] = MEGA_VA + MEGA_OFF_A;
        state.regs[5] = MEGA_VA + MEGA_OFF_B;
        state.regs[6] = DATA_B_PA; // via 1 GiB identity map
        state.regs[7] = USER_VA;
        state.regs[8] = XONLY_VA;
        state.regs[20] = mstatus::SUM;
        state.regs[21] = mstatus::MXR;
        state.regs[22] = 0;
        state.regs[23] = satp_sv39(ROOT2_PPN);
        machine.set_hart_state(state).unwrap();
        machine.resume().unwrap();
        populate_machine_ram(&machine, &ram);

        let mut steps = 0usize;
        loop {
            let turn = machine.step(observe).unwrap();
            steps += 1;
            match turn.hart().outcome {
                StepOutcome::InstructionRetired(_) => {}
                StepOutcome::TrapEntered(_) => break,
                ref other => panic!("unexpected outcome at step {steps}: {other:?}"),
            }
            assert!(steps < 200, "workload did not reach ecall");
        }
        let insp = machine.inspect().unwrap();
        let fresh_pte = u64::from_le_bytes(
            machine
                .read_mem(fresh_leaf - BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let data_sum = u64::from_le_bytes(
            machine
                .read_mem(DATA_A_PA + 8 - BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let fresh_stored = u64::from_le_bytes(
            machine
                .read_mem(FRESH_PA + 8 - BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        (steps, insp.hart, fresh_pte, data_sum, fresh_stored)
    };

    let (steps_unobs, hart_unobs, pte_unobs, sum_unobs, fresh_unobs) =
        run_machine(MachineConfig::new(PlatformKind::Native), false);
    let (steps_obs, hart_obs, pte_obs, sum_obs, fresh_obs) =
        run_machine(MachineConfig::new(PlatformKind::Native), true);

    let tlm_target = Arc::new(CountingTlmTarget::new());
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native);
    tlm_cfg.transport = Transport::Tlm(tlm_target);
    let (steps_tlm, hart_tlm, pte_tlm, sum_tlm, fresh_tlm) = run_machine(tlm_cfg, false);

    // Architectural values check.
    assert_eq!(hart_unobs.regs[11], 40);
    assert_eq!(hart_unobs.regs[12], 33);
    assert_eq!(hart_unobs.regs[13], 33);
    assert_eq!(hart_unobs.regs[14], 400);
    assert_eq!(hart_unobs.regs[15], 500);
    assert_eq!(hart_unobs.regs[16], 200);
    assert_eq!(hart_unobs.regs[17], 77);
    assert_eq!(hart_unobs.regs[18], 99);
    assert_eq!(hart_unobs.regs[19], 200);
    assert_eq!(pte_unobs & (flags::A | flags::D), flags::A | flags::D);
    assert_eq!(sum_unobs, 40);
    assert_eq!(fresh_unobs, 40);

    // Exact parity across Native unobserved (TLB), Native observed (no TLB), and TLM (no TLB).
    assert_eq!(steps_unobs, steps_obs);
    assert_eq!(steps_unobs, steps_tlm);
    assert_eq!(hart_unobs.regs, hart_obs.regs);
    assert_eq!(hart_unobs.regs, hart_tlm.regs);
    assert_eq!(hart_unobs.pc, hart_obs.pc);
    assert_eq!(hart_unobs.pc, hart_tlm.pc);
    assert_eq!(
        hart_unobs.csr.read(machine::MSTATUS).ok(),
        hart_obs.csr.read(machine::MSTATUS).ok()
    );
    assert_eq!(
        hart_unobs.csr.read(machine::MSTATUS).ok(),
        hart_tlm.csr.read(machine::MSTATUS).ok()
    );
    assert_eq!(
        hart_unobs.csr.read(machine::MINSTRET).ok(),
        hart_obs.csr.read(machine::MINSTRET).ok()
    );
    assert_eq!(
        hart_unobs.csr.read(machine::MINSTRET).ok(),
        hart_tlm.csr.read(machine::MINSTRET).ok()
    );
    assert_eq!(pte_unobs, pte_obs);
    assert_eq!(pte_unobs, pte_tlm);
    assert_eq!(sum_unobs, sum_obs);
    assert_eq!(sum_unobs, sum_tlm);
    assert_eq!(fresh_unobs, fresh_obs);
    assert_eq!(fresh_unobs, fresh_tlm);
}

#[test]
fn tlm_route_never_bypasses_page_table_walks() {
    let mut ram = vec![0u8; RAM_SIZE];
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        DATA_VA,
        DATA_A_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    write_u64(&mut ram, DATA_A_PA, 7);

    // 4-instruction loop executed 8 times under `rv64ima` (1 fetch per instruction,
    // plus 1 data access on `ld` and 1 on `sd` per iteration).
    let code = [
        ld(10, 1, 0),   // 3 fetch walk reads + 3 data walk reads
        sd(10, 1, 8),   // 3 fetch walk reads + 3 data walk reads
        addi(2, 2, -1), // 3 fetch walk reads
        bne(2, 0, -12), // 3 fetch walk reads
    ];
    let code_bytes = encode_words(&code);
    let prog_off = (PROG_PA - BASE) as usize;
    ram[prog_off..prog_off + code_bytes.len()].copy_from_slice(&code_bytes);

    let target = Arc::new(CountingTlmTarget::new());
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.isa = ruscv_sim::IsaProfile::Rv64ima;
    config.transport = Transport::Tlm(target.clone());

    let machine = Machine::new(config);
    machine.install(blank_test_image()).unwrap();
    let mut state = machine.inspect().unwrap().hart;
    state.privilege = PrivilegeMode::Supervisor;
    state.csr.set_privilege(PrivilegeMode::Machine);
    state
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    state.csr.set_privilege(PrivilegeMode::Supervisor);
    state.pc = PROG_VA;
    state.regs[1] = DATA_VA;
    state.regs[2] = 8;
    machine.set_hart_state(state).unwrap();
    machine.resume().unwrap();
    populate_machine_ram(&machine, &ram);

    target.clear_reads();
    for _ in 0..(8 * 4) {
        let turn = machine.step(false).unwrap();
        assert!(matches!(
            turn.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    // Every single instruction fetch (32) + every ld/sd (16) = 48 translations,
    // each issuing 3 walk reads inside [ROOT_PPN*PAGE, (LEAF_PPN+1)*PAGE) = 144 reads.
    let pt_reads = target.reads_in_range(ROOT_PPN * PAGE, (LEAF_PPN + 1) * PAGE);
    assert_eq!(
        pt_reads,
        48 * 3,
        "TLM route must issue every physical page-table walk read with zero bypass"
    );
}

#[test]
fn machine_external_write_mem_set_hart_state_and_fresh_reset_invalidate_tlb() {
    let mut ram = vec![0u8; RAM_SIZE];
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    let leaf_data = install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        DATA_VA,
        DATA_A_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    install_4k(
        &mut ram,
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    install_4k(
        &mut ram,
        ROOT2_PPN,
        MID2_PPN,
        LEAF2_PPN,
        DATA_VA,
        DATA_B_PA,
        flags::R | flags::W | flags::A | flags::D,
    );

    write_u64(&mut ram, DATA_A_PA, 0xAAAA_1111);
    write_u64(&mut ram, DATA_B_PA, 0xBBBB_2222);

    let code = [ld(5, 1, 0), ld(6, 1, 0), ld(7, 1, 0), ld(8, 1, 0)];
    let code_bytes = encode_words(&code);
    let prog_off = (PROG_PA - BASE) as usize;
    ram[prog_off..prog_off + code_bytes.len()].copy_from_slice(&code_bytes);

    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(blank_test_image()).unwrap();

    let configure_s = |m: &Machine, root_ppn: u64| {
        let mut state = m.inspect().unwrap().hart;
        state.privilege = PrivilegeMode::Supervisor;
        state.csr.set_privilege(PrivilegeMode::Machine);
        state
            .csr
            .write(supervisor::SATP, satp_sv39(root_ppn))
            .unwrap();
        state.csr.set_privilege(PrivilegeMode::Supervisor);
        state.pc = PROG_VA;
        state.regs[1] = DATA_VA;
        m.set_hart_state(state).unwrap();
        m.resume().unwrap();
    };
    configure_s(&machine, ROOT_PPN);
    populate_machine_ram(&machine, &ram);

    // Step 0 & 1: populate and hit TLB (sees DATA_A_PA = 0xAAAA_1111).
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(machine.inspect().unwrap().hart.regs[5], 0xAAAA_1111);
    assert_eq!(machine.inspect().unwrap().hart.regs[6], 0xAAAA_1111);

    // Competing host RAM write via `Machine::write_mem` remaps DATA_VA -> DATA_B_PA without SFENCE.
    let pte_b = ((DATA_B_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    machine
        .write_mem(leaf_data - BASE, &pte_b.to_le_bytes())
        .unwrap();
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        machine.inspect().unwrap().hart.regs[7],
        0xBBBB_2222,
        "host write_mem must invalidate TLB"
    );

    // `fresh_reset()` drops stale TLB state and restores clean RAM; re-populating
    // the original mapping (`DATA_VA -> DATA_A_PA`) observes `0xAAAA_1111`.
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.fresh_reset().unwrap();
    configure_s(&machine, ROOT_PPN);
    populate_machine_ram(&machine, &ram);
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        machine.inspect().unwrap().hart.regs[5],
        0xAAAA_1111,
        "fresh_reset must invalidate TLB"
    );

    // `set_hart_state` switching satp to ROOT2_PPN must invalidate TLB.
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    configure_s(&machine, ROOT2_PPN);
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        machine.inspect().unwrap().hart.regs[5],
        0xBBBB_2222,
        "set_hart_state must invalidate TLB"
    );
}

#[test]
fn native_machine_does_not_cache_mmio_backed_pte_in_clint_mtimecmp() {
    // Must-Fix #3 regression:
    // CLINT `mtimecmp` (0x0200_4000, PPN 0x02004) accepts 8-byte reads/writes
    // on the native bus and never bumps `SimpleMemory::write_generation`.
    // Pointing L1[0] at PPN 0x02004 places the leaf PTE for VA 0x0000 inside
    // `mtimecmp`. The walk must succeed normally without admitting that
    // MMIO-backed translation into the software TLB, so rewriting `mtimecmp`
    // immediately changes subsequent loads without `SFENCE.VMA`.
    const CLINT_MTIMECMP_PA: u64 = ruscv_sim::SYSTEM_BUS_CLINT_BASE + 0x4000;
    const CLINT_MTIMECMP_PPN: u64 = CLINT_MTIMECMP_PA >> 12;
    const MMIO_PTE_VA: u64 = 0x0000; // VPN[2]=0, VPN[1]=0, VPN[0]=0 -> reads mtimecmp!

    let mut ram = vec![0u8; RAM_SIZE];
    // Root L2[0] -> MID_PPN.
    write_u64(&mut ram, ROOT_PPN * PAGE, (MID_PPN << 10) | flags::V);
    // L1[0] -> CLINT_MTIMECMP_PPN (so VA 0x0000 walks through CLINT mtimecmp!).
    // Place S-mode code and the CLINT mapping in VPN[1]=1 backed by normal RAM LEAF_PPN.
    const S_PROG_VA: u64 = 0x0020_1000;
    const S_CLINT_VA: u64 = 0x0020_6000;
    write_u64(
        &mut ram,
        MID_PPN * PAGE,
        (CLINT_MTIMECMP_PPN << 10) | flags::V,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        S_PROG_VA,
        PROG_PA,
        flags::R | flags::X | flags::A,
    );
    install_4k(
        &mut ram,
        ROOT_PPN,
        MID_PPN,
        LEAF_PPN,
        S_CLINT_VA,
        CLINT_MTIMECMP_PA,
        flags::R | flags::W | flags::A | flags::D,
    );

    write_u64(&mut ram, DATA_A_PA, 0xAAAA_1111);
    write_u64(&mut ram, DATA_B_PA, 0xBBBB_2222);

    let pte_a = ((DATA_A_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    let pte_b = ((DATA_B_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;

    // Guest code in S-mode:
    // 0: sd x10, 0(x2)  -> write pte_a into CLINT mtimecmp
    // 1: ld x5,  0(x1)  -> translate VA 0x0000 via mtimecmp -> DATA_A_PA (0xAAAA_1111)
    // 2: sd x11, 0(x2)  -> rewrite CLINT mtimecmp to pte_b (NO SFENCE.VMA, NO RAM write!)
    // 3: ld x6,  0(x1)  -> translate VA 0x0000 via mtimecmp -> MUST observe DATA_B_PA (0xBBBB_2222)!
    let code = [sd(10, 2, 0), ld(5, 1, 0), sd(11, 2, 0), ld(6, 1, 0)];
    let code_bytes = encode_words(&code);
    let prog_off = (PROG_PA - BASE) as usize;
    ram[prog_off..prog_off + code_bytes.len()].copy_from_slice(&code_bytes);

    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(blank_test_image()).unwrap();
    let mut state = machine.inspect().unwrap().hart;
    state.privilege = PrivilegeMode::Supervisor;
    state.csr.set_privilege(PrivilegeMode::Machine);
    state
        .csr
        .write(supervisor::SATP, satp_sv39(ROOT_PPN))
        .unwrap();
    state.csr.set_privilege(PrivilegeMode::Supervisor);
    state.pc = S_PROG_VA;
    state.regs[1] = MMIO_PTE_VA;
    state.regs[2] = S_CLINT_VA;
    state.regs[10] = pte_a;
    state.regs[11] = pte_b;
    machine.set_hart_state(state).unwrap();
    machine.resume().unwrap();
    populate_machine_ram(&machine, &ram);

    for step in 0..4 {
        let turn = machine.step(false).unwrap();
        assert!(
            matches!(turn.hart().outcome, StepOutcome::InstructionRetired(_)),
            "step {step} failed: {:?}",
            turn.hart().outcome
        );
    }
    let final_hart = machine.inspect().unwrap().hart;
    assert_eq!(final_hart.regs[5], 0xAAAA_1111);
    assert_eq!(
        final_hart.regs[6], 0xBBBB_2222,
        "MMIO-backed leaf PTE in CLINT mtimecmp must never be cached in software TLB"
    );
}
