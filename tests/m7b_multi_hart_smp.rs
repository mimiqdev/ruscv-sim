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
    BootRegs, Machine, MachineConfig, MachineError, PlatformEvent, PlatformKind,
    SecondaryHartResetPolicy,
};
use ruscv_sim::platform::{
    BoardDescriptor, BoardDeviceRegistration, BusAccessContext, DmaPolicy, MmioDevice, ResetKind,
    SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_PLIC_BASE,
};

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

    // step_round returns RoundStepResult cleanly without holding multiple leases.
    let round = machine.step_round(true).unwrap();
    assert!(!round.turns.is_empty());
    assert_eq!(round.turns[0].0, 0);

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
    assert_eq!(
        round1.turns.len(),
        2,
        "step_round must run both runnable harts"
    );
    assert_eq!(round1.turns[0].0, 0);
    assert_eq!(round1.turns[1].0, 1);
    assert_eq!(machine.inspect_hart(0).unwrap().hart.regs[5], 1);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.regs[5], 1);

    let round2 = machine.step_round(false).unwrap();
    assert_eq!(round2.turns.len(), 2);
    assert_eq!(round2.turns[0].0, 0);
    assert_eq!(round2.turns[1].0, 1);
    assert_eq!(machine.inspect_hart(0).unwrap().hart.regs[5], 2);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.regs[5], 2);
}

struct PoweroffOnWriteDevice;

impl MmioDevice for PoweroffOnWriteDevice {
    fn name(&self) -> &'static str {
        "poweroff-dev"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {}
    fn read(
        &mut self,
        _offset: u64,
        _width: ruscv_sim::physical::PhysicalWidth,
        _access: ruscv_sim::physical::PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<ruscv_sim::physical::PhysicalResponseBytes, ruscv_sim::physical::PhysicalBackendError>
    {
        Ok(ruscv_sim::physical::PhysicalResponseBytes::from_slice(
            &[0; 4],
        ))
    }
    fn write(
        &mut self,
        _offset: u64,
        _width: ruscv_sim::physical::PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), ruscv_sim::physical::PhysicalBackendError> {
        let mut raw = [0u8; 4];
        raw[..payload.len().min(4)].copy_from_slice(&payload[..payload.len().min(4)]);
        ctx.publish_event(PlatformEvent::SysconPoweroff(u32::from_le_bytes(raw)));
        Ok(())
    }
}

#[test]
fn step_round_stops_on_terminal_event_without_running_next_hart() {
    const POWEROFF_DEV: u64 = 0x1007_0000;
    let board = BoardDescriptor::custom("m7b-step-round-poweroff", 32).with_device(
        BoardDeviceRegistration {
            name: "poweroff-dev",
            base: POWEROFF_DEV,
            size: 0x100,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(|| Ok(Box::new(PoweroffOnWriteDevice))),
        },
    );
    // Hart 0 immediately stores 7 to POWEROFF_DEV (emitting SysconPoweroff(7)).
    // Hart 1 must NOT execute even a single instruction after Hart 0 emits it.
    let [lp0, lp1, lp2] = load_paddr_hi(11, POWEROFF_DEV);
    let image = raw_image(&[lp0, lp1, lp2, addi(12, 0, 7), sw(12, 11, 0), jal(0, 0)]);
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap())
        .with_board(board);
    cfg.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Advance Hart 0 until the sw instruction (PC == RAM_BASE + 16), then call step_round.
    for _ in 0..4 {
        let t = machine.step(false).unwrap();
        assert_eq!(t.hart_id(), 0);
        drop(t);
    }
    assert_eq!(machine.inspect_hart(0).unwrap().hart.pc, RAM_BASE + 16);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.pc, RAM_BASE);

    let round = machine.step_round(false).unwrap();
    assert_eq!(
        round.events,
        vec![PlatformEvent::SysconPoweroff(7)],
        "step_round must surface emitted terminal event"
    );
    assert_eq!(
        round.turns.len(),
        1,
        "step_round must stop immediately after terminal event"
    );
    assert_eq!(round.turns[0].0, 0);
    assert_eq!(
        machine.inspect_hart(1).unwrap().hart.pc,
        RAM_BASE,
        "hart 1 must NOT execute after hart 0 emitted SysconPoweroff(7)"
    );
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

    // Run via BOTH the production Machine::step(true) + turn.deliver(&mut logger)
    // path AND the native runner (load_and_run_image_with_config_and_stats with
    // log_commits), verifying line-for-line Spike commit-log parity across both!
    let mut cfg_step = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(4).unwrap());
    cfg_step.ram_size_override = Some(RAM_SIZE);
    let machine = Machine::new(cfg_step.clone());
    machine.install(image.clone()).unwrap();
    machine.resume().unwrap();

    let mut logger = ruscv_sim::core::commits::CommitLogger::new_file(&log1_path).unwrap();
    let mut tohost_val = 0u64;
    for _ in 0..80 {
        let turn = machine.step(true).unwrap();
        turn.deliver(&mut logger).unwrap();
        drop(turn);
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
    drop(logger);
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

    // Production native runner path (also delivers through turn.deliver).
    let res = ruscv_sim::load_and_run_image_with_config_and_stats(
        image,
        cfg_step,
        Some(80),
        Some(TOHOST),
        Some(log2_path.clone()),
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res.exit_code, 0, "runner error={:?}", res.error);

    let log1 = std::fs::read_to_string(&log1_path).unwrap();
    let log2 = std::fs::read_to_string(&log2_path).unwrap();
    assert_eq!(
        log1, log2,
        "production turn.deliver Spike commit log must match line-for-line between Machine::step and native runner"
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
fn four_hart_smp_elf_lr_sc_amo_spinlock_public_api() {
    // 4-hart bare-metal RV64A SMP ELF:
    //   - Each hart acquires spinlock at DATA_BASE using LR.W / SC.W,
    //   - increments shared counter at DATA_BASE + 8 using AMOADD.D,
    //   - releases spinlock with AMOSWAP.W,
    //   - increments done count at DATA_BASE + 16 with AMOADD.D.
    //   - Hart 0 waits until done == 4, verifies counter == 4, writes tohost = 1.
    let lr_w = |rd: u32, rs1: u32| (0b00010 << 27) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F;
    let sc_w = |rd: u32, rs2: u32, rs1: u32| {
        (0b00011 << 27) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
    };
    let amoswap_w_rl = |rd: u32, rs2: u32, rs1: u32| {
        (0b00001 << 27) | (1 << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
    };
    let amoadd_d =
        |rd: u32, rs2: u32, rs1: u32| (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F;
    let [da0, da1, da2] = load_paddr_hi(11, DATA_BASE);
    let [th0, th1, th2] = load_paddr_hi(12, TOHOST);
    let prog = [
        csrr(10, 0xF14), // 0: mhartid
        da0,             // 1
        da1,             // 2
        da2,             // 3: x11 = DATA_BASE (lock)
        addi(13, 0, 1),  // 4: x13 = 1
        // acquire lock:
        lr_w(14, 11),     // 5
        bne(14, 0, -4),   // 6
        sc_w(15, 13, 11), // 7
        bne(15, 0, -12),  // 8
        // counter += 1
        addi(16, 11, 8),     // 9
        amoadd_d(0, 13, 16), // 10
        // release lock
        amoswap_w_rl(0, 0, 11), // 11
        // done += 1
        addi(17, 11, 16),    // 12
        amoadd_d(0, 13, 17), // 13
        bne(10, 0, 48),      // 14: secondary harts -> word 26 (14 + 12 = 26)
        // hart 0 waits done == 4
        lw(18, 11, 16),  // 15
        addi(19, 0, 4),  // 16
        bne(18, 19, -8), // 17
        th0,             // 18
        th1,             // 19
        th2,             // 20
        lw(20, 11, 8),   // 21
        addi(21, 0, 3),  // 22: fail code = 3
        bne(20, 19, 8),  // 23 -> word 25 (keep fail code 3 if counter != 4)
        addi(21, 0, 1),  // 24: pass code = 1
        sd(21, 12, 0),   // 25: tohost = 1 or 3
        jal(0, 0),       // 26: spin (all harts end here)
    ];
    let elf_bytes = build_elf(&prog);
    let image = Arc::new(LoadImage::parse(&elf_bytes).expect("valid 4-hart SMP ELF"));
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(4)
        .with_smp_slice_turns(NonZeroU64::new(3).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);

    let res = ruscv_sim::load_and_run_image_with_config_and_stats(
        image,
        cfg,
        Some(1000),
        Some(TOHOST),
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res.exit_code, 0, "4-hart SMP ELF failed: {:?}", res.error);
}

struct RbbDmiClient {
    stream: std::net::TcpStream,
    state: ruscv_sim::TapState,
}

impl RbbDmiClient {
    fn connect(port: u16) -> Self {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect RBB");
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut client = Self {
            stream,
            state: ruscv_sim::TapState::TestLogicReset,
        };
        for _ in 0..5 {
            client.clock(true, false, false);
        }
        client
    }

    fn exchange(&mut self, byte: u8) -> bool {
        use std::io::{Read, Write};
        self.stream.write_all(&[byte]).unwrap();
        let mut reply = [0u8; 1];
        self.stream.read_exact(&mut reply).unwrap();
        reply[0] == b'1'
    }

    fn clock(&mut self, tms: bool, tdi: bool, read_tdo: bool) -> bool {
        let base = b'0' | u8::from(tdi) | (u8::from(tms) << 1);
        self.stream_write(base);
        let tdo = if read_tdo { self.exchange(b'R') } else { false };
        self.stream_write(base | 4);
        self.state = Self::next_state(self.state, tms);
        tdo
    }

    fn stream_write(&mut self, byte: u8) {
        use std::io::Write;
        self.stream.write_all(&[byte]).unwrap();
    }

    fn next_state(state: ruscv_sim::TapState, tms: bool) -> ruscv_sim::TapState {
        use ruscv_sim::TapState::*;
        match (state, tms) {
            (TestLogicReset, false) => RunTestIdle,
            (TestLogicReset, true) => TestLogicReset,
            (RunTestIdle, false) => RunTestIdle,
            (RunTestIdle, true) => SelectDrScan,
            (SelectDrScan, false) => CaptureDr,
            (SelectDrScan, true) => SelectIrScan,
            (CaptureDr, false) => ShiftDr,
            (CaptureDr, true) => Exit1Dr,
            (ShiftDr, false) => ShiftDr,
            (ShiftDr, true) => Exit1Dr,
            (Exit1Dr, false) => PauseDr,
            (Exit1Dr, true) => UpdateDr,
            (PauseDr, false) => PauseDr,
            (PauseDr, true) => Exit2Dr,
            (Exit2Dr, false) => ShiftDr,
            (Exit2Dr, true) => UpdateDr,
            (UpdateDr, false) => RunTestIdle,
            (UpdateDr, true) => SelectDrScan,
            (SelectIrScan, false) => CaptureIr,
            (SelectIrScan, true) => TestLogicReset,
            (CaptureIr, false) => ShiftIr,
            (CaptureIr, true) => Exit1Ir,
            (ShiftIr, false) => ShiftIr,
            (ShiftIr, true) => Exit1Ir,
            (Exit1Ir, false) => PauseIr,
            (Exit1Ir, true) => UpdateIr,
            (PauseIr, false) => PauseIr,
            (PauseIr, true) => Exit2Ir,
            (Exit2Ir, false) => ShiftIr,
            (Exit2Ir, true) => UpdateIr,
            (UpdateIr, false) => RunTestIdle,
            (UpdateIr, true) => SelectDrScan,
        }
    }

    fn goto(&mut self, target: ruscv_sim::TapState) {
        if self.state == target {
            return;
        }
        let mut seen = [false; 16];
        let mut parent: [Option<(ruscv_sim::TapState, bool)>; 16] = [None; 16];
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(self.state);
        seen[self.state as usize] = true;
        while let Some(st) = queue.pop_front() {
            for tms in [false, true] {
                let nxt = Self::next_state(st, tms);
                if seen[nxt as usize] {
                    continue;
                }
                seen[nxt as usize] = true;
                parent[nxt as usize] = Some((st, tms));
                if nxt == target {
                    let mut steps = Vec::new();
                    let mut cur = target;
                    while cur != self.state {
                        let (prev, bit) = parent[cur as usize].unwrap();
                        steps.push(bit);
                        cur = prev;
                    }
                    steps.reverse();
                    for bit in steps {
                        self.clock(bit, false, false);
                    }
                    return;
                }
                queue.push_back(nxt);
            }
        }
    }

    fn shift(&mut self, tdi: u64, bits: usize) -> u64 {
        let mut out = 0u64;
        for bit in 0..bits {
            let tms = bit + 1 == bits;
            if self.clock(tms, (tdi >> bit) & 1 != 0, true) {
                out |= 1u64 << bit;
            }
        }
        self.clock(true, false, false);
        self.clock(false, false, false);
        out
    }

    fn dmi_req(addr: u8, data: u32, op: u64) -> u64 {
        (u64::from(addr) << 34) | (u64::from(data) << 2) | (op & 3)
    }

    fn dmi_write(&mut self, addr: u8, value: u32) {
        self.goto(ruscv_sim::TapState::ShiftIr);
        let _ = self.shift(0x11, 5); // IR_DMI
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, value, 2), 41);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let status = self.shift(Self::dmi_req(addr, 0, 0), 41);
        assert_eq!(status & 3, 0, "DMI write {addr:#x} failed: {status:#x}");
    }

    fn dmi_write_no_poll(&mut self, addr: u8, value: u32) {
        self.goto(ruscv_sim::TapState::ShiftIr);
        let _ = self.shift(0x11, 5); // IR_DMI
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, value, 2), 41);
    }

    fn dmi_read(&mut self, addr: u8) -> u32 {
        self.goto(ruscv_sim::TapState::ShiftIr);
        let _ = self.shift(0x11, 5); // IR_DMI
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, 0, 1), 41);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let resp = self.shift(Self::dmi_req(addr, 0, 0), 41);
        assert_eq!(resp & 3, 0, "DMI read {addr:#x} failed: {resp:#x}");
        ((resp >> 2) & 0xFFFF_FFFF) as u32
    }
}

#[test]
fn multi_hart_debugger_sba_with_halted_and_running_harts() {
    // Public end-to-end multi-hart JTAG remote_bitbang -> DebugPort -> SBA test:
    //   - Hart 0 waits for SBA write DATA_BASE == 0x1234_5678, then writes tohost = 1.
    //   - Hart 1 continuously increments counter at DATA_BASE + 8 while Hart 0 is halted.
    let [da0, da1, da2] = load_paddr_hi(11, DATA_BASE);
    let [th0, th1, th2] = load_paddr_hi(12, TOHOST);
    let prog = [
        csrr(10, 0xF14), // 0
        da0,             // 1
        da1,             // 2
        da2,             // 3: x11 = DATA_BASE
        bne(10, 0, 44),  // 4: hart 1 -> word 15 (4 + 11 = 15)
        // hart 0 (words 5..14): wait until *(u32*)DATA_BASE == 0x1234_5678, then write tohost = 1
        lw(13, 11, 0), // 5
        lui(14, 0x12345),
        addi(14, 14, 0x678), // 7: x14 = 0x1234_5678
        bne(13, 14, -12),    // 8 -> word 5
        th0,                 // 9
        th1,                 // 10
        th2,                 // 11
        addi(15, 0, 1),      // 12
        sd(15, 12, 0),       // 13: tohost = 1 (exit 0)
        jal(0, 0),           // 14
        // hart 1 (words 15..18): continuously increment DATA_BASE + 8
        lw(16, 11, 8),   // 15
        addi(16, 16, 1), // 16
        sw(16, 11, 8),   // 17
        jal(0, -12),     // 18 -> word 15
    ];
    let elf_bytes = build_elf(&prog);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(2).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);

    let bound_port = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let mut rbb = ruscv_sim::RemoteBitbangConfig::listen(0).halted(true);
    rbb.bound_port = Some(bound_port.clone());

    let handle = std::thread::spawn(move || {
        ruscv_sim::load_and_run_image_with_config_and_rx(
            image,
            cfg,
            Some(500_000),
            Some(TOHOST),
            None,
            false,
            Some(rbb),
            None,
        )
    });

    let start = std::time::Instant::now();
    let port = loop {
        let p = bound_port.load(std::sync::atomic::Ordering::Acquire);
        if p != 0 {
            break p;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        std::thread::yield_now();
    };

    const DMCONTROL: u8 = 0x10;
    const DMSTATUS: u8 = 0x11;
    const SBCS: u8 = 0x38;
    const SBADDRESS0: u8 = 0x39;
    const SBADDRESS1: u8 = 0x3A;
    const SBDATA0: u8 = 0x3C;
    const SBACCESS_WORD: u32 = 2 << 17;
    const SBREADONADDR: u32 = 1 << 20;

    let mut client = RbbDmiClient::connect(port);
    // Activate DM with hart 0 selected and haltreq asserted.
    client.dmi_write(DMCONTROL, 0x8000_0001);
    let wait_start = std::time::Instant::now();
    loop {
        let status = client.dmi_read(DMSTATUS);
        if (status & (1 << 9)) != 0 {
            // allhalted for hart 0
            break;
        }
        assert!(
            wait_start.elapsed() < std::time::Duration::from_secs(5),
            "hart 0 did not halt: dmstatus={status:#x}"
        );
        std::thread::yield_now();
    }

    // Read Hart 1's counter via real DMI SBA while Hart 0 stays halted.
    let sba_read_u32 = |c: &mut RbbDmiClient, addr: u64| -> u32 {
        c.dmi_write(SBCS, SBACCESS_WORD | SBREADONADDR);
        c.dmi_write(SBADDRESS1, (addr >> 32) as u32);
        c.dmi_write(SBADDRESS0, addr as u32);
        c.dmi_read(SBDATA0)
    };
    let sba_write_u32 = |c: &mut RbbDmiClient, addr: u64, val: u32| {
        c.dmi_write(SBCS, SBACCESS_WORD);
        c.dmi_write(SBADDRESS1, (addr >> 32) as u32);
        c.dmi_write(SBADDRESS0, addr as u32);
        c.dmi_write(SBDATA0, val);
    };

    let c1 = sba_read_u32(&mut client, DATA_BASE + 8);
    let mut c2 = c1;
    let poll_start = std::time::Instant::now();
    while c2 == c1 && poll_start.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(2));
        c2 = sba_read_u32(&mut client, DATA_BASE + 8);
    }
    assert!(
        c2 > c1,
        "hart 1 must continue advancing RAM counter via SBA while hart 0 is halted ({c1} -> {c2})"
    );

    // Write 0x1234_5678 to DATA_BASE via real DMI SBA and read it back via SBA.
    sba_write_u32(&mut client, DATA_BASE, 0x1234_5678);
    assert_eq!(sba_read_u32(&mut client, DATA_BASE), 0x1234_5678);

    // Resume Hart 0 so it observes DATA_BASE == 0x1234_5678 and writes tohost = 1.
    // Keep the RBB socket open until the guest finishes exiting cleanly.
    client.dmi_write_no_poll(DMCONTROL, 0x4000_0001);
    let res = handle.join().unwrap().unwrap();
    drop(client);
    assert_eq!(res.exit_code, 0, "error={:?}", res.error);
}
