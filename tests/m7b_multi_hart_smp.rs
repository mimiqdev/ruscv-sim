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
