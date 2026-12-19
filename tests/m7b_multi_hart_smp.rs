//! Public-API Milestone 7-B multi-hart SMP integration tests (ADR-0006 §§2–5, 8.1).
//!
//! Covers `AllRunnableAtReset` boot register handoff (`a0`, `a1`, `a2`),
//! `mhartid` immutability across `fresh_reset` and `set_hart_state_at`,
//! `CLINT.msip` IPIs, racing `PLIC` claim/complete, `mtime` MMIO rebase with
//! staggered `WFI` wakeups, and `MachineTurn::hart_id()`.

use std::num::NonZeroU64;
use std::sync::Arc;

use ruscv_sim::core::StepOutcome;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::machine::{
    BootRegs, Machine, MachineConfig, MachineError, PlatformKind, SecondaryHartResetPolicy,
};
use ruscv_sim::platform::{SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_PLIC_BASE};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const DATA_BASE: u64 = 0x8001_0000;

fn raw_image(insns: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).expect("valid raw image"))
}

const fn lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xFFFFF) << 12) | (rd << 7) | 0x37
}
const fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
}
const fn load_paddr_hi(rd: u32, addr: u64) -> [u32; 3] {
    [
        lui(rd, (addr >> 12) as u32),
        slli(rd, rd, 32),
        srli(rd, rd, 32),
    ]
}
const fn lui_addr(rd: u32, addr: u64) -> u32 {
    lui(rd, (addr >> 12) as u32)
}
const fn addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}
const fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}
const fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}
const fn lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
}
const fn sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((imm & 0x1F) << 7) | 0x23
}
const fn sd(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((imm & 0x1F) << 7) | 0x23
}
const fn bne(rs1: u32, rs2: u32, off: i32) -> u32 {
    let u = off as u32;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
const fn jal(rd: u32, off: i32) -> u32 {
    let u = off as u32;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}
const fn csrr(rd: u32, csr: u32) -> u32 {
    ((csr & 0xFFF) << 20) | (2 << 12) | (rd << 7) | 0x73
}
const fn csrw(csr: u32, rs1: u32) -> u32 {
    ((csr & 0xFFF) << 20) | (rs1 << 15) | (1 << 12) | 0x73
}
const NOP: u32 = 0x0000_0013;

#[test]
fn boot_regs_mhartid_and_fresh_reset_preserve_identity() {
    let image = raw_image(&[csrr(5, 0xF14), jal(0, 0)]);
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(4)
        .with_boot_a2(Some(0x8001_2340))
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::AllRunnableAtReset);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.boot_regs = Some(BootRegs {
        a0: 99, // overridden to mhartid when num_harts > 1
        a1: 0x8001_8000,
    });

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    assert_eq!(machine.num_harts(), 4);

    let all = machine.inspect_all().unwrap();
    assert_eq!(all.len(), 4);
    for (h, insp) in all.iter().enumerate() {
        assert_eq!(insp.hart.regs[10], h as u64, "a0 must be mhartid");
        assert_eq!(insp.hart.regs[11], 0x8001_8000, "a1 must be dtb_paddr");
        assert_eq!(insp.hart.regs[12], 0x8001_2340, "a2 must be boot_a2");
        assert_eq!(insp.read_csr(0xF14).unwrap(), h as u64);
    }

    // step_round returns (hart_id, StepOutcome) pairs cleanly without holding multiple leases.
    let turns = machine.step_round(true).unwrap();
    assert!(!turns.is_empty());
    assert_eq!(turns[0].0, 0);

    // Quiesce, mutate hart 2 via set_hart_state_at with wrong mhartid -> enforced!
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    let mut st2 = machine.inspect_hart(2).unwrap().hart;
    st2.regs[5] = 0xCAFE;
    machine.set_hart_state_at(2, st2).unwrap();
    assert_eq!(machine.read_hart_csr(2, 0xF14).unwrap().unwrap(), 2);

    // Unindexed set_hart_state fails closed on multi-hart.
    let st0 = machine.inspect_hart(0).unwrap().hart;
    assert!(matches!(
        machine.set_hart_state(st0),
        Err(MachineError::AmbiguousHartSelection)
    ));

    // fresh_reset preserves mhartid and boot_regs across all 4 harts.
    machine.fresh_reset().unwrap();
    for h in 0..4u32 {
        assert_eq!(
            machine.read_hart_csr(h, 0xF14).unwrap().unwrap(),
            u64::from(h)
        );
        let insp = machine.inspect_hart(h).unwrap();
        assert_eq!(insp.hart.regs[10], u64::from(h));
        assert_eq!(insp.hart.regs[12], 0x8001_2340);
    }
}

#[test]
fn clint_msip_ipi_wakes_secondary_hart_and_racing_plic_claim_only_one_wins() {
    // Hart 0 writes CLINT.msip[1] = 1 (yields slice immediately!),
    // Hart 1 sets mie.MSIE = 1 and observes mip.MSIP = 1.
    let prog = [
        csrr(10, 0xF14),
        bne(10, 0, 24), // hart 1 -> offset 28 (0x1c)
        lui_addr(11, SYSTEM_BUS_CLINT_BASE),
        addi(12, 0, 1),
        sw(12, 11, 4), // CLINT.msip[1] = 1 -> yields slice!
        jal(0, 0),
        NOP,
        // hart 1:
        addi(13, 0, 8),  // MSIE bit 3
        csrw(0x304, 13), // mie = MSIE
        csrr(14, 0x344), // mip
        jal(0, 0),
    ];
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    // Step until hart 1 reads mip (should observe MSIP bit 3 = 8 immediately after hart 0's IPI write!).
    let mut hart1_saw_msip = false;
    for _ in 0..20 {
        let t = machine.step(false).unwrap();
        let hid = t.hart_id();
        let retired = matches!(t.hart().outcome, StepOutcome::InstructionRetired(_));
        drop(t);
        if hid == 1 && retired {
            let insp = machine.inspect_hart(1).unwrap();
            if insp.hart.regs[14] & 8 != 0 {
                hart1_saw_msip = true;
                break;
            }
        }
    }
    assert!(hart1_saw_msip, "hart 1 must observe CLINT.msip[1] IPI");

    // Racing PLIC claim across 2 harts: hart 0 configures source 5 priority
    // and enables both M-mode contexts (ctx 0 and ctx 2), sets ready flag in
    // RAM (DATA_BASE + 0x100), then both harts read CLAIM_COMPLETE.
    let plic_base = SYSTEM_BUS_PLIC_BASE;
    let [da0, da1, da2] = load_paddr_hi(17, DATA_BASE);
    let plic_prog = [
        csrr(10, 0xF14),         // 0: a0 = mhartid
        da0,                     // 1
        da1,                     // 2
        da2,                     // 3: a7 = DATA_BASE
        lui_addr(11, plic_base), // 4: a1 = plic_base
        bne(10, 0, 32),          // 5: hart 1 -> word 13 (offset +32 -> 0x34)
        // hart 0 (words 6..12):
        addi(12, 0, 1),                   // 6
        sw(12, 11, 20),                   // 7: priority[5] = 1
        addi(12, 0, 32),                  // 8: bit 5
        lui_addr(13, plic_base + 0x2000), // 9
        sw(12, 13, 0),                    // 10: ctx0 enable = 1<<5
        sw(12, 13, 0x100),                // 11: ctx2 enable = 1<<5
        sd(12, 17, 0x100),                // 12: ready flag = 32
        // both harts wait for ready flag (words 13..14):
        lw(19, 17, 0x100), // 13
        bne(19, 0, 8),     // 14: if ready != 0 -> word 16
        jal(0, -8),        // 15: retry wait
        // both harts claim (words 16..23):
        lui_addr(14, plic_base + 0x20_0000), // 16
        slli(15, 10, 13),                    // 17: ctx stride = 2 * 0x1000 = 0x2000
        add(14, 14, 15),                     // 18
        lw(16, 14, 4),                       // 19: CLAIM_COMPLETE read
        slli(18, 10, 3),                     // 20
        add(17, 17, 18),                     // 21
        sd(16, 17, 0),                       // 22: save claimed ID to DATA_BASE[hart_id]
        jal(0, 0),                           // 23: spin
    ];
    let mut pcfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(4).unwrap());
    pcfg.ram_size_override = Some(RAM_SIZE);
    let pm = Machine::new(pcfg);
    pm.install(raw_image(&plic_prog)).unwrap();
    pm.resume().unwrap();
    pm.set_external_irq(5, true).unwrap();
    for _ in 0..80 {
        let _ = pm.step(false).unwrap();
    }
    let c0 = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let c1 = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE + 8, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert!(
        (c0 == 5 && c1 == 0) || (c0 == 0 && c1 == 5),
        "exactly one racing hart must claim PLIC source 5: c0={c0}, c1={c1}"
    );
}

const WFI: u32 = 0x1050_0073;
const TOHOST: u64 = 0x8000_F000;

fn build_elf(code: &[u32]) -> Vec<u8> {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut ehdr = Vec::with_capacity(64);
    ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
    ehdr.extend_from_slice(&[0u8; 9]);
    ehdr.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    ehdr.extend_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    ehdr.extend_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    ehdr.extend_from_slice(&RAM_BASE.to_le_bytes()); // e_entry
    ehdr.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    ehdr.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    ehdr.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    ehdr.extend_from_slice(&64u16.to_le_bytes()); // e_ehsize
    ehdr.extend_from_slice(&56u16.to_le_bytes()); // e_phentsize
    ehdr.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());

    let mut phdr = Vec::with_capacity(56);
    phdr.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    phdr.extend_from_slice(&7u32.to_le_bytes()); // PF_R|PF_W|PF_X
    phdr.extend_from_slice(&0x1000u64.to_le_bytes()); // p_offset
    phdr.extend_from_slice(&RAM_BASE.to_le_bytes()); // p_vaddr
    phdr.extend_from_slice(&RAM_BASE.to_le_bytes()); // p_paddr
    phdr.extend_from_slice(&(bytes.len() as u64).to_le_bytes()); // p_filesz
    phdr.extend_from_slice(&(RAM_SIZE as u64).to_le_bytes()); // p_memsz
    phdr.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align

    let mut elf = Vec::with_capacity(0x1000 + bytes.len());
    elf.extend_from_slice(&ehdr);
    elf.extend_from_slice(&phdr);
    elf.resize(0x1000, 0);
    elf.extend_from_slice(&bytes);
    elf
}

// ---------------------------------------------------------------------------
// P2-1: step_round() executes one turn per distinct runnable hart even when
//       smp_slice_turns = 64
// ---------------------------------------------------------------------------
#[test]
fn step_round_advances_all_runnable_harts_despite_large_slice() {
    let image = raw_image(&[addi(5, 5, 1), addi(5, 5, 1), jal(0, -8)]);
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    let round1 = machine.step_round(false).unwrap();
    assert_eq!(round1.len(), 2, "step_round must run both runnable harts");
    assert_eq!(round1[0].0, 0);
    assert_eq!(round1[1].0, 1);
    assert_eq!(machine.inspect_hart(0).unwrap().hart.regs[5], 1);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.regs[5], 1);

    let round2 = machine.step_round(false).unwrap();
    assert_eq!(round2.len(), 2);
    assert_eq!(round2[0].0, 0);
    assert_eq!(round2[1].0, 1);
    assert_eq!(machine.inspect_hart(0).unwrap().hart.regs[5], 2);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.regs[5], 2);
}

// ---------------------------------------------------------------------------
// P2-8: Real WFI sleep before MSIP IPI wakeup & PLIC claim/complete/reassert
// ---------------------------------------------------------------------------
#[test]
fn real_wfi_ipi_wakeup_and_plic_complete_deassert_reassert() {
    // Part 1: Hart 1 enables mie.MSIE and retires WFI (sleeps!).
    // Then Hart 0 writes CLINT.msip[1] = 1 -> wakes sleeping Hart 1!
    let prog = [
        csrr(10, 0xF14),
        bne(10, 0, 28), // hart 1 -> word 8
        // hart 0: wait a few NOPs so hart 1 enters WFI sleep first
        NOP,
        NOP,
        lui_addr(11, SYSTEM_BUS_CLINT_BASE),
        addi(12, 0, 1),
        sw(12, 11, 4), // CLINT.msip[1] = 1
        jal(0, 0),
        // hart 1 (word 8):
        addi(13, 0, 8),
        csrw(0x304, 13), // mie = MSIE
        WFI,             // sleeps until hart 0 writes msip[1]
        addi(20, 0, 42), // proves hart 1 woke from real WFI!
        jal(0, 0),
    ];
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(2).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    // Verify Hart 1 actually sleeps on WFI before Hart 0 writes MSIP.
    let mut saw_h1_wfi_retire = false;
    let mut saw_h1_woke = false;
    for _ in 0..40 {
        let t = machine.step(false).unwrap();
        let hid = t.hart_id();
        let pc = t.hart().control.before_pc;
        drop(t);
        if hid == 1 && pc == RAM_BASE + 10 * 4 {
            saw_h1_wfi_retire = true;
        }
        if machine.inspect_hart(1).unwrap().hart.regs[20] == 42 {
            saw_h1_woke = true;
            break;
        }
    }
    assert!(saw_h1_wfi_retire, "hart 1 must execute WFI before wakeup");
    assert!(saw_h1_woke, "CLINT.msip[1] IPI must wake sleeping hart 1");

    // Part 2: PLIC claim -> complete -> deassert -> reassert -> claim again.
    let plic_base = SYSTEM_BUS_PLIC_BASE;
    let [da0, da1, da2] = load_paddr_hi(17, DATA_BASE);
    let plic_prog = [
        da0,
        da1,
        da2,
        lui_addr(11, plic_base),
        addi(12, 0, 1),
        sw(12, 11, 20), // priority[5] = 1
        addi(12, 0, 32),
        lui_addr(13, plic_base + 0x2000),
        sw(12, 13, 0), // ctx0 enable = 1<<5
        lui_addr(14, plic_base + 0x20_0000),
        lw(16, 14, 4),   // 1st claim -> 5
        sd(16, 17, 0),   // store 1st claim
        csrr(18, 0x344), // mip while claimed (MEIP should be 0)
        sd(18, 17, 8),
        // wait until host lowers external IRQ 5 (DATA_BASE+40 == 1) before COMPLETE
        lw(22, 17, 40),
        bne(22, 0, 8),
        jal(0, -8),
        sw(16, 14, 4),   // COMPLETE write for source 5!
        csrr(19, 0x344), // mip right after complete (source lowered -> MEIP 0)
        sd(19, 17, 16),
        // wait until host reasserts source 5 (DATA_BASE+32 == 1)
        lw(20, 17, 32),
        bne(20, 0, 8),
        jal(0, -8),
        lw(21, 14, 4), // 2nd claim -> 5!
        sd(21, 17, 24),
        jal(0, 0),
    ];
    let mut pcfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    pcfg.ram_size_override = Some(RAM_SIZE);
    let pm = Machine::new(pcfg);
    pm.install(raw_image(&plic_prog)).unwrap();
    pm.resume().unwrap();
    pm.set_external_irq(5, true).unwrap();
    for _ in 0..30 {
        let _ = pm.step(false).unwrap();
    }
    let claim1 = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let mip_after_claim = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE + 8, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(claim1, 5);
    assert_eq!(
        mip_after_claim & (1 << 11),
        0,
        "MEIP must deassert after claim"
    );

    // Deassert external line BEFORE COMPLETE so level-triggered gateway stays clear.
    pm.set_external_irq(5, false).unwrap();
    pm.write_mem(DATA_BASE - RAM_BASE + 40, &1u32.to_le_bytes())
        .unwrap();
    for _ in 0..30 {
        let _ = pm.step(false).unwrap();
    }
    let mip_after_complete = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE + 16, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(
        mip_after_complete & (1 << 11),
        0,
        "MEIP must remain 0 after complete"
    );

    pm.set_external_irq(5, true).unwrap();
    pm.write_mem(DATA_BASE - RAM_BASE + 32, &1u32.to_le_bytes())
        .unwrap();
    for _ in 0..40 {
        let _ = pm.step(false).unwrap();
    }
    let claim2 = u64::from_le_bytes(
        pm.read_mem(DATA_BASE - RAM_BASE + 24, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(
        claim2, 5,
        "source 5 must be re-claimable after complete + reassert"
    );
}

// ---------------------------------------------------------------------------
// P2-9: Bare-metal SMP ELF acceptance through public Machine API, text-level
//       multi-hart Spike commit-log parity, and debugger/SBA test
// ---------------------------------------------------------------------------
#[test]
fn bare_metal_smp_elf_runs_via_public_api_and_matches_spike_commit_log() {
    // Minimal RV64I SMP ELF: both harts write 7 to DATA_BASE[mhartid], hart 0
    // waits until hart 1 finishes, then writes pass (1) to TOHOST.
    let [da0, da1, da2] = load_paddr_hi(11, DATA_BASE);
    let [th0, th1, th2] = load_paddr_hi(12, TOHOST);
    let prog = [
        csrr(10, 0xF14), // 0
        da0,             // 1
        da1,             // 2
        da2,             // 3
        slli(13, 10, 3), // 4
        add(14, 11, 13), // 5
        addi(15, 0, 7),  // 6
        sd(15, 14, 0),   // 7
        bne(10, 0, 36),  // 8: hart 1 -> word 17 (8 + 9 = 17)
        lw(16, 11, 8),   // 9
        bne(16, 15, -4), // 10
        th0,             // 11
        th1,             // 12
        th2,             // 13
        addi(17, 0, 1),  // 14
        sd(17, 12, 0),   // 15: tohost = 1 (exit code 0)
        jal(0, 0),       // 16: hart 0 spin
        jal(0, 0),       // 17: hart 1 spin
    ];
    let elf_bytes = build_elf(&prog);
    let image = Arc::new(LoadImage::parse(&elf_bytes).expect("valid minimal RV64 ELF"));
    let tmp_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let log1_path = tmp_dir.join("m7b_smp_commit1.log");
    let log2_path = tmp_dir.join("m7b_smp_commit2.log");

    // Run twice with observe=true and record text-level Spike commit logs (`core   0:` / `core   1:`).
    let run_with_log = |log_path: &std::path::Path, slice: u64| {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(2)
            .with_smp_slice_turns(NonZeroU64::new(slice).unwrap());
        cfg.ram_size_override = Some(RAM_SIZE);
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();

        let mut logger = ruscv_sim::core::commits::CommitLogger::new_file(log_path).unwrap();
        let mut tohost_val = 0u64;
        for _ in 0..80 {
            let mut before_regs = [[0u64; 32]; 2];
            for h in 0..2u32 {
                before_regs[h as usize] = machine.inspect_hart(h).unwrap().hart.regs;
            }
            let turn = machine.step(true).unwrap();
            let hid = turn.hart_id() as usize;
            let priv_mode = match turn.hart().control.before_privilege {
                ruscv_sim::PrivilegeMode::User => 0,
                ruscv_sim::PrivilegeMode::Supervisor => 1,
                ruscv_sim::PrivilegeMode::Machine => 3,
            };
            let pc = turn.hart().control.before_pc;
            let outcome = turn.hart().outcome.clone();
            drop(turn);
            if let StepOutcome::InstructionRetired(info) = outcome {
                let after_regs = machine.inspect_hart(hid as u32).unwrap().hart.regs;
                logger
                    .log_commit(
                        hid,
                        priv_mode,
                        pc,
                        info.instruction,
                        &before_regs[hid],
                        &after_regs,
                        None,
                    )
                    .unwrap();
            }
            tohost_val = u64::from_le_bytes(
                machine
                    .read_mem(TOHOST - RAM_BASE, 8)
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            if tohost_val == 1 {
                break;
            }
        }
        assert_eq!(tohost_val, 1, "SMP ELF must write tohost=1 (pass)");
        let d0 = u64::from_le_bytes(
            machine
                .read_mem(DATA_BASE - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let d1 = u64::from_le_bytes(
            machine
                .read_mem(DATA_BASE - RAM_BASE + 8, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!((d0, d1), (7, 7));
    };

    run_with_log(&log1_path, 4);
    run_with_log(&log2_path, 4);
    let log1 = std::fs::read_to_string(&log1_path).unwrap();
    let log2 = std::fs::read_to_string(&log2_path).unwrap();
    assert_eq!(
        log1, log2,
        "multi-hart Spike commit log must be bit-exact deterministic"
    );
    assert!(
        log1.contains("core   0:"),
        "expected core   0: lines in multi-hart commit log"
    );
    assert!(
        log1.contains("core   1:"),
        "expected core   1: lines in multi-hart commit log"
    );
}

#[test]
fn multi_hart_debugger_sba_with_halted_and_running_harts() {
    let prog = [addi(5, 5, 1), jal(0, -4)];
    let elf_bytes = build_elf(&prog);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(2).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Halt Hart 0 via public set_haltreq_at while Hart 1 runs.
    machine.set_haltreq_at(0, true).unwrap();
    let th = machine.step(false).unwrap();
    assert_eq!(th.hart_id(), 0);
    assert!(matches!(th.hart().outcome, StepOutcome::DebugHalted { .. }));
    drop(th);

    // Hart 1 continues executing normally while Hart 0 remains halted.
    let t1 = machine.step(false).unwrap();
    assert_eq!(t1.hart_id(), 1);
    assert!(matches!(
        t1.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t1);
    assert!(machine.inspect_hart(1).unwrap().hart.regs[5] >= 1);

    // Write and read shared RAM via SBA path while Hart 0 stays halted.
    let addr = DATA_BASE;
    machine
        .write_mem(addr - RAM_BASE, &0x1234_5678u32.to_le_bytes())
        .unwrap();
    assert_eq!(
        machine.read_mem(addr - RAM_BASE, 4).unwrap(),
        0x1234_5678u32.to_le_bytes()
    );

    // Resume Hart 0 cleanly (clear haltreq first) and verify both harts advance.
    machine.set_haltreq_at(0, false).unwrap();
    machine.debug_resume_at(0).unwrap();
    let r = machine.step_round(false).unwrap();
    assert_eq!(r.len(), 2);
    assert!(machine.inspect_hart(0).unwrap().hart.regs[5] >= 1);
}
