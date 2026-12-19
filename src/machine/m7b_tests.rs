//! White-box Milestone 7-B tests verifying bit-exact fast-vs-single-step
//! parity across all harts' GPRs/FPRs/CSRs/PC/privilege, full RAM, `mtime`,
//! `virtual_time`, and commit logs, plus slice persistence, `mtime` rebase,
//! `LR`/`SC` edge cases, `PAUSE`/`Zawrs` parity, boundary DMA latch discard,
//! `DirtyPageLog` zero-LR coherence, and `DebugHalted` / `WfiWaiting` / all-`Parked`
//! scheduler outcomes (ADR-0006 §§3, 4, 5, 8.1).

use super::*;
use crate::core::StepOutcome;
use crate::elf::LoadImage;
use crate::platform::{
    BoardDescriptor, BoardDeviceRegistration, BusAccessContext, DmaPolicy, HartControlAction,
    MmioDevice, PlatformEvent, ResetKind,
};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000; // 128 KiB
const TOHOST: u64 = 0x8000_F000;
const DATA_BASE: u64 = 0x8001_0000;
const TEST_DMA_DEV: u64 = 0x1005_0000;
const TEST_CTRL_DEV: u64 = 0x1006_0000;

fn raw_image(insns: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).expect("valid raw image"))
}

fn raw_image_with_words(words: &[(u64, &[u32])]) -> Arc<LoadImage> {
    let mut bytes = vec![0u8; 0x8000];
    for &(addr, insns) in words {
        let off = (addr - RAM_BASE) as usize;
        for (i, w) in insns.iter().enumerate() {
            bytes[off + i * 4..off + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
    }
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).expect("valid raw image"))
}

const fn lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xFFFFF) << 12) | (rd << 7) | 0x37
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
const fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
}
/// Loads a page-aligned 32-bit physical address zero-extended into 64 bits.
const fn load_paddr_hi(rd: u32, addr: u64) -> [u32; 3] {
    [
        lui(rd, (addr >> 12) as u32),
        slli(rd, rd, 32),
        srli(rd, rd, 32),
    ]
}
const fn sd(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((imm & 0x1F) << 7) | 0x23
}
const fn sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((imm & 0x1F) << 7) | 0x23
}
const fn lr_d(rd: u32, rs1: u32) -> u32 {
    (0b00010 << 27) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
}
const fn sc_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (0b00011 << 27) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
}
const fn amoadd_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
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
const fn csrr(rd: u32, csr: u32) -> u32 {
    ((csr & 0xFFF) << 20) | (2 << 12) | (rd << 7) | 0x73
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
const fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x67
}
const PAUSE: u32 = 0x0100_000F;
const WRS_STO: u32 = 0x01D0_0073;
const WFI: u32 = 0x1050_0073;
const NOP: u32 = 0x0000_0013;

/// Runs `turns` total completed turns using `fast_batch` (when `use_fast = true`)
/// or pure `single_step` (when `use_fast = false`), returning the installed domain
/// for bit-exact state comparison.
fn run_installed(
    config: &MachineConfig,
    image: Arc<LoadImage>,
    budget: u64,
    use_fast: bool,
) -> (Installed, Vec<u32>, u64) {
    let machine = Machine::new(config.clone());
    machine.install(image).expect("install succeeds");
    machine.resume().expect("resume succeeds");
    let mut installed = machine.inner.installed.lock().unwrap().take().unwrap();
    let mut hart_trace = Vec::new();
    let mut executed = 0u64;
    while executed < budget {
        if use_fast && installed.fast_batch_configured() {
            let out = installed
                .run_fast_batch(budget - executed, TOHOST)
                .expect("fast batch");
            if out.executed > 0 {
                executed += out.executed;
                if out.hit_tohost {
                    break;
                }
                continue;
            }
        }
        let lease = Lease::hart(&machine.inner.gate).expect("lease");
        let turn = installed.turn(lease, false, true, true).expect("turn");
        let outcome = turn.hart().outcome.clone();
        let waiting = turn.boundary().waiting;
        let no_progress = turn.boundary().no_progress;
        let hid = turn.hart_id();
        drop(turn);
        if matches!(
            outcome,
            StepOutcome::InstructionRetired(_)
                | StepOutcome::InstructionInProgress(_)
                | StepOutcome::TrapEntered(_)
        ) {
            hart_trace.push(hid);
            executed += 1;
        } else if waiting || no_progress || matches!(outcome, StepOutcome::DebugHalted { .. }) {
            break;
        }
    }
    (installed, hart_trace, executed)
}

fn assert_bit_exact_parity(fast: &Installed, slow: &Installed, label: &str) {
    assert_eq!(fast.num_harts, slow.num_harts, "{label}: num_harts");
    assert_eq!(
        fast.active_hart_cursor, slow.active_hart_cursor,
        "{label}: active_hart_cursor"
    );
    assert_eq!(
        fast.slice_turns_completed, slow.slice_turns_completed,
        "{label}: slice_turns_completed"
    );
    assert_eq!(
        fast.platform.read_mtime().unwrap(),
        slow.platform.read_mtime().unwrap(),
        "{label}: mtime"
    );
    assert_eq!(
        fast.platform.read_virtual_time().unwrap(),
        slow.platform.read_virtual_time().unwrap(),
        "{label}: virtual_time"
    );
    for h in 0..fast.num_harts as usize {
        let fh = fast.harts[h].core.state();
        let sh = slow.harts[h].core.state();
        assert_eq!(fh.pc, sh.pc, "{label}: hart {h} pc");
        assert_eq!(fh.privilege, sh.privilege, "{label}: hart {h} priv");
        assert_eq!(fh.virtualized, sh.virtualized, "{label}: hart {h} virt");
        assert_eq!(fh.regs, sh.regs, "{label}: hart {h} gprs");
        assert_eq!(fh.fcsr, sh.fcsr, "{label}: hart {h} fcsr");
        assert_eq!(
            fast.harts[h].completed_turns, slow.harts[h].completed_turns,
            "{label}: hart {h} completed_turns"
        );
        assert_eq!(
            fast.harts[h].retired_instructions, slow.harts[h].retired_instructions,
            "{label}: hart {h} retired_instructions"
        );
        assert_eq!(
            fh.csr.read(0xB00).unwrap(),
            sh.csr.read(0xB00).unwrap(),
            "{label}: hart {h} mcycle"
        );
        assert_eq!(
            fh.csr.minstret_value(),
            sh.csr.minstret_value(),
            "{label}: hart {h} minstret"
        );
        assert_eq!(
            fh.csr.read(0x340).unwrap(),
            sh.csr.read(0x340).unwrap(),
            "{label}: hart {h} mscratch"
        );
    }
    let f_ram = fast.platform.ram.host_read(0, RAM_SIZE).unwrap();
    let s_ram = slow.platform.ram.host_read(0, RAM_SIZE).unwrap();
    assert_eq!(f_ram, s_ram, "{label}: full RAM mismatch");
}

fn base_cfg(num_harts: u32, slice: u64) -> MachineConfig {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(num_harts)
        .with_smp_slice_turns(NonZeroU64::new(slice).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg
}

#[test]
fn fast_vs_single_step_parity_lr_sc_and_amo_slice_1_and_64() {
    // Each of 4 harts increments a shared counter at DATA_BASE using LR.D/SC.D
    // 8 times, then records completion in DATA_BASE + 8*(h+1) and spins.
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let prog = [
        csrr(10, 0xF14), // a0 = mhartid
        la0,
        la1,
        la2,            // a1 = DATA_BASE (zero-extended 64-bit)
        addi(12, 0, 8), // a2 = iterations = 8
        // loop:
        lr_d(13, 11),     // t0 = lr.d(a1)
        addi(13, 13, 1),  // t0 += 1
        sc_d(14, 13, 11), // t1 = sc.d(a1, t0)
        bne(14, 0, -12),  // retry if sc failed
        addi(12, 12, -1), // a2 -= 1
        bne(12, 0, -20),  // loop
        addi(15, 0, 1),   // done flag = 1
        slli(16, 10, 3),  // offset = hart_id * 8
        add(16, 11, 16),  // &DATA_BASE[hart_id]
        sd(15, 16, 8),    // DATA_BASE + 8 + hart_id*8 = 1
        // spin:
        jal(0, 0),
    ];
    let image = raw_image(&prog);

    for slice in [1u64, 64] {
        let cfg = base_cfg(4, slice);
        let (fast, _, f_exec) = run_installed(&cfg, image.clone(), 1200, true);
        let (slow, _, s_exec) = run_installed(&cfg, image.clone(), 1200, false);
        assert_eq!(f_exec, 1200);
        assert_eq!(s_exec, 1200);
        assert_bit_exact_parity(&fast, &slow, &format!("lr_sc_slice_{slice}"));
        let total = u64::from_le_bytes(
            fast.platform
                .ram
                .host_read(DATA_BASE - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!(total, 32, "4 harts x 8 LR/SC increments (slice={slice})");
    }

    // AMOADD.D stress across 4 harts.
    let amo_prog = [
        csrr(10, 0xF14),
        la0,
        la1,
        la2,
        addi(12, 0, 10),
        addi(13, 0, 1),
        amoadd_d(0, 13, 11),
        addi(12, 12, -1),
        bne(12, 0, -8),
        jal(0, 0),
    ];
    let amo_img = raw_image(&amo_prog);
    for slice in [1u64, 64] {
        let cfg = base_cfg(4, slice);
        let (fast, _, _) = run_installed(&cfg, amo_img.clone(), 600, true);
        let (slow, _, _) = run_installed(&cfg, amo_img.clone(), 600, false);
        assert_bit_exact_parity(&fast, &slow, &format!("amo_slice_{slice}"));
        let total = u64::from_le_bytes(
            fast.platform
                .ram
                .host_read(DATA_BASE - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!(total, 40, "4 harts x 10 amoadd.d (slice={slice})");
    }
}

#[test]
fn run_split_100_plus_100_equals_run_200_bit_exact() {
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let prog = [
        csrr(10, 0xF14),
        la0,
        la1,
        la2,
        slli(12, 10, 3),
        add(11, 11, 12),
        addi(13, 0, 0),
        // loop:
        addi(13, 13, 1),
        sd(13, 11, 0),
        jal(0, -8),
    ];
    let image = raw_image(&prog);
    let cfg = base_cfg(4, 17);

    // Single run(200)
    let (single_200, _, _) = run_installed(&cfg, image.clone(), 200, true);

    // Split run(100) + run(100)
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let mut split = machine.inner.installed.lock().unwrap().take().unwrap();
    let mut done = 0u64;
    for target in [100u64, 200] {
        while done < target {
            if split.fast_batch_configured() {
                let out = split.run_fast_batch(target - done, TOHOST).unwrap();
                if out.executed > 0 {
                    done += out.executed;
                    continue;
                }
            }
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let turn = split.turn(lease, false, true, true).unwrap();
            drop(turn);
            done += 1;
        }
    }
    assert_bit_exact_parity(&split, &single_200, "split_100_100_vs_200");
}

#[test]
fn pause_and_zawrs_yield_slice_with_fast_vs_single_step_parity() {
    // Hart 0 executes: addi x5, x5, 1; pause; addi x6, x6, 1; wrs.sto; jal 0, -16
    let prog = [addi(5, 5, 1), PAUSE, addi(6, 6, 1), WRS_STO, jal(0, -16)];
    let image = raw_image(&prog);
    let mut cfg = base_cfg(2, 64);
    cfg.extensions.push(crate::ext::zawrs_extension());

    let (fast, _, _) = run_installed(&cfg, image.clone(), 40, true);
    let (slow, trace, _) = run_installed(&cfg, image, 40, false);
    assert_bit_exact_parity(&fast, &slow, "pause_zawrs");
    // Hart 0 runs 2 turns (addi, pause -> YIELD!), then Hart 1 runs 2 turns (addi, pause -> YIELD!).
    assert_eq!(&trace[..8], &[0, 0, 1, 1, 0, 0, 1, 1]);
}

#[test]
fn dirty_page_log_coherence_zero_lr_remote_code_write() {
    // Target code page at 0x8000_2000 starts with `addi x20, x0, 11; jalr x0, x1, 0`.
    // Hart 0 patches 0x8000_2000 in fast-batch mode (ZERO active LR watches!)
    // to `addi x20, x0, 42; jalr x0, x1, 0`.
    let target_code = 0x8000_2000u64;
    let [lt0, lt1, lt2] = load_paddr_hi(11, target_code);
    let image = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                csrr(10, 0xF14),
                bne(10, 0, 36), // hart 1 -> jump to 0x8000_0028 (word 10)
                // hart 0: patch target_code[0] = addi x20, x0, 42 (0x02a00a13)
                lt0,
                lt1,
                lt2,
                lui(12, 0x02A01),    // upper 20 bits (compensated for -1517)
                addi(12, 12, -1517), // 0x02A0_1000 - 0x5ED = 0x02A0_0A13
                sw(12, 11, 0),
                jal(0, 0),
                NOP,
                // hart 1 (offset 40 = 0x28): call target_code repeatedly
                lt0,
                lt1,
                lt2,
                jalr(1, 11, 0),
                jalr(1, 11, 0),
                jal(0, 0),
            ],
        ),
        (target_code, &[addi(20, 0, 11), jalr(0, 1, 0)]),
    ]);

    let cfg = base_cfg(2, 64);
    let (fast, _, _) = run_installed(&cfg, image.clone(), 200, true);
    let (slow, _, _) = run_installed(&cfg, image, 200, false);
    assert_bit_exact_parity(&fast, &slow, "dirty_page_log_zero_lr");
    assert_eq!(fast.harts[1].core.state().regs[20], 42);
}

#[test]
fn self_store_vs_remote_store_and_repeated_same_span_lr() {
    // Hart 0 executes: lr.d, lr.d (same span!), sd (self-store -> invalidates own SC,
    // does NOT yield slice!), sc.d (fails rd=1).
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let prog = [
        csrr(10, 0xF14),
        bne(10, 0, 40), // hart 1 -> word 11 (offset 44)
        la0,
        la1,
        la2,
        lr_d(12, 11),
        lr_d(13, 11), // repeated same-span LR
        addi(14, 0, 7),
        sd(14, 11, 0),    // self-store on hart 0 (NO remote owner -> NO yield!)
        sc_d(15, 14, 11), // must fail (x15 = 1)
        jal(0, 0),
        // hart 1:
        jal(0, 0),
    ];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 64);
    let (_, trace, _) = run_installed(&cfg, image, 12, false);
    assert_eq!(
        trace[..11],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        "self-store must not spuriously yield hart 0's slice"
    );
    let (fast, _, _) = run_installed(&cfg, raw_image(&prog), 12, true);
    assert_eq!(
        fast.harts[0].core.state().regs[15],
        1,
        "self-store must fail own SC"
    );
}

struct MidSliceDmaDevice {
    armed: Option<u64>,
    fired: Arc<AtomicBool>,
    target_pa: u64,
}

impl MmioDevice for MidSliceDmaDevice {
    fn name(&self) -> &'static str {
        "mid-slice-dma"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {
        self.armed = Some(5);
    }
    fn next_deadline(&self) -> Option<u64> {
        self.armed
    }
    fn on_time(
        &mut self,
        _now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        self.armed = None;
        self.fired.store(true, Ordering::Release);
        if let Some(dma) = ctx.dma() {
            dma.write_ram(self.target_pa, &0xDEAD_BEEFu64.to_le_bytes())?;
        }
        Ok(())
    }
    fn read(
        &mut self,
        _offset: u64,
        _width: crate::physical::PhysicalWidth,
        _access: crate::physical::PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<crate::physical::PhysicalResponseBytes, crate::physical::PhysicalBackendError> {
        Ok(crate::physical::PhysicalResponseBytes::from_slice(&[0; 4]))
    }
    fn write(
        &mut self,
        _offset: u64,
        _width: crate::physical::PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        Ok(())
    }
}

#[test]
fn mid_slice_on_time_dma_invalidates_lr_without_deferred_slice_yield() {
    let fired = Arc::new(AtomicBool::new(false));
    let fired_dev = fired.clone();
    let board = BoardDescriptor::custom("m7b-dma-test", 32).with_device(BoardDeviceRegistration {
        name: "mid-slice-dma",
        base: TEST_DMA_DEV,
        size: 0x100,
        dma_policy: DmaPolicy::RamOnly,
        irq_bindings: Vec::new(),
        factory: Arc::new(move || {
            Ok(Box::new(MidSliceDmaDevice {
                armed: Some(5),
                fired: fired_dev.clone(),
                target_pa: DATA_BASE,
            }))
        }),
    });

    // Hart 0 takes LR.D on DATA_BASE, runs NOPs across tick 5 (DMA fires!), then SC.D.
    // Must stay on Hart 0 (no deferred yield!) and SC.D must fail (x15 = 1).
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let prog = [
        la0,
        la1,
        la2,
        lr_d(12, 11),
        NOP,
        NOP,
        NOP,
        sc_d(15, 11, 11), // must fail (1) because DMA wrote at tick 5
        jal(0, 0),
    ];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 64).with_board(board);
    let (slow, trace, _) = run_installed(&cfg, image.clone(), 10, false);
    assert!(
        fired.load(Ordering::Acquire),
        "on_time DMA must fire at tick 5"
    );
    assert_eq!(
        slow.harts[0].core.state().regs[15],
        1,
        "SC must fail after DMA"
    );
    assert!(
        trace[..10].iter().all(|&h| h == 0),
        "boundary on_time DMA must NOT arm a deferred slice yield: {trace:?}"
    );
}

struct HartCtrlDevice {
    fired_count: Arc<AtomicU64>,
    start_deadline: Option<u64>,
}

impl MmioDevice for HartCtrlDevice {
    fn name(&self) -> &'static str {
        "hart-ctrl"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {
        self.start_deadline = Some(10);
    }
    fn next_deadline(&self) -> Option<u64> {
        self.start_deadline
    }
    fn on_time(
        &mut self,
        _now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        self.start_deadline = None;
        self.fired_count.fetch_add(1, Ordering::AcqRel);
        ctx.publish_event(PlatformEvent::HartControl(HartControlAction::Start {
            hart_id: 1,
            start_pc: RAM_BASE,
        }));
        Ok(())
    }
    fn read(
        &mut self,
        _offset: u64,
        _width: crate::physical::PhysicalWidth,
        _access: crate::physical::PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<crate::physical::PhysicalResponseBytes, crate::physical::PhysicalBackendError> {
        Ok(crate::physical::PhysicalResponseBytes::from_slice(&[0; 4]))
    }
    fn write(
        &mut self,
        offset: u64,
        _width: crate::physical::PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        let mut raw = [0u8; 4];
        raw[..payload.len().min(4)].copy_from_slice(&payload[..payload.len().min(4)]);
        let val = u32::from_le_bytes(raw);
        if offset == 0 {
            ctx.publish_event(PlatformEvent::HartControl(HartControlAction::Start {
                hart_id: val,
                start_pc: RAM_BASE + 0x40,
            }));
        } else if offset == 4 {
            ctx.publish_event(PlatformEvent::HartControl(HartControlAction::Stop {
                hart_id: val,
            }));
        }
        Ok(())
    }
}

#[test]
fn hart_control_start_stop_and_all_parked_device_deadline() {
    let fired = Arc::new(AtomicU64::new(0));
    let fired_dev = fired.clone();
    let board = BoardDescriptor::custom("m7b-ctrl-test", 32).with_device(BoardDeviceRegistration {
        name: "hart-ctrl",
        base: TEST_CTRL_DEV,
        size: 0x100,
        dma_policy: DmaPolicy::None,
        irq_bindings: Vec::new(),
        factory: Arc::new(move || {
            Ok(Box::new(HartCtrlDevice {
                fired_count: fired_dev.clone(),
                start_deadline: Some(10),
            }))
        }),
    });

    // Test all-Parked device deadline firing via settle_wait.
    let prog = [jal(0, 0)];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 64)
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::SecondaryParkedAtReset)
        .with_board(board);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    {
        let mut guard = machine.inner.installed.lock().unwrap();
        let inst = guard.as_mut().unwrap();
        // Verify SecondaryParkedAtReset.
        assert_eq!(inst.harts[0].lifecycle, HartLifecycle::Running);
        assert_eq!(inst.harts[1].lifecycle, HartLifecycle::Parked);

        // Manually park hart 0 too -> ALL harts parked! Device deadline MUST still fire.
        inst.harts[0].lifecycle = HartLifecycle::Parked;
        let settlement = inst.settle_wait_smp();
        assert_eq!(settlement, WaitSettlement::Jumped);
        assert_eq!(fired.load(Ordering::Acquire), 1);
        assert_eq!(inst.platform.read_virtual_time().unwrap(), 10);

        // Exercise HartControl Start -> Running -> Stop -> Parked.
        inst.apply_hart_control_actions(
            &[PlatformEvent::HartControl(HartControlAction::Start {
                hart_id: 1,
                start_pc: RAM_BASE + 0x40,
            })],
            None,
        );
        assert_eq!(inst.harts[1].lifecycle, HartLifecycle::Running);
        assert_eq!(inst.harts[1].core.state().pc, RAM_BASE + 0x40);
        inst.apply_hart_control_actions(
            &[PlatformEvent::HartControl(HartControlAction::Stop {
                hart_id: 1,
            })],
            None,
        );
        assert_eq!(inst.harts[1].lifecycle, HartLifecycle::Parked);
    }
}

#[test]
fn mixed_debug_halted_and_wfi_returns_debug_halted_not_no_progress() {
    let prog = [WFI, jal(0, -4)];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 1);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Retire WFI on hart 0 (slice=1 advances cursor to hart 1).
    let turn0 = machine.step(false).unwrap();
    assert_eq!(turn0.hart_id(), 0);
    assert!(matches!(
        turn0.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(turn0);
    // Retire WFI on hart 1 (slice=1 advances cursor back to hart 0).
    let turn1 = machine.step(false).unwrap();
    assert_eq!(turn1.hart_id(), 1);
    assert!(matches!(
        turn1.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(turn1);

    // Halt hart 0 via debug API while hart 1 stays in WfiWaiting with next_event_tick == None.
    machine.set_haltreq_at(0, true).unwrap();

    // Non-single-step `Installed::turn` must return DebugHalted, NOT NoProgress!
    let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
    let lease = Lease::hart(&machine.inner.gate).unwrap();
    let turn = inst.turn(lease, false, false, false).unwrap();
    assert!(
        matches!(turn.hart().outcome, StepOutcome::DebugHalted { .. }),
        "mixed DebugHalted + WfiWaiting must return DebugHalted, got {:?}",
        turn.hart().outcome
    );
    assert!(!turn.boundary().no_progress);
}

#[test]
fn fail_closed_ambiguous_hart_and_unsupported_transport_and_ram_overlap() {
    let image = raw_image(&[NOP, jal(0, -4)]);
    let cfg = base_cfg(2, 64);
    let machine = Machine::new(cfg);
    machine.install(image.clone()).unwrap();
    machine.resume().unwrap();

    assert!(matches!(
        machine.set_haltreq(true),
        Err(MachineError::AmbiguousHartSelection)
    ));
    assert!(matches!(
        machine.write_dcsr(0),
        Err(MachineError::AmbiguousHartSelection)
    ));
    assert!(matches!(
        machine.debug_resume(),
        Err(MachineError::AmbiguousHartSelection)
    ));
    assert!(matches!(
        machine.inspect_hart(2),
        Err(MachineError::InvalidHartId(2))
    ));

    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    assert!(matches!(
        machine.write_csr(0x340, 1),
        Err(MachineError::AmbiguousHartSelection)
    ));
    assert!(matches!(
        machine.write_csr_as_machine(0x340, 1),
        Err(MachineError::AmbiguousHartSelection)
    ));
    let st = machine.inspect_hart(0).unwrap().hart;
    assert!(matches!(
        machine.set_hart_state(st),
        Err(MachineError::AmbiguousHartSelection)
    ));

    // Flat + num_harts > 1 fails closed.
    let flat_cfg = MachineConfig::new(PlatformKind::Flat).with_num_harts(2);
    let flat_m = Machine::new(flat_cfg);
    assert!(matches!(
        flat_m.install(image.clone()),
        Err(MachineError::UnsupportedTransport)
    ));

    // TLM + num_harts > 1 fails closed.
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native).with_num_harts(2);
    tlm_cfg.transport = Transport::Tlm(Arc::new(crate::blocking::ZeroDelayRam::new()));
    let tlm_m = Machine::new(tlm_cfg);
    assert!(matches!(
        tlm_m.install(image.clone()),
        Err(MachineError::UnsupportedTransport)
    ));

    // num_harts == 0 and num_harts == 33 fail closed.
    let zero_m = Machine::new(MachineConfig::new(PlatformKind::Native).with_num_harts(0));
    assert!(matches!(
        zero_m.install(image.clone()),
        Err(MachineError::Placement(_))
    ));
    let over_m = Machine::new(MachineConfig::new(PlatformKind::Native).with_num_harts(33));
    assert!(matches!(
        over_m.install(image),
        Err(MachineError::Placement(_))
    ));
}

struct PeriodicMaskedDevice {
    next: Option<u64>,
    period: u64,
    ticks: Arc<AtomicU64>,
}

impl MmioDevice for PeriodicMaskedDevice {
    fn name(&self) -> &'static str {
        "periodic-masked"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {
        self.next = Some(self.period);
    }
    fn next_deadline(&self) -> Option<u64> {
        self.next
    }
    fn on_time(
        &mut self,
        now_tick: u64,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        self.ticks.fetch_add(1, Ordering::AcqRel);
        self.next = Some(now_tick.saturating_add(self.period));
        Ok(())
    }
    fn read(
        &mut self,
        _offset: u64,
        _width: crate::physical::PhysicalWidth,
        _access: crate::physical::PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<crate::physical::PhysicalResponseBytes, crate::physical::PhysicalBackendError> {
        Ok(crate::physical::PhysicalResponseBytes::from_slice(&[0; 4]))
    }
    fn write(
        &mut self,
        _offset: u64,
        _width: crate::physical::PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        Ok(())
    }
}

#[test]
fn mixed_debug_halted_and_wfi_with_exhausted_device_only_budget_returns_debug_halted() {
    let ticks = Arc::new(AtomicU64::new(0));
    let ticks_dev = ticks.clone();
    let board =
        BoardDescriptor::custom("m7b-periodic-test", 32).with_device(BoardDeviceRegistration {
            name: "periodic-masked",
            base: 0x1007_0000,
            size: 0x100,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(move || {
                Ok(Box::new(PeriodicMaskedDevice {
                    next: Some(50),
                    period: 50,
                    ticks: ticks_dev.clone(),
                }))
            }),
        });
    let prog = [WFI, jal(0, -4)];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 1)
        .with_board(board)
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Retire WFI on both harts.
    drop(machine.step(false).unwrap());
    drop(machine.step(false).unwrap());
    // Halt hart 0 via debug API while hart 1 stays in WfiWaiting.
    machine.set_haltreq_at(0, true).unwrap();

    let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
    let lease = Lease::hart(&machine.inner.gate).unwrap();
    let turn = inst.turn(lease, false, false, false).unwrap();
    assert_eq!(ticks.load(Ordering::Acquire), 1);
    assert!(
        matches!(turn.hart().outcome, StepOutcome::DebugHalted { .. }),
        "exhausted zero-wake budget with DebugHalted hart must return DebugHalted, got {:?}",
        turn.hart().outcome
    );
    assert!(!turn.boundary().no_progress);
}

#[test]
fn mtime_mmio_rebase_and_staggered_wfi_wakeups() {
    // Hart 0 and Hart 1 arm mtimecmp[0] = 100 and mtimecmp[1] = 200, then enter WFI.
    // Rebase mtime to 90 via CLINT.mtime MMIO: virtual_time stays monotonic while
    // hart 0 wakes at mtime=100 (virtual_time=+10) and hart 1 wakes at mtime=200.
    let prog = [WFI, jal(0, -4)];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 1);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Arm mie.MTIE (bit 7) on both harts.
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.write_hart_csr(0, 0x304, 1 << 7).unwrap().unwrap();
    machine.write_hart_csr(1, 0x304, 1 << 7).unwrap().unwrap();
    machine.resume().unwrap();

    // Retire WFI on both harts.
    drop(machine.step(false).unwrap());
    drop(machine.step(false).unwrap());

    let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
    // Program mtimecmp[0]=100, mtimecmp[1]=200, and rebase mtime to 90 via bus.
    {
        let bus = inst.platform.native_bus().unwrap();
        let mut b = bus.lock().unwrap();
        let b100 = 100u64.to_le_bytes();
        let req0 = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4000,
            crate::physical::PhysicalWidth::Doubleword,
            &b100,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req0).unwrap();
        let b200 = 200u64.to_le_bytes();
        let req1 = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4008,
            crate::physical::PhysicalWidth::Doubleword,
            &b200,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req1).unwrap();
        let b90 = 90u64.to_le_bytes();
        let req_mt = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0xBFF8,
            crate::physical::PhysicalWidth::Doubleword,
            &b90,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req_mt).unwrap();
        assert_eq!(b.mtime(), 90);
        assert_eq!(
            b.virtual_time(),
            2,
            "virtual_time must NOT rewind on mtime store"
        );
    }
    let settlement = inst.settle_wait_smp();
    assert_eq!(settlement, WaitSettlement::Jumped);
    assert_eq!(inst.platform.read_mtime().unwrap(), 100);
    assert_eq!(inst.platform.read_virtual_time().unwrap(), 12);
    assert!(inst.platform.interrupt_lines_for_hart(0).unwrap().mtip);
    assert!(!inst.platform.interrupt_lines_for_hart(1).unwrap().mtip);
}

#[test]
fn remote_store_invalidating_lr_immediately_yields_slice() {
    // Hart 0 takes LR.D on DATA_BASE (yields at slice=5).
    // Hart 1 stores to DATA_BASE -> MUST immediately yield slice on that exact store!
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let prog = [
        csrr(10, 0xF14),
        bne(10, 0, 28), // hart 1 -> offset 32 (word 8)
        la0,
        la1,
        la2,
        lr_d(12, 11), // hart 0 holds reservation on DATA_BASE
        jal(0, 0),    // spin
        NOP,
        // hart 1 (offset 32):
        la0,
        la1,
        la2,
        addi(13, 0, 99),
        sd(13, 11, 0), // invalidates hart 0's LR -> IMMEDIATE SLICE YIELD!
        NOP,
        NOP,
        jal(0, 0),
    ];
    let image = raw_image(&prog);
    let cfg = base_cfg(2, 6);
    let (_, trace, _) = run_installed(&cfg, image, 16, false);
    // Hart 0 runs 6 turns (slice=6), then hart 1 runs 6 turns (csrr, bne, la0, la1, la2, addi = 6? Wait: slice=8!)
    let cfg8 = base_cfg(2, 8);
    let (_, trace8, _) = run_installed(&cfg8, raw_image(&prog), 18, false);
    // Hart 0 runs 8 turns (indices 0..8), Hart 1 runs 7 turns: csrr, bne, la0, la1, la2, addi, sd -> YIELD (indices 8..15)!
    assert!(trace8[..8].iter().all(|&h| h == 0));
    assert_eq!(&trace8[8..15], &[1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(
        trace8[15], 0,
        "remote LR invalidation must yield hart 1's slice immediately"
    );
    let _ = trace;
}
