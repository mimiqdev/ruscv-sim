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

/// Runs up to `budget` total completed turns using `fast_batch` (when
/// `use_fast = true`) or pure `single_step` (when `use_fast = false`),
/// returning the installed domain, per-instruction hart-ID trace (including
/// fast-batch instructions), emitted `PlatformEvent` sequence, and total turns.
fn run_installed(
    config: &MachineConfig,
    image: Arc<LoadImage>,
    budget: u64,
    use_fast: bool,
) -> (Installed, Vec<u32>, Vec<PlatformEvent>, u64) {
    let machine = Machine::new(config.clone());
    machine.install(image).expect("install succeeds");
    machine.resume().expect("resume succeeds");
    let mut installed = machine.inner.installed.lock().unwrap().take().unwrap();
    let mut hart_trace = Vec::new();
    let mut emitted_events = Vec::new();
    let mut executed = 0u64;
    while executed < budget {
        if use_fast && installed.fast_batch_configured() {
            let before_turns: Vec<u64> =
                installed.harts.iter().map(|s| s.completed_turns).collect();
            let out = installed
                .run_fast_batch(budget - executed, TOHOST)
                .expect("fast batch");
            if out.executed > 0 {
                let mut credited_hart = None;
                for (h, slot) in installed.harts.iter().enumerate() {
                    let delta = slot.completed_turns - before_turns[h];
                    if delta > 0 {
                        assert_eq!(
                            delta, out.executed,
                            "fast batch must credit one single active hart"
                        );
                        assert!(credited_hart.is_none(), "fast batch credited two harts");
                        credited_hart = Some(h as u32);
                    }
                }
                let hid = credited_hart.expect("fast batch must credit active hart");
                hart_trace.extend(std::iter::repeat_n(hid, out.executed as usize));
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
        emitted_events.extend(turn.events().iter().cloned());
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
    (installed, hart_trace, emitted_events, executed)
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
        let f_fprs: [u64; 32] = std::array::from_fn(|r| fh.fpr.read(r).bits());
        let s_fprs: [u64; 32] = std::array::from_fn(|r| sh.fpr.read(r).bits());
        assert_eq!(f_fprs, s_fprs, "{label}: hart {h} fprs");
        assert_eq!(fh.fcsr, sh.fcsr, "{label}: hart {h} fcsr");
        assert_eq!(
            fh.reservation, sh.reservation,
            "{label}: hart {h} reservation"
        );
        assert_eq!(
            fast.harts[h].completed_turns, slow.harts[h].completed_turns,
            "{label}: hart {h} completed_turns"
        );
        assert_eq!(
            fast.harts[h].retired_instructions, slow.harts[h].retired_instructions,
            "{label}: hart {h} retired_instructions"
        );
        assert_eq!(
            fh.csr.minstret_value(),
            sh.csr.minstret_value(),
            "{label}: hart {h} minstret"
        );
        fh.csr
            .assert_eq_full(&sh.csr, &format!("{label}: hart {h}"));
        assert_eq!(
            format!("{:?}", fast.harts[h].core.ext_states()),
            format!("{:?}", slow.harts[h].core.ext_states()),
            "{label}: hart {h} ext_states"
        );
    }
    let f_ram = fast.platform.ram.host_read(0, RAM_SIZE).unwrap();
    let s_ram = slow.platform.ram.host_read(0, RAM_SIZE).unwrap();
    assert_eq!(f_ram, s_ram, "{label}: full RAM mismatch");
}

fn assert_full_parity(
    fast: (&Installed, &[u32], &[PlatformEvent]),
    slow: (&Installed, &[u32], &[PlatformEvent]),
    label: &str,
) {
    assert_bit_exact_parity(fast.0, slow.0, label);
    assert_eq!(fast.1, slow.1, "{label}: per-instruction hart_trace");
    assert_eq!(fast.2, slow.2, "{label}: emitted PlatformEvent order");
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
        let (fast, f_trace, f_events, f_exec) = run_installed(&cfg, image.clone(), 1200, true);
        let (slow, s_trace, s_events, s_exec) = run_installed(&cfg, image.clone(), 1200, false);
        assert_eq!(f_exec, 1200);
        assert_eq!(s_exec, 1200);
        assert_full_parity(
            (&fast, &f_trace, &f_events),
            (&slow, &s_trace, &s_events),
            &format!("lr_sc_slice_{slice}"),
        );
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
        let (fast, f_trace, f_events, _) = run_installed(&cfg, amo_img.clone(), 600, true);
        let (slow, s_trace, s_events, _) = run_installed(&cfg, amo_img.clone(), 600, false);
        assert_full_parity(
            (&fast, &f_trace, &f_events),
            (&slow, &s_trace, &s_events),
            &format!("amo_slice_{slice}"),
        );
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
    let (single_200, single_trace, single_events, _) =
        run_installed(&cfg, image.clone(), 200, true);

    // Split run(100) + run(100)
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let mut split = machine.inner.installed.lock().unwrap().take().unwrap();
    let mut split_trace = Vec::new();
    let mut split_events = Vec::new();
    let mut done = 0u64;
    for target in [100u64, 200] {
        while done < target {
            if split.fast_batch_configured() {
                let before: Vec<u64> = split.harts.iter().map(|s| s.completed_turns).collect();
                let out = split.run_fast_batch(target - done, TOHOST).unwrap();
                if out.executed > 0 {
                    let hid = split
                        .harts
                        .iter()
                        .enumerate()
                        .find(|(h, s)| s.completed_turns > before[*h])
                        .unwrap()
                        .0 as u32;
                    split_trace.extend(std::iter::repeat_n(hid, out.executed as usize));
                    done += out.executed;
                    continue;
                }
            }
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let turn = split.turn(lease, false, true, true).unwrap();
            let hid = turn.hart_id();
            split_events.extend(turn.events().iter().cloned());
            drop(turn);
            split_trace.push(hid);
            done += 1;
        }
    }
    assert_full_parity(
        (&split, &split_trace, &split_events),
        (&single_200, &single_trace, &single_events),
        "split_100_100_vs_200",
    );
}

#[test]
fn pause_and_zawrs_yield_slice_with_fast_vs_single_step_parity() {
    // Hart 0 executes: addi x5, x5, 1; pause; addi x6, x6, 1; wrs.sto; jal 0, -16
    let prog = [addi(5, 5, 1), PAUSE, addi(6, 6, 1), WRS_STO, jal(0, -16)];
    let image = raw_image(&prog);
    let mut cfg = base_cfg(2, 64);
    cfg.extensions.push(crate::ext::zawrs_extension());

    let (fast, f_trace, f_events, _) = run_installed(&cfg, image.clone(), 40, true);
    let (slow, trace, s_events, _) = run_installed(&cfg, image, 40, false);
    assert_full_parity(
        (&fast, &f_trace, &f_events),
        (&slow, &trace, &s_events),
        "pause_zawrs",
    );
    // Hart 0 runs 2 turns (addi, pause -> YIELD!), then Hart 1 runs 2 turns (addi, pause -> YIELD!).
    assert_eq!(&trace[..8], &[0, 0, 1, 1, 0, 0, 1, 1]);
}

#[test]
fn dirty_page_log_coherence_zero_lr_remote_code_write() {
    // P2-2: Prime Hart 0's decode/icache by executing `target_code` FIRST
    // (observing x20 = 11), THEN let Hart 1 patch `target_code[0]` twice
    // (11 -> 42 -> 99) with intervening execution on Hart 0, with ZERO active
    // LR watches, verifying both fast and single-step modes match bit-exact.
    let target_code = 0x8000_2000u64;
    let flag_addr = DATA_BASE;
    let [lt0, lt1, lt2] = load_paddr_hi(11, target_code);
    let [lf0, lf1, lf2] = load_paddr_hi(18, flag_addr);
    let patch_42 = addi(20, 0, 42);
    let patch_99 = addi(20, 0, 99);
    // Helper encodings for lui+addi to materialize arbitrary 32-bit instruction words.
    let imm_lo_42 = (patch_42 & 0xFFF) as i32;
    let imm_lo_42_s = if imm_lo_42 >= 0x800 {
        imm_lo_42 - 0x1000
    } else {
        imm_lo_42
    };
    let imm_hi_42 = ((patch_42 as i32 - imm_lo_42_s) as u32) >> 12;
    let imm_lo_99 = (patch_99 & 0xFFF) as i32;
    let imm_lo_99_s = if imm_lo_99 >= 0x800 {
        imm_lo_99 - 0x1000
    } else {
        imm_lo_99
    };
    let imm_hi_99 = ((patch_99 as i32 - imm_lo_99_s) as u32) >> 12;
    let lw = |rd: u32, rs1: u32, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
    };

    let image = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                csrr(10, 0xF14), // 0
                lt0,             // 1
                lt1,             // 2
                lt2,             // 3: x11 = target_code
                lf0,             // 4
                lf1,             // 5
                lf2,             // 6: x18 = flag_addr
                bne(10, 0, 52),  // 7: hart 1 -> word 20 (offset +52 -> 0x50)
                // hart 0 (words 8..19):
                // 1) Execute initial target_code -> x20 = 11 (primes decode/icache!)
                jalr(1, 11, 0), // 8
                add(21, 20, 0), // 9: x21 = 11
                addi(13, 0, 1), // 10
                sw(13, 18, 0),  // 11: flag = 1 (hart 1 may apply patch 1)
                // wait_p1 (word 12..14):
                lw(14, 18, 0),   // 12
                addi(15, 0, 2),  // 13
                bne(14, 15, -8), // 14: wait until flag == 2
                jalr(1, 11, 0),  // 15: execute patched target_code -> x20 = 42
                add(22, 20, 0),  // 16: x22 = 42
                addi(13, 0, 3),  // 17
                sw(13, 18, 0),   // 18: flag = 3 (hart 1 may apply patch 2)
                jal(0, 28),      // 19 -> word 26 (wait_p2)
                // hart 1 (words 20..25):
                lw(14, 18, 0),             // 20
                addi(15, 0, 1),            // 21
                bne(14, 15, -8),           // 22: wait until flag == 1
                lui(12, imm_hi_42),        // 23
                addi(12, 12, imm_lo_42_s), // 24
                sw(12, 11, 0),             // 25: patch target_code[0] = addi x20, x0, 42
                                           // wait! Hart 0 jumps to word 26: let's put wait_p2 after hart 1 finishes!
            ],
        ),
        (target_code, &[addi(20, 0, 11), jalr(0, 1, 0)]),
    ]);
    // Rewrite with clean non-overlapping hart 0 / hart 1 blocks.
    drop(image);
    let image = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                csrr(10, 0xF14), // 0
                lt0,             // 1
                lt1,             // 2
                lt2,             // 3: x11 = target_code
                lf0,             // 4
                lf1,             // 5
                lf2,             // 6: x18 = flag_addr
                bne(10, 0, 72),  // 7: hart 1 -> word 25 (7 + 18 = 25)
                // hart 0 (words 8..24):
                jalr(1, 11, 0),  // 8: prime icache -> x20 = 11
                add(21, 20, 0),  // 9: save 11
                addi(13, 0, 1),  // 10
                sw(13, 18, 0),   // 11: flag = 1
                lw(14, 18, 0),   // 12
                addi(15, 0, 2),  // 13
                bne(14, 15, -8), // 14: wait flag == 2
                jalr(1, 11, 0),  // 15: execute patch 1 -> x20 = 42
                add(22, 20, 0),  // 16: save 42
                addi(13, 0, 3),  // 17
                sw(13, 18, 0),   // 18: flag = 3
                lw(14, 18, 0),   // 19
                addi(15, 0, 4),  // 20
                bne(14, 15, -8), // 21: wait flag == 4
                jalr(1, 11, 0),  // 22: execute patch 2 -> x20 = 99
                add(23, 20, 0),  // 23: save 99
                jal(0, 0),       // 24: done
                // hart 1 (words 25..38):
                lw(14, 18, 0),             // 25
                addi(15, 0, 1),            // 26
                bne(14, 15, -8),           // 27: wait flag == 1
                lui(12, imm_hi_42),        // 28
                addi(12, 12, imm_lo_42_s), // 29
                sw(12, 11, 0),             // 30: patch 1 (42)
                addi(13, 0, 2),            // 31
                sw(13, 18, 0),             // 32: flag = 2
                lw(14, 18, 0),             // 33
                addi(15, 0, 3),            // 34
                bne(14, 15, -8),           // 35: wait flag == 3
                lui(12, imm_hi_99),        // 36
                addi(12, 12, imm_lo_99_s), // 37
                sw(12, 11, 0),             // 38: patch 2 (99)
                addi(13, 0, 4),            // 39
                sw(13, 18, 0),             // 40: flag = 4
                jal(0, 0),                 // 41: done
            ],
        ),
        (target_code, &[addi(20, 0, 11), jalr(0, 1, 0)]),
    ]);

    let cfg = base_cfg(2, 16);
    let (fast, f_trace, f_events, _) = run_installed(&cfg, image.clone(), 400, true);
    let (slow, s_trace, s_events, _) = run_installed(&cfg, image, 400, false);
    assert_full_parity(
        (&fast, &f_trace, &f_events),
        (&slow, &s_trace, &s_events),
        "dirty_page_log_zero_lr_double_patch",
    );
    assert_eq!(
        fast.harts[0].core.state().regs[21],
        11,
        "initial primed read"
    );
    assert_eq!(
        fast.harts[0].core.state().regs[22],
        42,
        "first remote patch"
    );
    assert_eq!(
        fast.harts[0].core.state().regs[23],
        99,
        "second remote patch"
    );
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
    let (_, trace, _, _) = run_installed(&cfg, image, 12, false);
    assert_eq!(
        trace[..11],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        "self-store must not spuriously yield hart 0's slice"
    );
    let (fast, _, _, _) = run_installed(&cfg, raw_image(&prog), 12, true);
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
    let make_cfg = |fired: Arc<AtomicBool>| {
        let board =
            BoardDescriptor::custom("m7b-dma-test", 32).with_device(BoardDeviceRegistration {
                name: "mid-slice-dma",
                base: TEST_DMA_DEV,
                size: 0x100,
                dma_policy: DmaPolicy::RamOnly,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(MidSliceDmaDevice {
                        armed: Some(5),
                        fired: fired.clone(),
                        target_pa: DATA_BASE,
                    }))
                }),
            });
        base_cfg(2, 64).with_board(board)
    };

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

    // P2-5: verify BOTH single-step and fast modes split at exact tick 5 and match bit-exact.
    let fired_slow = Arc::new(AtomicBool::new(false));
    let (slow, s_trace, s_events, _) =
        run_installed(&make_cfg(fired_slow.clone()), image.clone(), 10, false);
    assert!(
        fired_slow.load(Ordering::Acquire),
        "slow: on_time DMA must fire at tick 5"
    );
    assert_eq!(
        slow.harts[0].core.state().regs[15],
        1,
        "slow: SC must fail after DMA"
    );
    assert!(
        s_trace[..10].iter().all(|&h| h == 0),
        "slow: boundary on_time DMA must NOT arm a deferred slice yield: {s_trace:?}"
    );

    let fired_fast = Arc::new(AtomicBool::new(false));
    let (fast, f_trace, f_events, _) =
        run_installed(&make_cfg(fired_fast.clone()), image, 10, true);
    assert!(
        fired_fast.load(Ordering::Acquire),
        "fast: on_time DMA must fire at tick 5"
    );
    assert_eq!(
        fast.harts[0].core.state().regs[15],
        1,
        "fast: SC must fail after DMA"
    );
    assert_full_parity(
        (&fast, &f_trace, &f_events),
        (&slow, &s_trace, &s_events),
        "mid_slice_on_time_dma_fast_vs_slow",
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
    let cfg = base_cfg(2, 4)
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

    // P2-7: Clear hart 0's MTIE and continue settling to verify hart 1 wakes at mtime=200.
    inst.harts[0].core.write_csr(0x304, 0).unwrap();
    let settlement2 = inst.settle_wait_smp();
    assert_eq!(settlement2, WaitSettlement::Jumped);
    assert_eq!(inst.platform.read_mtime().unwrap(), 200);
    assert_eq!(inst.platform.read_virtual_time().unwrap(), 112);
    assert!(inst.platform.interrupt_lines_for_hart(1).unwrap().mtip);
}

#[test]
fn remote_store_invalidating_lr_immediately_yields_slice() {
    // P1-1 regression: Hart 0 takes LR.D on DATA_BASE (yields at slice=8).
    // Hart 1 executes 7 instructions and invalidates hart 0's LR on instruction 7 (sd).
    // BOTH single-step AND fast modes MUST stop Hart 1's slice at instruction 7,
    // yielding (9, 7) completed turns on a 16-turn budget and bit-exact parity!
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
        sd(13, 11, 0), // instruction 7: invalidates hart 0's LR -> IMMEDIATE SLICE YIELD!
        NOP,
        NOP,
        jal(0, 0),
    ];
    let cfg8 = base_cfg(2, 8);
    let (slow, s_trace, s_events, _) = run_installed(&cfg8, raw_image(&prog), 16, false);
    let (fast, f_trace, f_events, _) = run_installed(&cfg8, raw_image(&prog), 16, true);
    assert_full_parity(
        (&fast, &f_trace, &f_events),
        (&slow, &s_trace, &s_events),
        "p1_1_remote_lr_invalidation_exact_16",
    );
    // Hart 0 runs 8 turns (indices 0..8), Hart 1 runs 7 turns (indices 8..15), then Hart 0 runs turn 15!
    assert_eq!(slow.harts[0].completed_turns, 9);
    assert_eq!(slow.harts[1].completed_turns, 7);
    assert_eq!(fast.harts[0].completed_turns, 9);
    assert_eq!(fast.harts[1].completed_turns, 7);
    assert!(s_trace[..8].iter().all(|&h| h == 0));
    assert_eq!(&s_trace[8..15], &[1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(s_trace[15], 0);
}

const fn lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
}
const fn ld(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
}
const fn amoswap_w_aq(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (0b00001 << 27) | (1 << 26) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
}
const fn amoswap_w_rl(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (0b00001 << 27) | (1 << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
}
const fn sfence_vma(rs1: u32, rs2: u32) -> u32 {
    (0b0001001 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
const fn hfence_vvma(rs1: u32, rs2: u32) -> u32 {
    (0b0010001 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
const fn hfence_gvma(rs1: u32, rs2: u32) -> u32 {
    (0b0110001 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}

// ---------------------------------------------------------------------------
// P1-2: Retiring WFI into sleep must immediately yield the current slice
// ---------------------------------------------------------------------------
#[test]
fn wfi_retirement_immediately_yields_slice() {
    let prog = [WFI, NOP, jal(0, 0)];
    let cfg = base_cfg(2, 64);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    let t0 = machine.step(false).unwrap();
    assert_eq!(t0.hart_id(), 0);
    assert!(matches!(
        t0.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t0);

    let guard = machine.inner.installed.lock().unwrap();
    let inst = guard.as_ref().unwrap();
    assert!(
        inst.harts[0].core.is_wfi_waiting(),
        "hart 0 must be in wfi_wait immediately after retiring WFI"
    );
    assert_eq!(
        (inst.active_hart_cursor, inst.slice_turns_completed),
        (1, 0),
        "retiring WFI into sleep must immediately yield slice to hart 1"
    );
}

#[test]
fn wfi_retirement_with_pending_timer_executes_other_hart_next() {
    let prog = [WFI, NOP, jal(0, 0)];
    let cfg = base_cfg(2, 64);

    for use_fast in [false, true] {
        let machine = Machine::new(cfg.clone());
        machine.install(raw_image(&prog)).unwrap();
        machine.resume().unwrap();
        {
            let mut guard = machine.inner.installed.lock().unwrap();
            let inst = guard.as_mut().unwrap();
            inst.harts[0].core.write_csr(0x304, 1 << 7).unwrap();
            let bus = inst.platform.native_bus().unwrap();
            let mut b = bus.lock().unwrap();
            let b1 = 1u64.to_le_bytes();
            let req = crate::physical::PhysicalRequest::write(
                crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4000,
                crate::physical::PhysicalWidth::Doubleword,
                &b1,
            )
            .unwrap();
            crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req).unwrap();
        }
        // Fast batch must bail out on WFI and yield via single-step turn_smp identically.
        if use_fast {
            let mut guard = machine.inner.installed.lock().unwrap();
            let inst = guard.as_mut().unwrap();
            let out = inst.run_fast_batch(64, TOHOST).unwrap();
            assert_eq!(out.executed, 0, "WFI must exit fast batch");
        }
        let t0 = machine.step(false).unwrap();
        assert_eq!(t0.hart_id(), 0);
        drop(t0);
        {
            let guard = machine.inner.installed.lock().unwrap();
            let inst = guard.as_ref().unwrap();
            assert_eq!(
                (inst.active_hart_cursor, inst.slice_turns_completed),
                (1, 0),
                "use_fast={use_fast}: WFI retirement must yield even when timer becomes pending"
            );
        }
        let t1 = machine.step(false).unwrap();
        assert_eq!(
            t1.hart_id(),
            1,
            "use_fast={use_fast}: next step must execute Hart 1, not Hart 0"
        );
    }
}

// ---------------------------------------------------------------------------
// P1-3: Halting one hart must NOT block debugger runner while others remain
//       runnable or waiting on armed events (ADR-0006 §§3.2.2 & 3.3.3)
// ---------------------------------------------------------------------------
#[test]
fn debug_blocked_allows_runnable_and_timer_armed_wfi_harts() {
    let prog = [NOP, NOP, jal(0, -8)];
    let mut cfg = base_cfg(2, 1);
    cfg.ram_size_override = Some(RAM_SIZE);
    let mut owned = OwnedMachine::new(cfg, raw_image(&prog)).unwrap();

    // Activate DM (dmcontrol.dmactive = 1) and halt Hart 0 (haltreq | dmactive = 0x8000_0001).
    owned.dmi_write(0x10, 0x0000_0001).unwrap();
    owned.dmi_write(0x10, 0x8000_0001).unwrap();
    // Step Hart 0 into Debug Mode (turn executes haltreq entry on Hart 0).
    let t = owned.step(false).unwrap();
    assert_eq!(t.hart_id(), 0);
    assert!(matches!(t.hart().outcome, StepOutcome::DebugHalted { .. }));
    drop(t);

    // Hart 0 is halted, Hart 1 is runnable -> debug_blocked MUST be false!
    assert!(
        !owned.debug_blocked(),
        "halting hart 0 must not block runner while hart 1 is runnable"
    );
    // Hart 1 must continue advancing through OwnedMachine::step().
    let t1 = owned.step(false).unwrap();
    assert_eq!(t1.hart_id(), 1);
    assert!(matches!(
        t1.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t1);

    // Verify SBA RAM write + read via DM registers while Hart 0 is halted and
    // Hart 1 is runnable (debug_blocked remains false and Hart 1 advances).
    {
        let mut sba_owned =
            OwnedMachine::new(base_cfg(2, 1), raw_image(&[NOP, NOP, jal(0, -8)])).unwrap();
        sba_owned.dmi_write(0x10, 0x0000_0001).unwrap(); // dmactive = 1
        sba_owned.dmi_write(0x10, 0x8000_0001).unwrap(); // haltreq hart 0
        let th = sba_owned.step(false).unwrap();
        assert_eq!(th.hart_id(), 0);
        assert!(matches!(th.hart().outcome, StepOutcome::DebugHalted { .. }));
        drop(th);
        assert!(!sba_owned.debug_blocked());

        // sbcs: sbaccess=2 (32-bit word), sbreadonaddr=0
        sba_owned.dmi_write(0x38, 2 << 17).unwrap();
        sba_owned.dmi_write(0x39, DATA_BASE as u32).unwrap();
        sba_owned.dmi_write(0x3A, (DATA_BASE >> 32) as u32).unwrap();
        sba_owned.dmi_write(0x3C, 0xCAFE_BABE).unwrap();
        let _ = sba_owned.debug_boundary(false).unwrap();
        // Hart 1 advances while Hart 0 remains halted.
        let t1 = sba_owned.step(false).unwrap();
        assert_eq!(t1.hart_id(), 1);
        assert!(matches!(
            t1.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        drop(t1);
        // Verify RAM write landed via SBA.
        let got = sba_owned
            .test_domain()
            .platform
            .ram
            .host_read(DATA_BASE - RAM_BASE, 4)
            .unwrap();
        assert_eq!(got, 0xCAFE_BABEu32.to_le_bytes());
        // Resume Hart 0 (clear haltreq, set resumereq) and confirm Hart 0 runs.
        sba_owned.dmi_write(0x10, 0x4000_0001).unwrap();
        let tr = sba_owned.step(false).unwrap();
        assert_eq!(tr.hart_id(), 0);
        assert!(matches!(
            tr.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
    }

    // Halt Hart 1 too (hartsel = 1 -> bit 16, haltreq | dmactive).
    owned.dmi_write(0x10, 0x8001_0001).unwrap();
    let t2 = owned.step(false).unwrap();
    assert_eq!(t2.hart_id(), 1);
    assert!(matches!(t2.hart().outcome, StepOutcome::DebugHalted { .. }));
    drop(t2);
    assert!(
        owned.debug_blocked(),
        "both harts DebugHalted must block under dcsr.stoptime == 1"
    );

    // Mixed DebugHalted (hart 0) + un-armed WfiWaiting (hart 1) -> debug_blocked == true.
    let wfi_prog = [WFI, jal(0, -4)];
    let mut cfg2 = base_cfg(2, 1);
    cfg2.ram_size_override = Some(RAM_SIZE);
    let mut owned2 = OwnedMachine::new(cfg2, raw_image(&wfi_prog)).unwrap();
    owned2.dmi_write(0x10, 0x0000_0001).unwrap();
    // Put both harts into WFI first.
    drop(owned2.step(false).unwrap());
    drop(owned2.step(false).unwrap());
    // Halt Hart 0.
    owned2.dmi_write(0x10, 0x8000_0001).unwrap();
    let th = owned2.step(false).unwrap();
    assert_eq!(th.hart_id(), 0);
    assert!(matches!(th.hart().outcome, StepOutcome::DebugHalted { .. }));
    drop(th);
    assert!(
        owned2.debug_blocked(),
        "mixed DebugHalted + un-armed WfiWaiting must block"
    );

    // Now arm a future timer on Hart 1 (mie.MTIE = 1, mtimecmp[1] = 100) ->
    // debug_blocked MUST become false and shared time advances to wake Hart 1!
    {
        let inst = owned2.test_domain_mut();
        inst.harts[1].core.write_csr(0x304, 1 << 7).unwrap();
        let bus = inst.platform.native_bus().unwrap();
        let mut b = bus.lock().unwrap();
        let b100 = 100u64.to_le_bytes();
        let req = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4008,
            crate::physical::PhysicalWidth::Doubleword,
            &b100,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req).unwrap();
    }
    assert!(
        !owned2.debug_blocked(),
        "mixed DebugHalted + timer-armed WfiWaiting must NOT block"
    );
    let tw = owned2.test_domain_mut().settle_wait_smp();
    assert_eq!(tw, WaitSettlement::Jumped);
    let inst = owned2.test_domain();
    assert_eq!(inst.platform.read_mtime().unwrap(), 100);
    assert!(inst.harts[0].core.in_debug_mode());
    assert!(inst.platform.interrupt_lines_for_hart(1).unwrap().mtip);
}

// ---------------------------------------------------------------------------
// P1-4: Explicit single-step reports Waiting (not DebugHalted) for mixed
//       DebugHalted + WfiWaiting harts (ADR-0006 §3.1.3)
// ---------------------------------------------------------------------------
#[test]
fn single_step_mixed_debug_halted_and_wfi_returns_waiting() {
    let prog = [WFI, jal(0, -4)];
    let cfg = base_cfg(2, 1);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    // Retire WFI on both harts.
    drop(machine.step(false).unwrap());
    drop(machine.step(false).unwrap());

    // Assert haltreq on Hart 0 and step Hart 0 into Debug Mode.
    machine.set_haltreq_at(0, true).unwrap();
    let th = machine.step(false).unwrap();
    assert_eq!(th.hart_id(), 0);
    assert!(matches!(th.hart().outcome, StepOutcome::DebugHalted { .. }));
    drop(th);

    let vtime_before = machine
        .inner
        .installed
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .platform
        .read_virtual_time()
        .unwrap();

    // Explicit Machine::step(false) MUST return Waiting with zero time advance!
    let next = machine.step(false).unwrap();
    assert!(
        matches!(next.hart().outcome, StepOutcome::Waiting),
        "single-step mixed DebugHalted + WfiWaiting must return Waiting, got {:?}",
        next.hart().outcome
    );
    drop(next);
    let vtime_after = machine
        .inner
        .installed
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .platform
        .read_virtual_time()
        .unwrap();
    assert_eq!(
        vtime_after, vtime_before,
        "explicit single-step must advance zero time"
    );

    // Non-single-step run/settle path still returns DebugHalted when next_event_tick == None.
    let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
    let lease = Lease::hart(&machine.inner.gate).unwrap();
    let run_turn = inst.turn(lease, false, false, false).unwrap();
    assert!(matches!(
        run_turn.hart().outcome,
        StepOutcome::DebugHalted { .. }
    ));
}

// ---------------------------------------------------------------------------
// P1-5: Saturated timer deadlines at u64::MAX must never infinite-loop
// ---------------------------------------------------------------------------
#[test]
fn saturated_u64_max_timer_after_mtime_rebase_returns_no_progress() {
    let prog = [WFI, jal(0, -4)];
    let cfg = base_cfg(2, 1);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.write_hart_csr(0, 0x304, 1 << 7).unwrap().unwrap();
    machine.resume().unwrap();

    // Both harts retire WFI -> virtual_time == 2.
    drop(machine.step(false).unwrap());
    drop(machine.step(false).unwrap());

    let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
    {
        let bus = inst.platform.native_bus().unwrap();
        let mut b = bus.lock().unwrap();
        // mtimecmp[0] = u64::MAX, rebase mtime = 0 (virtual_time stays 2).
        let bmax = u64::MAX.to_le_bytes();
        let req_cmp = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0x4000,
            crate::physical::PhysicalWidth::Doubleword,
            &bmax,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req_cmp).unwrap();
        let b0 = 0u64.to_le_bytes();
        let req_mt = crate::physical::PhysicalRequest::write(
            crate::platform::SYSTEM_BUS_CLINT_BASE + 0xBFF8,
            crate::physical::PhysicalWidth::Doubleword,
            &b0,
        )
        .unwrap();
        crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req_mt).unwrap();
        assert_eq!(b.mtime(), 0);
        assert_eq!(b.virtual_time(), 2);
    }

    assert_eq!(
        inst.next_event_tick_smp(2, 0),
        None,
        "overflowing compare - mtime target must not saturate to u64::MAX"
    );
    assert_eq!(
        inst.settle_wait_smp(),
        WaitSettlement::NoProgress,
        "saturated timer deadline must terminate cleanly with NoProgress"
    );
    // Direct check at virtual_time == u64::MAX as well.
    assert_eq!(inst.next_event_tick_smp(u64::MAX, 0), None);
}

// ---------------------------------------------------------------------------
// P1-6: Timed-device terminal and non-HartControl events must never be dropped
// ---------------------------------------------------------------------------
struct TimedEventDevice {
    initial_deadline: Option<u64>,
    armed: Option<u64>,
    event: PlatformEvent,
    fired: Arc<AtomicBool>,
}

impl MmioDevice for TimedEventDevice {
    fn name(&self) -> &'static str {
        "timed-event-dev"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {
        self.armed = self.initial_deadline;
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
        ctx.publish_event(self.event.clone());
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
fn timed_device_syscon_poweroff_not_dropped_in_smp() {
    let prog = [
        addi(5, 5, 1),
        addi(5, 5, 1),
        addi(5, 5, 1),
        addi(5, 5, 1),
        addi(5, 5, 1),  // tick 5 reached after this 5th instruction!
        addi(6, 0, 99), // MUST NEVER execute!
        jal(0, 0),
    ];
    for use_fast in [false, true] {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_dev = fired.clone();
        let board =
            BoardDescriptor::custom("m7b-poweroff-test", 32).with_device(BoardDeviceRegistration {
                name: "timed-poweroff",
                base: 0x1008_0000,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(TimedEventDevice {
                        initial_deadline: Some(5),
                        armed: Some(5),
                        event: PlatformEvent::SysconPoweroff(7),
                        fired: fired_dev.clone(),
                    }))
                }),
            });
        let cfg = base_cfg(2, 64).with_board(board);
        let (inst, trace, events, exec) = run_installed(&cfg, raw_image(&prog), 20, use_fast);
        assert!(
            fired.load(Ordering::Acquire),
            "use_fast={use_fast}: timer must fire"
        );
        assert_eq!(
            exec, 5,
            "use_fast={use_fast}: zero post-tick-5 instructions may execute"
        );
        assert_eq!(trace.len(), 5);
        assert_eq!(
            inst.harts[0].core.state().regs[6],
            0,
            "use_fast={use_fast}: instruction at tick 5 must not have executed"
        );
        assert!(
            events.contains(&PlatformEvent::SysconPoweroff(7)),
            "use_fast={use_fast}: SysconPoweroff(7) must be surfaced, got {events:?}"
        );
    }
}

#[test]
fn timed_device_syscon_reset_watchdog_and_htif_in_smp_and_wfi() {
    // 1. SysconReset during WFI settle_wait.
    {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_dev = fired.clone();
        let board =
            BoardDescriptor::custom("m7b-reset-wfi", 32).with_device(BoardDeviceRegistration {
                name: "timed-reset",
                base: 0x1008_1000,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(TimedEventDevice {
                        initial_deadline: Some(10),
                        armed: Some(10),
                        event: PlatformEvent::SysconReset,
                        fired: fired_dev.clone(),
                    }))
                }),
            });
        let cfg = base_cfg(2, 1).with_board(board);
        let machine = Machine::new(cfg);
        machine
            .install(raw_image(&[WFI, addi(6, 0, 77), jal(0, 0)]))
            .unwrap();
        machine.resume().unwrap();
        drop(machine.step(false).unwrap());
        drop(machine.step(false).unwrap());
        let s = machine.settle_wait().unwrap();
        assert_eq!(s, WaitSettlement::Jumped);
        assert!(fired.load(Ordering::Acquire));
        let turn = machine.step(false).unwrap();
        assert!(matches!(turn.hart().outcome, StepOutcome::Waiting));
        assert!(
            turn.events().contains(&PlatformEvent::SysconReset),
            "SysconReset from WFI settle_wait must be delivered, got {:?}",
            turn.events()
        );
        drop(turn);
        assert_eq!(machine.inspect_hart(0).unwrap().hart.regs[6], 0);
    }

    // 2. WatchdogReset during WFI settle_wait.
    {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_dev = fired.clone();
        let board =
            BoardDescriptor::custom("m7b-wdt-wfi", 32).with_device(BoardDeviceRegistration {
                name: "timed-wdt",
                base: 0x1008_2000,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(TimedEventDevice {
                        initial_deadline: Some(10),
                        armed: Some(10),
                        event: PlatformEvent::WatchdogReset,
                        fired: fired_dev.clone(),
                    }))
                }),
            });
        let cfg = base_cfg(2, 1).with_board(board);
        let machine = Machine::new(cfg);
        machine.install(raw_image(&[WFI, jal(0, -4)])).unwrap();
        machine.resume().unwrap();
        drop(machine.step(false).unwrap());
        drop(machine.step(false).unwrap());
        assert_eq!(machine.settle_wait().unwrap(), WaitSettlement::Jumped);
        assert!(fired.load(Ordering::Acquire));
        let turn = machine.step(false).unwrap();
        assert!(
            turn.events().contains(&PlatformEvent::WatchdogReset),
            "WatchdogReset from WFI settle_wait must be delivered, got {:?}",
            turn.events()
        );
        assert_eq!(turn.hart().control.before_pc, RAM_BASE);
    }

    // 3. Non-terminal HtifWrite from timed device during runnable SMP execution.
    {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_dev = fired.clone();
        let htif_val = (1u64 << 56) | (1u64 << 48) | b'A' as u64;
        let board =
            BoardDescriptor::custom("m7b-htif-smp", 32).with_device(BoardDeviceRegistration {
                name: "timed-htif",
                base: 0x1008_3000,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(TimedEventDevice {
                        initial_deadline: Some(3),
                        armed: Some(3),
                        event: PlatformEvent::HtifWrite(htif_val),
                        fired: fired_dev.clone(),
                    }))
                }),
            });
        let cfg = base_cfg(2, 64).with_board(board);
        let (_, _, events, _) =
            run_installed(&cfg, raw_image(&[NOP, NOP, NOP, NOP, jal(0, 0)]), 8, true);
        assert!(fired.load(Ordering::Acquire));
        assert!(
            events.contains(&PlatformEvent::HtifWrite(htif_val)),
            "non-terminal HtifWrite from timed device must not be dropped, got {events:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// P2-4: True AMO spinlock (`amoswap.w.aq` / `amoswap.w.rl`) mutual exclusion
// ---------------------------------------------------------------------------
#[test]
fn fast_vs_single_step_amoswap_spinlock_mutual_exclusion() {
    let lock_addr = DATA_BASE;
    let [ll0, ll1, ll2] = load_paddr_hi(11, lock_addr);
    let prog = [
        ll0,
        ll1,
        ll2,            // x11 = &lock (counter at +8)
        addi(12, 0, 5), // x12 = iterations per hart = 5
        addi(13, 0, 1), // x13 = 1 (locked value)
        // acquire (word 5):
        amoswap_w_aq(14, 13, 11), // x14 = old lock
        bne(14, 0, -4),           // spin until acquired (x14 == 0)
        // non-atomic multi-instruction critical section: counter += 2
        ld(15, 11, 8),
        addi(15, 15, 1),
        sd(15, 11, 8),
        ld(15, 11, 8),
        addi(15, 15, 1),
        sd(15, 11, 8),
        // release:
        amoswap_w_rl(0, 0, 11),
        addi(12, 12, -1),
        bne(12, 0, -40), // back to word 5 (offset -40 = -10 words)
        jal(0, 0),
    ];
    let img = raw_image(&prog);
    for slice in [1u64, 64] {
        let cfg = base_cfg(4, slice);
        let (fast, f_trace, f_events, _) = run_installed(&cfg, img.clone(), 1600, true);
        let (slow, s_trace, s_events, _) = run_installed(&cfg, img.clone(), 1600, false);
        assert_full_parity(
            (&fast, &f_trace, &f_events),
            (&slow, &s_trace, &s_events),
            &format!("amoswap_spinlock_slice_{slice}"),
        );
        let lock_val = u32::from_le_bytes(
            fast.platform
                .ram
                .host_read(lock_addr - RAM_BASE, 4)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let counter = u64::from_le_bytes(
            fast.platform
                .ram
                .host_read(lock_addr - RAM_BASE + 8, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        assert_eq!(lock_val, 0, "spinlock must be released (slice={slice})");
        assert_eq!(
            counter, 40,
            "4 harts x 5 locked critical sections x +2 = 40 (slice={slice})"
        );
    }
}

// ---------------------------------------------------------------------------
// P2-6: Full guest MMIO HartControl Start/Stop + latched haltreq
// ---------------------------------------------------------------------------
#[test]
fn guest_mmio_hart_control_start_stop_and_latched_haltreq() {
    let fired = Arc::new(AtomicU64::new(0));
    let fired_dev = fired.clone();
    let board = BoardDescriptor::custom("m7b-mmio-hc", 32).with_device(BoardDeviceRegistration {
        name: "hart-ctrl",
        base: TEST_CTRL_DEV,
        size: 0x100,
        dma_policy: DmaPolicy::None,
        irq_bindings: Vec::new(),
        factory: Arc::new(move || {
            Ok(Box::new(HartCtrlDevice {
                fired_count: fired_dev.clone(),
                start_deadline: None,
            }))
        }),
    });
    // Hart 0 writes 1 to TEST_CTRL_DEV+0 (Start hart 1 at RAM_BASE+0x40), waits,
    // writes 1 to TEST_CTRL_DEV+4 (Stop hart 1).
    let entry1 = RAM_BASE + 0x40;
    let [lc0, lc1, lc2] = load_paddr_hi(11, TEST_CTRL_DEV);
    let image = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                lc0,
                lc1,
                lc2,
                addi(12, 0, 1),
                sw(12, 11, 0), // MMIO Start hart 1 at entry1
                NOP,
                NOP,
                NOP,
                sw(12, 11, 4), // MMIO Stop hart 1
                jal(0, 0),
            ],
        ),
        (entry1, &[addi(20, 0, 55), jal(0, 0)]),
    ]);

    let cfg = base_cfg(2, 4)
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::SecondaryParkedAtReset)
        .with_board(board);
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Dirty Hart 1's GPR and CSR before it is started via guest MMIO.
    {
        let mut guard = machine.inner.installed.lock().unwrap();
        let inst = guard.as_mut().unwrap();
        inst.harts[1].core.state_mut().regs[7] = 0xDEAD;
        inst.harts[1].core.write_csr(0x340, 0xBEEF).unwrap();
    }

    // Step until Hart 0 executes sw(Start) at turn 5 -> Hart 1 transitions to Running at entry1!
    for _ in 0..5 {
        drop(machine.step(false).unwrap());
    }
    {
        let guard = machine.inner.installed.lock().unwrap();
        let inst = guard.as_ref().unwrap();
        assert_eq!(inst.harts[1].lifecycle, HartLifecycle::Running);
        assert_eq!(inst.harts[1].core.state().pc, entry1);
        assert_eq!(
            inst.harts[1].core.state().regs[7],
            0,
            "Start must perform clean architectural GPR reset"
        );
        assert_eq!(
            inst.harts[1].core.read_csr_as_machine(0x340).unwrap(),
            0,
            "Start must perform clean architectural CSR reset"
        );
    }
    // Step Hart 1 executing entry1 (x20 = 55), then step until Hart 0 issues MMIO Stop!
    let t1 = machine.step(false).unwrap();
    assert_eq!(t1.hart_id(), 1);
    drop(t1);
    assert_eq!(machine.inspect_hart(1).unwrap().hart.regs[20], 55);
    for _ in 0..20 {
        let _ = machine.step(false).unwrap();
        let guard = machine.inner.installed.lock().unwrap();
        if guard.as_ref().unwrap().harts[1].lifecycle == HartLifecycle::Parked {
            break;
        }
    }
    {
        let guard = machine.inner.installed.lock().unwrap();
        let inst = guard.as_ref().unwrap();
        assert_eq!(
            inst.harts[1].lifecycle,
            HartLifecycle::Parked,
            "guest MMIO Stop must park hart 1"
        );
    }

    // Latched haltreq before first fetch: reset, latch haltreq on parked Hart 1,
    // start via guest MMIO -> Hart 1 must halt at entry1 WITHOUT executing instruction 0!
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.fresh_reset().unwrap();
    machine.resume().unwrap();
    machine.set_haltreq_at(1, true).unwrap();
    for _ in 0..10 {
        drop(machine.step(false).unwrap());
        if machine
            .inner
            .installed
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .harts[1]
            .lifecycle
            == HartLifecycle::Running
        {
            break;
        }
    }
    let th = machine.step(false).unwrap();
    assert_eq!(th.hart_id(), 1);
    assert!(matches!(
        th.hart().outcome,
        StepOutcome::DebugHalted {
            completed_turn: false,
            ..
        }
    ));
    drop(th);
    let h1 = machine.inspect_hart(1).unwrap();
    assert_eq!(h1.hart.pc, entry1);
    assert_eq!(
        h1.hart.regs[20], 0,
        "latched haltreq must halt before executing instruction 0"
    );

    // Stale-cache removal on guest MMIO Stop -> overwrite code -> Start WITHOUT
    // calling fresh_reset(): prime Hart 1's fast block cache at entry1 returning
    // 0x11, park via Stop, have Hart 0 overwrite entry1 to return 0x99, restart
    // via Start, and prove Hart 1 executes the new code (0x99).
    let fired2 = Arc::new(AtomicU64::new(0));
    let fired2_dev = fired2.clone();
    let board2 =
        BoardDescriptor::custom("m7b-mmio-hc-cache", 32).with_device(BoardDeviceRegistration {
            name: "hart-ctrl",
            base: TEST_CTRL_DEV,
            size: 0x100,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(move || {
                Ok(Box::new(HartCtrlDevice {
                    fired_count: fired2_dev.clone(),
                    start_deadline: None,
                }))
            }),
        });
    let [le0, le1, le2] = load_paddr_hi(13, RAM_BASE);
    let [lpatch0, lpatch1, lpatch2] = load_paddr_hi(14, RAM_BASE);
    let cache_img = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                lc0,
                lc1,
                lc2,
                addi(12, 0, 1),
                sw(12, 11, 0), // Start hart 1 at entry1 (RAM_BASE + 0x40, returns 0x11)
                NOP,
                NOP,
                NOP,
                sw(12, 11, 4),      // Stop hart 1
                jal(0, 0x100 - 36), // jump to RAM_BASE + 0x100 (skip entry1 at 0x40)
            ],
        ),
        (entry1, &[addi(20, 0, 0x11), jal(0, 0)]),
        (RAM_BASE + 0x80, &[addi(20, 0, 0x99)]),
        (
            RAM_BASE + 0x100,
            &[
                le0,
                le1,
                le2,
                addi(13, 13, 0x40), // entry1 = RAM_BASE + 0x40
                lpatch0,
                lpatch1,
                lpatch2,
                addi(14, 14, 0x80), // patch = RAM_BASE + 0x80
                lw(15, 14, 0),      // load replacement `addi x20, x0, 0x99`
                sw(15, 13, 0),      // overwrite entry1
                sw(12, 11, 0),      // Restart hart 1 at entry1 (now 0x99!)
                jal(0, 0),
            ],
        ),
    ]);
    let cfg_cache = base_cfg(2, 4)
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::SecondaryParkedAtReset)
        .with_board(board2);
    let (inst_cache, _, _, _) = run_installed(&cfg_cache, cache_img, 120, true);
    assert_eq!(
        inst_cache.harts[1].core.state().regs[20],
        0x99,
        "guest MMIO Stop -> code patch -> Start without fresh_reset must invalidate stale icache"
    );
}

// ---------------------------------------------------------------------------
// P2-7: Tied mtimecmp WFI wakeup deterministic lowest-hart-ID order
// ---------------------------------------------------------------------------
#[test]
fn tied_mtimecmp_wfi_wakeup_deterministic_lowest_hart_first() {
    let prog = [WFI, addi(20, 0, 1), jal(0, 0)];
    let cfg = base_cfg(2, 64);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&prog)).unwrap();
    machine.resume().unwrap();

    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap();
    machine.write_hart_csr(0, 0x304, 1 << 7).unwrap().unwrap();
    machine.write_hart_csr(1, 0x304, 1 << 7).unwrap().unwrap();
    machine.resume().unwrap();

    drop(machine.step(false).unwrap());
    drop(machine.step(false).unwrap());
    {
        let mut guard = machine.inner.installed.lock().unwrap();
        let inst = guard.as_mut().unwrap();
        let bus = inst.platform.native_bus().unwrap();
        let mut b = bus.lock().unwrap();
        let b50 = 50u64.to_le_bytes();
        for off in [0x4000u64, 0x4008u64] {
            let req = crate::physical::PhysicalRequest::write(
                crate::platform::SYSTEM_BUS_CLINT_BASE + off,
                crate::physical::PhysicalWidth::Doubleword,
                &b50,
            )
            .unwrap();
            crate::physical::NativePhysicalTarget::transact_native(&mut *b, &req).unwrap();
        }
    }
    assert_eq!(machine.settle_wait().unwrap(), WaitSettlement::Jumped);
    let first = machine.step(false).unwrap();
    assert_eq!(
        first.hart_id(),
        0,
        "tied timer wakeup must pick hart 0 first"
    );
}

// ---------------------------------------------------------------------------
// P2-9: Cross-hart PTE update + SFENCE.VMA (and HFENCE.VVMA/GVMA) shootdown
//       & slow-store-after-remote-write matrix
// ---------------------------------------------------------------------------
#[test]
fn cross_hart_pte_update_sfence_vma_tlb_shootdown() {
    // Sv39 identity root PT at 0x8000_8000 (superpage 1 GiB @ 0x8000_0000 for code),
    // plus leaf page table at 0x8000_9000 mapping VA 0x4000_0000 -> PA 0x8001_0000
    // initially, then updated by Hart 0 to PA 0x8001_1000.
    // Hart 1 caches VA 0x4000_0000 -> 0x8001_0000 (reads 0x1111), waits for Hart 0's
    // PTE update, executes SFENCE.VMA, and must read 0x2222!
    let root_pt = 0x8000_8000u64;
    let l1_pt = 0x8000_9000u64;
    let l0_pt = 0x8000_A000u64;
    let page_a = 0x8001_0000u64;
    let page_b = 0x8001_1000u64;
    let flag_addr = 0x8001_2000u64;
    let test_va = 0x4000_0000u64;

    let satp_val = (8u64 << 60) | (root_pt >> 12);
    let pte_code = ((RAM_BASE >> 12) << 10) | 0xCF; // V|R|W|X|A|D
    let pte_l1 = ((l1_pt >> 12) << 10) | 0x01; // V
    let pte_l0 = ((l0_pt >> 12) << 10) | 0x01; // V
    let pte_a = ((page_a >> 12) << 10) | 0xC7; // V|R|W|A|D

    let mut bytes = vec![0u8; 0x1_8000];
    let put_u64 = |buf: &mut [u8], addr: u64, val: u64| {
        let off = (addr - RAM_BASE) as usize;
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    };
    put_u64(&mut bytes, root_pt + 2 * 8, pte_code); // VPN2=2 -> 0x8000_0000..
    put_u64(&mut bytes, root_pt + 8, pte_l1); // VPN2=1 -> 0x4000_0000..
    put_u64(&mut bytes, l1_pt, pte_l0);
    put_u64(&mut bytes, l0_pt, pte_a);
    put_u64(&mut bytes, page_a, 0x1111);
    put_u64(&mut bytes, page_b, 0x2222);

    let [lf0, lf1, lf2] = load_paddr_hi(11, flag_addr);
    let [lp0, lp1, lp2] = load_paddr_hi(12, l0_pt);
    let [lv0, lv1, lv2] = load_paddr_hi(13, test_va);
    let [lb0, lb1, lb2] = load_paddr_hi(14, page_b);
    let code = [
        NOP,            // 0: x10 (a0) is already initialized to mhartid via boot_regs
        lf0,            // 1
        lf1,            // 2
        lf2,            // 3: x11 = flag_addr
        bne(10, 0, 64), // 4: hart 1 -> word 20
        // hart 0 (words 5..19):
        lw(15, 11, 0),      // 5
        addi(16, 0, 1),     // 6
        bne(15, 16, -8),    // 7
        lp0,                // 8
        lp1,                // 9
        lp2,                // 10
        lb0,                // 11
        lb1,                // 12
        lb2,                // 13
        srli(14, 14, 2),    // 14
        addi(14, 14, 0xC7), // 15
        sd(14, 12, 0),      // 16
        addi(16, 0, 2),     // 17
        sw(16, 11, 0),      // 18
        jal(0, 0),          // 19: hart 0 spin
        // hart 1 (words 20..31):
        lv0,              // 20
        lv1,              // 21
        lv2,              // 22
        ld(20, 13, 0),    // 23: x20 = 0x1111
        addi(16, 0, 1),   // 24
        sw(16, 11, 0),    // 25: flag = 1
        lw(15, 11, 0),    // 26
        addi(16, 0, 2),   // 27
        bne(15, 16, -8),  // 28: wait flag == 2
        sfence_vma(0, 0), // 29: TLB shootdown
        ld(21, 13, 0),    // 30: x21 = 0x2222
        jal(0, 0),        // 31
    ];
    for (i, w) in code.iter().enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    let run_shootdown = |use_fast: bool| {
        let mut cfg = base_cfg(2, 16);
        cfg.boot_regs = Some(BootRegs { a0: 0, a1: 0 });
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();
        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        // Configure Hart 1 into S-mode with Sv39 `satp` active.
        inst.harts[1].core.state_mut().privilege = crate::PrivilegeMode::Supervisor;
        inst.harts[1].core.write_csr(0x180, satp_val).unwrap();
        let mut executed = 0u64;
        let mut trace = Vec::new();
        while executed < 300 {
            if use_fast && inst.fast_batch_configured() {
                let before: Vec<u64> = inst.harts.iter().map(|s| s.completed_turns).collect();
                let out = inst.run_fast_batch(300 - executed, TOHOST).unwrap();
                if out.executed > 0 {
                    let hid = inst
                        .harts
                        .iter()
                        .enumerate()
                        .find(|(h, s)| s.completed_turns > before[*h])
                        .unwrap()
                        .0 as u32;
                    trace.extend(std::iter::repeat_n(hid, out.executed as usize));
                    executed += out.executed;
                    continue;
                }
            }
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let turn = inst.turn(lease, false, true, true).unwrap();
            let hid = turn.hart_id();
            drop(turn);
            trace.push(hid);
            executed += 1;
        }
        (inst, trace)
    };
    let (fast, f_trace) = run_shootdown(true);
    let (slow, s_trace) = run_shootdown(false);
    assert_bit_exact_parity(&fast, &slow, "sfence_vma_tlb_shootdown");
    assert_eq!(f_trace, s_trace);
    assert_eq!(fast.harts[1].core.state().regs[20], 0x1111);
    assert_eq!(fast.harts[1].core.state().regs[21], 0x2222);
}

#[test]
fn cross_hart_hfence_tlb_shootdown_and_slow_store_matrix() {
    // 1. Genuine two-stage (VS-stage + G-stage) translation shootdown across 2 harts:
    //    - Warm Hart 1's VS-stage TLB (VA 0x4000_0000 -> GPA page_a -> 0x1111)
    //      and G-stage TLB (VA 0x4000_1000 -> GPA 0x4000_0000 -> HPA page_c -> 0x1111).
    //    - Hart 0 remotely modifies both the VS-stage PTE (to page_b = 0x2222) and
    //      the G-stage PTE (to page_d = 0x2222).
    //    - Hart 1 traps to HS-mode, executes HFENCE.VVMA and HFENCE.GVMA, returns to
    //      VS-mode, and reloads both VAs, proving it observes 0x2222 on both!
    let vs_root = 0x8000_4000u64;
    let vs_l1 = 0x8000_5000u64;
    let vs_l0 = 0x8000_6000u64;
    let page_a = 0x8000_7000u64;
    let page_b = 0x8000_8000u64;
    let g_l1 = 0x8000_9000u64;
    let g_l0 = 0x8000_A000u64;
    let page_c = 0x8000_B000u64;
    let page_d = 0x8000_C000u64;
    let g_root = 0x8001_0000u64; // 16 KiB-aligned Sv39x4 root table
    let flag_addr = 0x8000_2000u64;
    let va_vs = 0x4000_0000u64;
    let va_g = 0x4000_1000u64;
    let gpa_g = 0x4000_0000u64;
    let handler_pc = RAM_BASE + 0x100;

    let vsatp_val = (8u64 << 60) | (vs_root >> 12);
    let hgatp_val = (8u64 << 60) | (g_root >> 12);

    let mut bytes = vec![0u8; 0x1_8000];
    let put_u64 = |buf: &mut [u8], addr: u64, val: u64| {
        let off = (addr - RAM_BASE) as usize;
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    };
    // G-stage: GPA 0x8000_0000.. mapped 1:1 (U=1 required for G-stage leaf!).
    put_u64(&mut bytes, g_root + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xDF);
    put_u64(&mut bytes, g_root + 8, ((g_l1 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, g_l1, ((g_l0 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, g_l0, ((page_c >> 12) << 10) | 0xD7); // V|R|W|U|A|D
                                                              // VS-stage: VA 0x8000_0000.. mapped 1:1.
    put_u64(&mut bytes, vs_root + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xCF);
    put_u64(&mut bytes, vs_root + 8, ((vs_l1 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, vs_l1, ((vs_l0 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, vs_l0, ((page_a >> 12) << 10) | 0xC7); // V|R|W|A|D
    put_u64(&mut bytes, vs_l0 + 8, ((gpa_g >> 12) << 10) | 0xC7); // VA 0x4000_1000 -> GPA 0x4000_0000
    put_u64(&mut bytes, page_a, 0x1111);
    put_u64(&mut bytes, page_b, 0x2222);
    put_u64(&mut bytes, page_c, 0x1111);
    put_u64(&mut bytes, page_d, 0x2222);

    let [lf0, lf1, lf2] = load_paddr_hi(11, flag_addr);
    let [lvp0, lvp1, lvp2] = load_paddr_hi(12, vs_l0);
    let [lgp0, lgp1, lgp2] = load_paddr_hi(13, g_l0);
    let [lb0, lb1, lb2] = load_paddr_hi(14, page_b);
    let [ld0, ld1, ld2] = load_paddr_hi(15, page_d);
    let [lvs0, lvs1, lvs2] = load_paddr_hi(18, va_vs);
    let [lvg0, lvg1, lvg2] = load_paddr_hi(19, va_g);
    let ecall: u32 = 0x0000_0073;
    let sret: u32 = 0x1020_0073;
    let csrrw = |rd: u32, csr: u32, rs1: u32| -> u32 {
        ((csr & 0xFFF) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
    };
    let code_full = [
        NOP,             // 0
        lf0,             // 1
        lf1,             // 2
        lf2,             // 3
        bne(10, 0, 100), // 4: hart 1 -> word 29 (4 + 25 = 29)
        // hart 0 (words 5..28):
        lw(16, 11, 0),      // 5
        addi(17, 0, 1),     // 6
        bne(16, 17, -8),    // 7
        lvp0,               // 8
        lvp1,               // 9
        lvp2,               // 10
        lb0,                // 11
        lb1,                // 12
        lb2,                // 13
        srli(14, 14, 2),    // 14
        addi(14, 14, 0xC7), // 15
        sd(14, 12, 0),      // 16
        lgp0,               // 17
        lgp1,               // 18
        lgp2,               // 19
        ld0,                // 20
        ld1,                // 21
        ld2,                // 22
        srli(15, 15, 2),    // 23
        addi(15, 15, 0xD7), // 24
        sd(15, 13, 0),      // 25
        addi(17, 0, 2),     // 26
        sw(17, 11, 0),      // 27: flag = 2
        jal(0, 0),          // 28: hart 0 spin
        // hart 1 (words 29..43, in VS-mode):
        lvs0,            // 29
        lvs1,            // 30
        lvs2,            // 31: x18 = va_vs (0x4000_0000)
        lvg0,            // 32
        lvg1,            // 33
        lvg2,            // 34: x19 = va_g (0x4000_1000)
        ld(20, 18, 0),   // 35: warm VS TLB -> x20 = 0x1111
        ld(21, 19, 0),   // 36: warm G TLB  -> x21 = 0x1111
        addi(17, 0, 1),  // 37
        sw(17, 11, 0),   // 38: flag = 1
        lw(16, 11, 0),   // 39
        addi(17, 0, 2),  // 40
        bne(16, 17, -8), // 41: wait flag == 2
        ecall,           // 42: trap to HS-mode handler for HFENCE.VVMA + HFENCE.GVMA
        ld(22, 18, 0),   // 43: reload VS VA -> x22 = 0x2222
        ld(23, 19, 0),   // 44: reload G VA  -> x23 = 0x2222
        jal(0, 0),       // 45
    ];
    for (i, w) in code_full.iter().enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    // HS-mode trap handler at handler_pc (0x8000_0100):
    //   hfence.vvma x0, x0
    //   hfence.gvma x0, x0
    //   csrr t0, sepc; addi t0, t0, 4; csrw sepc, t0; sret
    let handler = [
        hfence_vvma(0, 0),
        hfence_gvma(0, 0),
        csrr(5, 0x141),
        addi(5, 5, 4),
        csrrw(0, 0x141, 5),
        sret,
    ];
    let hoff = (handler_pc - RAM_BASE) as usize;
    for (i, w) in handler.iter().enumerate() {
        bytes[hoff + i * 4..hoff + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    let hfence_img = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    let run_hfence = |use_fast: bool| {
        let mut cfg = base_cfg(2, 16).with_hypervisor(true);
        cfg.boot_regs = Some(BootRegs { a0: 0, a1: 0 });
        let machine = Machine::new(cfg);
        machine.install(hfence_img.clone()).unwrap();
        machine.resume().unwrap();
        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        // Put Hart 1 in VS-mode with both `vsatp` and `hgatp` active, HS handler at `handler_pc`.
        inst.harts[1].core.write_csr(0x302, 1 << 10).unwrap(); // medeleg: VS ecall -> HS-mode
        inst.harts[1].core.state_mut().privilege = crate::PrivilegeMode::Supervisor;
        inst.harts[1].core.write_csr(0x105, handler_pc).unwrap(); // stvec
        inst.harts[1].core.write_csr(0x680, hgatp_val).unwrap(); // hgatp
        inst.harts[1].core.write_csr(0x280, vsatp_val).unwrap(); // vsatp
        inst.harts[1].core.state_mut().virtualized = true;
        let mut executed = 0u64;
        let mut trace = Vec::new();
        while executed < 360 {
            if use_fast && inst.fast_batch_configured() {
                let before: Vec<u64> = inst.harts.iter().map(|s| s.completed_turns).collect();
                let out = inst.run_fast_batch(360 - executed, TOHOST).unwrap();
                if out.executed > 0 {
                    let hid = inst
                        .harts
                        .iter()
                        .enumerate()
                        .find(|(h, s)| s.completed_turns > before[*h])
                        .unwrap()
                        .0 as u32;
                    trace.extend(std::iter::repeat_n(hid, out.executed as usize));
                    executed += out.executed;
                    continue;
                }
            }
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let turn = inst.turn(lease, false, true, true).unwrap();
            let hid = turn.hart_id();
            drop(turn);
            trace.push(hid);
            executed += 1;
        }
        (inst, trace)
    };
    let (fast, f_trace) = run_hfence(true);
    let (slow, s_trace) = run_hfence(false);
    assert_bit_exact_parity(&fast, &slow, "hfence_vvma_gvma_two_stage_shootdown");
    assert_eq!(f_trace, s_trace);
    assert_eq!(fast.harts[1].core.state().regs[20], 0x1111, "warm VS load");
    assert_eq!(fast.harts[1].core.state().regs[21], 0x1111, "warm G load");
    assert_eq!(
        fast.harts[1].core.state().regs[22],
        0x2222,
        "post-HFENCE.VVMA VS load must observe updated VS PTE"
    );
    assert_eq!(
        fast.harts[1].core.state().regs[23],
        0x2222,
        "post-HFENCE.GVMA G load must observe updated G PTE"
    );

    // 2. Slow-store-after-remote-write icache coherence test:
    //    - Hart 0 primes its fast block cache at TARGET_PC returning 0x11.
    //    - Hart 1 remotely patches TARGET_PC in RAM to return 0x99.
    //    - Hart 0 executes a slow-path local store (amoadd.d) to an unrelated
    //      address BEFORE calling TARGET_PC again, proving the slow local store's
    //      write_generation bump does NOT mask the pending remote DirtyPageLog
    //      invalidation!
    let target_pc = RAM_BASE + 0x1000;
    let flag_m = DATA_BASE;
    let unrelated = DATA_BASE + 0x40;
    let patch_src = RAM_BASE + 0x100;
    let [lfm0, lfm1, lfm2] = load_paddr_hi(11, flag_m);
    let [lun0, lun1, lun2] = load_paddr_hi(12, DATA_BASE);
    let [ltg0, ltg1, ltg2] = load_paddr_hi(13, target_pc);
    let [lps0, lps1, lps2] = load_paddr_hi(14, RAM_BASE);
    let matrix_img = raw_image_with_words(&[
        (
            RAM_BASE,
            &[
                csrr(10, 0xF14), // 0
                lfm0,            // 1
                lfm1,            // 2
                lfm2,            // 3: x11 = flag_m
                ltg0,            // 4
                ltg1,            // 5
                ltg2,            // 6: x13 = target_pc
                bne(10, 0, 60),  // 7: hart 1 -> word 22 (7 + 15 = 22)
                // hart 0 (words 8..20):
                jalr(1, 13, 0),       // 8: prime icache (x20 = 0x11)
                addi(15, 0, 1),       // 9
                sw(15, 11, 0),        // 10: flag = 1
                lw(16, 11, 0),        // 11
                addi(15, 0, 2),       // 12
                bne(16, 15, -8),      // 13: wait flag == 2
                lun0,                 // 14
                lun1,                 // 15
                lun2,                 // 16
                addi(12, 12, 0x40),   // 17: x12 = unrelated (DATA_BASE + 0x40)
                addi(15, 0, 1),       // 18
                amoadd_d(22, 15, 12), // 19: slow-path local store to unrelated address!
                jalr(1, 13, 0),       // 20: must re-fetch patched target_pc (x20 = 0x99!)
                jal(0, 0),            // 21: hart 0 spin
                // hart 1 (words 22..33):
                lw(16, 11, 0),       // 21
                addi(15, 0, 1),      // 22
                bne(16, 15, -8),     // 23: wait flag == 1
                lps0,                // 24
                lps1,                // 25
                lps2,                // 26
                addi(14, 14, 0x100), // 27: x14 = patch_src (RAM_BASE + 0x100)
                lw(17, 14, 0),       // 28: load `addi x20, x0, 0x99`
                sw(17, 13, 0),       // 29: remotely patch target_pc!
                addi(15, 0, 2),      // 30
                sw(15, 11, 0),       // 31: flag = 2
                jal(0, 0),           // 32
            ],
        ),
        (target_pc, &[addi(20, 0, 0x11), jalr(0, 1, 0)]),
        (patch_src, &[addi(20, 0, 0x99)]),
    ]);
    let cfg_m = base_cfg(2, 8);
    let (fm, ft, fe, _) = run_installed(&cfg_m, matrix_img.clone(), 200, true);
    let (sm, st, se, _) = run_installed(&cfg_m, matrix_img, 200, false);
    assert_full_parity(
        (&fm, &ft, &fe),
        (&sm, &st, &se),
        "slow_store_after_remote_write",
    );
    assert_eq!(
        fm.harts[0].core.state().regs[20],
        0x99,
        "slow local store must not mask remote DirtyPageLog icache invalidation"
    );
    assert_eq!(fm.harts[0].core.state().regs[22], 0);
    let unrelated_val = u64::from_le_bytes(
        fm.platform
            .ram
            .host_read(unrelated - RAM_BASE, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(unrelated_val, 1);
}

struct OneShotTimedEventDevice {
    deadline: Option<u64>,
    event: PlatformEvent,
    periodic: bool,
}

impl MmioDevice for OneShotTimedEventDevice {
    fn name(&self) -> &'static str {
        "one-shot-ev"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {}
    fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }
    fn on_time(
        &mut self,
        now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        ctx.publish_event(self.event.clone());
        self.deadline = if self.periodic {
            Some(now_tick + 5)
        } else {
            None
        };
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

fn board_with_one_shot(name: &'static str, deadline: u64, event: PlatformEvent) -> BoardDescriptor {
    BoardDescriptor::custom(name, 32).with_device(BoardDeviceRegistration {
        name: "one-shot-ev",
        base: TEST_CTRL_DEV,
        size: 0x100,
        dma_policy: DmaPolicy::None,
        irq_bindings: Vec::new(),
        factory: Arc::new(move || {
            Ok(Box::new(OneShotTimedEventDevice {
                deadline: Some(deadline),
                event: event.clone(),
                periodic: false,
            }))
        }),
    })
}

fn board_with_periodic(name: &'static str, deadline: u64, event: PlatformEvent) -> BoardDescriptor {
    BoardDescriptor::custom(name, 32).with_device(BoardDeviceRegistration {
        name: "one-shot-ev",
        base: TEST_CTRL_DEV,
        size: 0x100,
        dma_policy: DmaPolicy::None,
        irq_bindings: Vec::new(),
        factory: Arc::new(move || {
            Ok(Box::new(OneShotTimedEventDevice {
                deadline: Some(deadline),
                event: event.clone(),
                periodic: true,
            }))
        }),
    })
}

#[test]
fn parity_check_catches_mcountinhibit_divergence() {
    let prog = [NOP, jal(0, 0)];
    let mut cfg = base_cfg(2, 8);
    cfg.sscofpmf = Some(true);
    let (mut fast, _, _, _) = run_installed(&cfg, raw_image(&prog), 10, true);
    let (slow, _, _, _) = run_installed(&cfg, raw_image(&prog), 10, false);
    assert_bit_exact_parity(&fast, &slow, "baseline_equal");
    // Mutate mcountinhibit (0x320) on Hart 1 — assert_bit_exact_parity must catch it.
    fast.harts[1].core.write_csr(0x320, 0b101).unwrap();
    assert_eq!(
        fast.harts[1].core.read_csr_as_machine(0x320).unwrap(),
        0b101,
        "mcountinhibit must actually change"
    );
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_bit_exact_parity(&fast, &slow, "mcountinhibit_neg_ctrl");
    }));
    assert!(
        res.is_err(),
        "assert_bit_exact_parity must detect mcountinhibit divergence"
    );
}

#[test]
fn timed_terminal_events_coincident_with_virtual_deadline_deliver_on_stop_turn() {
    let events = [
        ("syscon_poweroff", PlatformEvent::SysconPoweroff(7), true),
        ("syscon_reset", PlatformEvent::SysconReset, true),
        ("htif_exit", PlatformEvent::HtifWrite(15), true),
        ("watchdog_reset", PlatformEvent::WatchdogReset, false),
    ];
    let prog = [WFI, addi(20, 0, 0x55), jal(0, 0)];
    for (label, ev, is_exit) in &events {
        for use_fast in [true, false] {
            let cfg =
                base_cfg(2, 64).with_board(board_with_one_shot("m7b-deadline-tie", 5, ev.clone()));
            let machine = Machine::new(cfg);
            machine.install(raw_image(&prog)).unwrap();
            machine.resume().unwrap();
            machine.set_virtual_deadline(Some(5)).unwrap();

            let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
            // Retire WFI on Hart 0 (tick 0 -> 1) and Hart 1 (tick 1 -> 2).
            for h in 0..2u32 {
                let lease = Lease::hart(&machine.inner.gate).unwrap();
                let t = inst.turn(lease, false, true, true).unwrap();
                assert_eq!(t.hart_id(), h);
                assert!(matches!(
                    t.hart().outcome,
                    StepOutcome::InstructionRetired(_)
                ));
                drop(t);
                assert!(inst.harts[h as usize].core.is_wfi_waiting());
            }
            if use_fast && inst.fast_batch_configured() {
                let out = inst.run_fast_batch(64, TOHOST).unwrap();
                assert_eq!(
                    out.executed, 0,
                    "{label}: fast batch must not run sleeping harts"
                );
            }
            // Non-single-step turn settles WFI to tick 5 (coincident with virtual_deadline=5).
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let stop_turn = inst.turn(lease, false, true, false).unwrap();
            assert_eq!(
                stop_turn.events(),
                std::slice::from_ref(ev),
                "{label} (fast={use_fast}): stopping turn must deliver coincident event"
            );
            assert!(
                matches!(stop_turn.hart().outcome, StepOutcome::Waiting),
                "{label} (fast={use_fast}): stopping turn must be Waiting"
            );
            if *is_exit {
                assert!(
                    !stop_turn.boundary().deadline_stop,
                    "{label} (fast={use_fast}): terminal exit ranks ahead of deadline_stop"
                );
                assert!(
                    !stop_turn.synthetic_terminal_boundary(),
                    "{label} (fast={use_fast}): genuine WFI wait ending in terminal event must keep synthetic_terminal_boundary=false"
                );
            } else {
                assert!(
                    stop_turn.boundary().deadline_stop,
                    "{label} (fast={use_fast}): watchdog reset is not a platform exit"
                );
            }
            drop(stop_turn);
            assert!(
                inst.pending_platform_events.is_empty(),
                "{label} (fast={use_fast}): pending_platform_events must be drained"
            );
            assert_eq!(
                inst.harts[0].core.state().regs[20],
                0,
                "{label} (fast={use_fast}): hart 0 must execute zero subsequent instructions"
            );
            assert_eq!(
                inst.harts[1].core.state().regs[20],
                0,
                "{label} (fast={use_fast}): hart 1 must execute zero subsequent instructions"
            );
            assert_eq!(inst.platform.read_virtual_time().unwrap(), 5);
        }
    }

    // Simultaneous WFI wake settlement (armed mtimecmp at tick 5) + terminal device at tick 5.
    for deadline in [Some(5), None] {
        let board = BoardDescriptor::ruscv_virt().with_device(BoardDeviceRegistration {
            name: "one-shot-ev",
            base: TEST_CTRL_DEV,
            size: 0x100,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(|| {
                Ok(Box::new(OneShotTimedEventDevice {
                    deadline: Some(5),
                    event: PlatformEvent::SysconPoweroff(7),
                    periodic: false,
                }))
            }),
        });
        let cfg = base_cfg(2, 64).with_board(board);
        let machine = Machine::new(cfg);
        machine.install(raw_image(&prog)).unwrap();
        machine.resume().unwrap();
        machine.set_virtual_deadline(deadline).unwrap();

        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        // Arm Hart 0 Sstc stimecmp = 5 (menvcfg.STCE = 1, mie.STIE = 1).
        inst.harts[0].core.write_csr(0x30A, 1 << 63).unwrap();
        inst.harts[0].core.write_csr(0x304, 1 << 5).unwrap();
        inst.harts[0].core.write_csr(0x14D, 5).unwrap();
        for _ in 0..2 {
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let t = inst.turn(lease, false, true, true).unwrap();
            drop(t);
        }
        let lease = Lease::hart(&machine.inner.gate).unwrap();
        let stop_turn = inst.turn(lease, false, true, false).unwrap();
        assert_eq!(stop_turn.events(), &[PlatformEvent::SysconPoweroff(7)]);
        assert!(!stop_turn.boundary().deadline_stop);
        assert!(!stop_turn.synthetic_terminal_boundary());
        drop(stop_turn);
        assert!(inst.pending_platform_events.is_empty());
        assert_eq!(inst.harts[0].core.state().regs[20], 0);
        assert_eq!(inst.harts[1].core.state().regs[20], 0);
    }

    // N=1 coincident virtual_deadline = Some(5) + timed terminal event at tick 5.
    {
        let cfg = base_cfg(1, 64).with_board(board_with_one_shot(
            "m7b-n1-deadline-tie",
            5,
            PlatformEvent::SysconPoweroff(7),
        ));
        let machine = Machine::new(cfg);
        machine.install(raw_image(&prog)).unwrap();
        machine.resume().unwrap();
        machine.set_virtual_deadline(Some(5)).unwrap();

        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        let lease = Lease::hart(&machine.inner.gate).unwrap();
        drop(inst.turn(lease, false, true, true).unwrap());
        let lease = Lease::hart(&machine.inner.gate).unwrap();
        let stop_turn = inst.turn(lease, false, true, false).unwrap();
        assert_eq!(stop_turn.events(), &[PlatformEvent::SysconPoweroff(7)]);
        assert!(!stop_turn.boundary().deadline_stop);
        assert!(!stop_turn.synthetic_terminal_boundary());
        drop(stop_turn);
        assert_eq!(inst.harts[0].core.state().regs[20], 0);
    }

    // Public native runner SMP WFI wait stats parity with N=1:
    // genuine WFI wait ending in terminal event records wfi_wait_turns == 1,
    // while runnable terminal-event boundary records wfi_wait_turns == 0.
    let tmp = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let wfi_stats_path = tmp.join("m7b_smp_wfi_term_stats.json");
    let run_stats_path = tmp.join("m7b_smp_run_term_stats.json");
    let wfi_res = crate::executor::load_and_run_image_with_config_and_stats(
        raw_image(&[WFI, jal(0, 0)]),
        base_cfg(2, 64).with_board(board_with_one_shot(
            "m7b-wfi-stats",
            5,
            PlatformEvent::SysconPoweroff(0),
        )),
        Some(100),
        None,
        None,
        false,
        None,
        None,
        Some(wfi_stats_path.clone()),
    )
    .unwrap();
    assert_eq!(wfi_res.exit_code, 0, "error={:?}", wfi_res.error);
    let wfi_stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&wfi_stats_path).unwrap()).unwrap();
    assert_eq!(
        wfi_stats["execution"]["wfi_wait_turns"].as_u64(),
        Some(1),
        "genuine SMP WFI wait ending in terminal event must record wfi_wait_turns == 1: {}",
        wfi_stats["execution"]
    );

    let run_res = crate::executor::load_and_run_image_with_config_and_stats(
        raw_image(&[NOP, NOP, NOP, NOP, NOP, NOP, jal(0, 0)]),
        base_cfg(2, 64).with_board(board_with_one_shot(
            "m7b-run-stats",
            5,
            PlatformEvent::SysconPoweroff(0),
        )),
        Some(100),
        None,
        None,
        false,
        None,
        None,
        Some(run_stats_path.clone()),
    )
    .unwrap();
    assert_eq!(run_res.exit_code, 0, "error={:?}", run_res.error);
    let run_stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&run_stats_path).unwrap()).unwrap();
    assert_eq!(
        run_stats["execution"]["wfi_wait_turns"].as_u64(),
        Some(0),
        "synthetic runnable terminal-event boundary must NOT record wfi_wait_turns: {}",
        run_stats["execution"]
    );
}

#[test]
fn non_terminal_htif_console_event_at_quiescence_and_runnable_slice() {
    let console_ev = PlatformEvent::HtifWrite(0x0101_0000_0000_0041);
    assert!(!console_ev.is_terminal_or_reset());
    assert!(PlatformEvent::HtifWrite(15).is_terminal_or_reset());

    // 1. Both harts in WFI -> NoProgress boundary delivers the console event
    //    and leaves pending_platform_events empty (both fast and slow modes).
    for use_fast in [true, false] {
        let cfg = base_cfg(2, 64).with_board(board_with_one_shot(
            "m7b-htif-console-wfi",
            5,
            console_ev.clone(),
        ));
        let machine = Machine::new(cfg);
        machine.install(raw_image(&[WFI, jal(0, 0)])).unwrap();
        machine.resume().unwrap();
        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        for _ in 0..2 {
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            drop(inst.turn(lease, false, true, true).unwrap());
        }
        if use_fast && inst.fast_batch_configured() {
            assert_eq!(inst.run_fast_batch(64, TOHOST).unwrap().executed, 0);
        }
        let lease = Lease::hart(&machine.inner.gate).unwrap();
        let stop_turn = inst.turn(lease, false, true, false).unwrap();
        assert!(stop_turn.boundary().no_progress);
        assert_eq!(
            stop_turn.events(),
            std::slice::from_ref(&console_ev),
            "fast={use_fast}: NoProgress boundary must deliver non-terminal HTIF console event"
        );
        drop(stop_turn);
        assert!(inst.pending_platform_events.is_empty());
    }

    // 2. Hart 0 runnable with smp_slice_turns = 64 -> console event is delivered
    //    at tick 5 WITHOUT yielding the slice or resetting slice_turns_completed.
    for use_fast in [true, false] {
        let cfg = base_cfg(2, 64).with_board(board_with_one_shot(
            "m7b-htif-console-slice",
            5,
            console_ev.clone(),
        ));
        let machine = Machine::new(cfg);
        machine
            .install(raw_image(&[addi(5, 5, 1), jal(0, -4)]))
            .unwrap();
        machine.resume().unwrap();
        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        let mut delivered = false;
        let mut total_turns = 0u64;
        while total_turns < 10 {
            if use_fast && inst.fast_batch_configured() {
                let out = inst.run_fast_batch(10 - total_turns, TOHOST).unwrap();
                if out.executed > 0 {
                    total_turns += out.executed;
                    continue;
                }
            }
            let lease = Lease::hart(&machine.inner.gate).unwrap();
            let turn = inst.turn(lease, false, true, false).unwrap();
            assert_eq!(
                turn.hart_id(),
                0,
                "fast={use_fast}: non-terminal HTIF event must NOT yield hart 0's 64-turn slice"
            );
            total_turns += 1;
            if !turn.events().is_empty() {
                assert_eq!(turn.events(), std::slice::from_ref(&console_ev));
                assert_eq!(
                    inst.active_hart_cursor, 0,
                    "fast={use_fast}: cursor must remain on hart 0"
                );
                assert_eq!(
                    inst.slice_turns_completed, total_turns,
                    "fast={use_fast}: slice_turns_completed must not reset"
                );
                delivered = true;
            }
            drop(turn);
        }
        assert!(
            delivered,
            "fast={use_fast}: console event must be delivered"
        );
        assert_eq!(inst.active_hart_cursor, 0);
        assert_eq!(inst.slice_turns_completed, 10);
    }
}

#[test]
fn watchdog_reset_preserves_asserted_dm_haltreq_running_and_parked() {
    // 1. Halt Hart 0, leave Hart 1 runnable, fire one-shot watchdog at tick 5 ->
    //    Hart 0 must halt at RAM_BASE (0x8000_0000) without retiring instruction 0!
    {
        let cfg = base_cfg(2, 64).with_board(board_with_one_shot(
            "m7b-wdt-halt-running",
            5,
            PlatformEvent::WatchdogReset,
        ));
        let machine = Machine::new(cfg);
        machine
            .install(raw_image(&[addi(20, 0, 0x77), jal(0, 0)]))
            .unwrap();
        machine.resume().unwrap();
        machine.set_haltreq_at(0, true).unwrap();

        let th0 = machine.step(false).unwrap();
        assert_eq!(th0.hart_id(), 0);
        assert!(matches!(
            th0.hart().outcome,
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            }
        ));
        drop(th0);

        let mut saw_watchdog = false;
        let mut watchdog_halted_h0 = false;
        for _ in 0..8 {
            let t = machine.step(false).unwrap();
            if t.events().contains(&PlatformEvent::WatchdogReset) {
                saw_watchdog = true;
                watchdog_halted_h0 = t.hart_id() == 0
                    && matches!(
                        t.hart().outcome,
                        StepOutcome::DebugHalted {
                            completed_turn: false,
                            ..
                        }
                    );
                drop(t);
                break;
            }
        }
        assert!(saw_watchdog, "watchdog must fire at tick 5");
        assert!(
            watchdog_halted_h0,
            "watchdog reset must preserve Hart 0 DM haltreq and halt before fetch on the reset turn"
        );
        let h0 = machine.inspect_hart(0).unwrap();
        assert_eq!(h0.hart.pc, RAM_BASE);
        assert_eq!(h0.hart.regs[20], 0);
    }

    // 2. SecondaryParkedAtReset: assert Hart 1's haltreq while parked, fire
    //    watchdog at tick 5, then issue guest MMIO HartControl::Start(1) ->
    //    Hart 1 must halt at entry1 without retiring instruction 0!
    {
        let fired = Arc::new(AtomicU64::new(0));
        let fired_dev = fired.clone();
        let entry1 = RAM_BASE + 0x40;
        let [lc0, lc1, lc2] = load_paddr_hi(11, TEST_CTRL_DEV);
        let board = BoardDescriptor::custom("m7b-wdt-halt-parked", 32)
            .with_device(BoardDeviceRegistration {
                name: "wdt",
                base: TEST_CTRL_DEV + 0x1000,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(|| {
                    Ok(Box::new(OneShotTimedEventDevice {
                        deadline: Some(5),
                        event: PlatformEvent::WatchdogReset,
                        periodic: false,
                    }))
                }),
            })
            .with_device(BoardDeviceRegistration {
                name: "hart-ctrl",
                base: TEST_CTRL_DEV,
                size: 0x100,
                dma_policy: DmaPolicy::None,
                irq_bindings: Vec::new(),
                factory: Arc::new(move || {
                    Ok(Box::new(HartCtrlDevice {
                        fired_count: fired_dev.clone(),
                        start_deadline: None,
                    }))
                }),
            });
        let img = raw_image_with_words(&[
            (
                RAM_BASE,
                &[
                    NOP,
                    NOP,
                    NOP,
                    NOP,
                    NOP,
                    NOP,
                    lc0,
                    lc1,
                    lc2,
                    addi(12, 0, 1),
                    sw(12, 11, 0), // MMIO Start hart 1 at entry1
                    jal(0, 0),
                ],
            ),
            (entry1, &[addi(20, 0, 0x55), jal(0, 0)]),
        ]);
        let cfg = base_cfg(2, 4)
            .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::SecondaryParkedAtReset)
            .with_board(board);
        let machine = Machine::new(cfg);
        machine.install(img).unwrap();
        machine.resume().unwrap();
        // Assert haltreq on parked Hart 1 BEFORE watchdog fires.
        machine.set_haltreq_at(1, true).unwrap();

        let mut saw_watchdog = false;
        let mut started_hart1 = false;
        for _ in 0..30 {
            let t = machine.step(false).unwrap();
            if t.events().contains(&PlatformEvent::WatchdogReset) {
                saw_watchdog = true;
            }
            if t.events().iter().any(|e| {
                matches!(
                    e,
                    PlatformEvent::HartControl(HartControlAction::Start { hart_id: 1, .. })
                )
            }) {
                started_hart1 = true;
                drop(t);
                break;
            }
        }
        assert!(saw_watchdog, "watchdog must fire at tick 5");
        assert!(started_hart1, "guest MMIO must issue HartControl::Start(1)");

        let th1 = machine.step(false).unwrap();
        assert_eq!(th1.hart_id(), 1);
        assert!(
            matches!(
                th1.hart().outcome,
                StepOutcome::DebugHalted {
                    completed_turn: false,
                    ..
                }
            ),
            "parked hart with haltreq asserted before watchdog must halt before fetch on Start: {:?}",
            th1.hart().outcome
        );
        drop(th1);
        let h1 = machine.inspect_hart(1).unwrap();
        assert_eq!(h1.hart.pc, entry1);
        assert_eq!(h1.hart.regs[20], 0);
    }
}

#[test]
fn settle_wait_mixed_debug_halted_and_wfi_returns_debug_halted() {
    // 1. Mixed DebugHalted (hart 0) + WfiWaiting (hart 1) with next_event_tick == None.
    {
        let cfg = base_cfg(2, 64);
        let machine = Machine::new(cfg);
        machine.install(raw_image(&[WFI, jal(0, 0)])).unwrap();
        machine.resume().unwrap();
        machine.set_haltreq_at(0, true).unwrap();
        let t0 = machine.step(false).unwrap();
        assert_eq!(t0.hart_id(), 0);
        assert!(matches!(t0.hart().outcome, StepOutcome::DebugHalted { .. }));
        drop(t0);
        let t1 = machine.step(false).unwrap();
        assert_eq!(t1.hart_id(), 1);
        assert!(matches!(
            t1.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        drop(t1);
        assert_eq!(
            machine.settle_wait().unwrap(),
            WaitSettlement::DebugHalted,
            "mixed DebugHalted + WfiWaiting with no wake event must return DebugHalted"
        );
    }

    // 2. Mixed DebugHalted (hart 0) + WfiWaiting (hart 1) with masked periodic
    //    device exhausting zero-wake budget.
    {
        let cfg = base_cfg(2, 64).with_board(board_with_periodic(
            "m7b-mixed-dbg-periodic",
            5,
            PlatformEvent::UartTransmit(b'x'),
        ));
        let machine = Machine::new(cfg);
        machine.install(raw_image(&[WFI, jal(0, 0)])).unwrap();
        machine.resume().unwrap();
        machine.set_haltreq_at(0, true).unwrap();
        drop(machine.step(false).unwrap());
        drop(machine.step(false).unwrap());
        assert_eq!(
            machine.settle_wait().unwrap(),
            WaitSettlement::DebugHalted,
            "mixed DebugHalted + WfiWaiting exhausting zero-wake budget must return DebugHalted"
        );
    }
}

struct MultiTimedEventDevice {
    deadline: Option<u64>,
    events: Vec<PlatformEvent>,
}

impl MmioDevice for MultiTimedEventDevice {
    fn name(&self) -> &'static str {
        "multi-ev"
    }
    fn size(&self) -> u64 {
        0x100
    }
    fn reset(&mut self, _kind: ResetKind) {}
    fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }
    fn on_time(
        &mut self,
        _now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), crate::physical::PhysicalBackendError> {
        for ev in &self.events {
            ctx.publish_event(ev.clone());
        }
        self.deadline = None;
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
fn platform_events_survive_debug_halt_continue_in_turn_smp() {
    let htif_console = PlatformEvent::HtifWrite(0x0101_0000_0000_0041);
    let watchdog = PlatformEvent::WatchdogReset;
    let prog = [NOP; 16];
    let make_owned = |name: &'static str, events: Vec<PlatformEvent>| {
        let board = BoardDescriptor::custom(name, 32).with_device(BoardDeviceRegistration {
            name: "multi-ev",
            base: TEST_CTRL_DEV,
            size: 0x100,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(move || {
                Ok(Box::new(MultiTimedEventDevice {
                    deadline: Some(5),
                    events: events.clone(),
                }))
            }),
        });
        let mut cfg = base_cfg(2, 64).with_board(board);
        cfg.ram_size_override = Some(RAM_SIZE);
        OwnedMachine::new(cfg, raw_image(&prog)).unwrap()
    };
    let prime_to_tick_5_and_halt_h0 = |owned: &mut OwnedMachine| {
        for _ in 0..5 {
            let t = owned.step_request(false, true, false).unwrap();
            assert_eq!(t.hart_id(), 0);
            assert!(matches!(
                t.hart().outcome,
                StepOutcome::InstructionRetired(_)
            ));
            drop(t);
        }
        assert_eq!(owned.platform_mtime().unwrap(), 5);
        // Activate DM and assert haltreq on Hart 0 via DMI.
        owned.dmi_write(0x10, 0x0000_0001).unwrap();
        owned.dmi_write(0x10, 0x8000_0001).unwrap();
    };

    // 1. Non-terminal timed HtifWrite coincident with Hart 0 haltreq must survive
    //    `continue` onto Hart 1's subsequent execution within the same `turn_smp()`.
    {
        let mut owned = make_owned("m7b-p1-1-htif", vec![htif_console.clone()]);
        prime_to_tick_5_and_halt_h0(&mut owned);
        let turn = owned.step_request(false, false, false).unwrap();
        assert_eq!(
            turn.events(),
            std::slice::from_ref(&htif_console),
            "HtifWrite admitted alongside Hart 0 DebugHalted must not be dropped across continue"
        );
        assert_eq!(turn.hart_id(), 1);
        assert!(matches!(
            turn.hart().outcome,
            StepOutcome::InstructionRetired(_)
        ));
        drop(turn);
        assert!(owned.test_domain().pending_platform_events.is_empty());
        assert!(owned.test_domain().harts[0].core.in_debug_mode());
        assert!(owned.test_domain().harts[0].dm_haltreq);
    }

    // 2. WatchdogReset coincident with Hart 0 haltreq must deliver [WatchdogReset]
    //    and keep Hart 0 halted with its surviving dm_haltreq (without running Hart 1).
    {
        let mut owned = make_owned("m7b-p1-1-wdt", vec![watchdog.clone()]);
        prime_to_tick_5_and_halt_h0(&mut owned);
        let turn = owned.step_request(false, false, false).unwrap();
        assert_eq!(
            turn.events(),
            std::slice::from_ref(&watchdog),
            "WatchdogReset admitted alongside Hart 0 DebugHalted must be delivered"
        );
        assert_eq!(turn.hart_id(), 0);
        assert!(matches!(
            turn.hart().outcome,
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            }
        ));
        drop(turn);
        assert!(owned.test_domain().pending_platform_events.is_empty());
        assert!(owned.test_domain().harts[0].core.in_debug_mode());
        assert!(owned.test_domain().harts[0].dm_haltreq);
        assert_eq!(owned.test_domain().harts[1].core.state().pc, RAM_BASE);
    }

    // 3. Combined HtifWrite + WatchdogReset coincident with Hart 0 haltreq must
    //    deliver BOTH events on the returned MachineTurn with pending_platform_events empty.
    {
        let mut owned = make_owned(
            "m7b-p1-1-both",
            vec![htif_console.clone(), watchdog.clone()],
        );
        prime_to_tick_5_and_halt_h0(&mut owned);
        let turn = owned.step_request(false, false, false).unwrap();
        assert_eq!(
            turn.events(),
            &[htif_console, watchdog],
            "both HtifWrite and WatchdogReset must be delivered on the returned MachineTurn"
        );
        assert_eq!(turn.hart_id(), 0);
        assert!(matches!(
            turn.hart().outcome,
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            }
        ));
        drop(turn);
        assert!(owned.test_domain().pending_platform_events.is_empty());
        assert!(owned.test_domain().harts[0].core.in_debug_mode());
        assert!(owned.test_domain().harts[0].dm_haltreq);
    }
}

#[test]
fn single_hart_settle_wait_returns_debug_halted_and_runnable_not_waiting() {
    let cfg = base_cfg(1, 1);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&[NOP, jal(0, 0)])).unwrap();
    machine.resume().unwrap();
    assert_eq!(
        machine.settle_wait().unwrap(),
        WaitSettlement::NotWaiting,
        "runnable single hart must report NotWaiting"
    );

    machine.set_haltreq(true).unwrap();
    let t = machine.step(false).unwrap();
    assert!(matches!(
        t.hart().outcome,
        StepOutcome::DebugHalted {
            completed_turn: false,
            ..
        }
    ));
    drop(t);
    assert_eq!(
        machine.settle_wait().unwrap(),
        WaitSettlement::DebugHalted,
        "debug-halted single hart must report DebugHalted"
    );
}

fn assert_smp_hfence_invalidates_tlb_without_write_gen_bump(label: &str, fence_insn: u32) {
    let vs_root = 0x8000_4000u64;
    let vs_l1 = 0x8000_5000u64;
    let vs_l0 = 0x8000_6000u64;
    let page_data = 0x8000_7000u64;
    let g_root = 0x8001_0000u64; // 16 KiB-aligned Sv39x4 root table
    let va_code = 0x8000_0200u64;
    let va_data = 0x4000_0000u64;
    let hs_nop_pc = RAM_BASE + 0x0400;
    let hs_fence_pc = RAM_BASE + 0x0500;
    let stop_pc = RAM_BASE + 0x0600;
    let ebreak: u32 = 0x0010_0073;

    let vsatp_val = (8u64 << 60) | (5u64 << 44) | (vs_root >> 12);
    let hgatp_val = (8u64 << 60) | (g_root >> 12);

    let mut bytes = vec![0u8; 0x1_8000];
    let put_u64 = |buf: &mut [u8], addr: u64, val: u64| {
        let off = (addr - RAM_BASE) as usize;
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    };
    let put_words = |buf: &mut [u8], addr: u64, words: &[u32]| {
        let off = (addr - RAM_BASE) as usize;
        for (i, w) in words.iter().enumerate() {
            buf[off + i * 4..off + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
    };

    // G-stage: GPA 0x8000_0000.. mapped 1:1 (2 MiB leaf, U=1).
    put_u64(&mut bytes, g_root + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xDF);
    // VS-stage: VA 0x8000_0000.. mapped 1:1 (2 MiB leaf), VA 0x4000_0000 -> page_data (4 KiB leaf).
    put_u64(&mut bytes, vs_root + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xCF);
    put_u64(&mut bytes, vs_root + 8, ((vs_l1 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, vs_l1, ((vs_l0 >> 12) << 10) | 0x01);
    put_u64(&mut bytes, vs_l0, ((page_data >> 12) << 10) | 0xC7);
    put_u64(&mut bytes, page_data, 0x1111_AAAA_0000_0001);

    // Hart 0 spins forever with zero RAM writes; Hart 1 jumps directly to va_code via setup.
    put_words(&mut bytes, RAM_BASE, &[jal(0, 0)]);
    // V=1 guest loop: 8 loads of va_data, then ebreak to stop_pc.
    put_words(
        &mut bytes,
        va_code,
        &[
            ld(20, 18, 0),
            addi(13, 13, 1),
            addi(14, 0, 8),
            bne(13, 14, -12),
            ebreak,
        ],
    );
    put_words(&mut bytes, hs_nop_pc, &[NOP, ebreak]);
    put_words(&mut bytes, hs_fence_pc, &[fence_insn, ebreak]);
    put_words(&mut bytes, stop_pc, &[jal(0, 0)]);

    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap());

    let run_phase =
        |inst: &mut Installed, gate: &Arc<Mutex<Admission>>, use_fast: bool, pc_stop: u64| {
            let mut steps = 0u64;
            while inst.harts[1].core.state().pc != pc_stop && steps < 200 {
                if use_fast && inst.active_hart_cursor == 1 && inst.fast_batch_configured() {
                    let out = inst.run_fast_batch(64, TOHOST).unwrap();
                    if out.executed > 0 {
                        steps += out.executed;
                        continue;
                    }
                }
                let lease = Lease::hart(gate).unwrap();
                let turn = inst.turn(lease, false, true, true).unwrap();
                drop(turn);
                steps += 1;
            }
            assert_eq!(
                inst.harts[1].core.state().pc,
                pc_stop,
                "{label} (fast={use_fast}): Hart 1 did not reach stop_pc within budget"
            );
        };
    let setup_machine = |use_fast: bool| {
        let mut cfg = base_cfg(2, 16).with_hypervisor(true);
        cfg.boot_regs = Some(BootRegs { a0: 0, a1: 0 });
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();
        machine.resume().unwrap();
        let mut inst = machine.inner.installed.lock().unwrap().take().unwrap();
        let write_gen = inst
            .platform
            .native_ram()
            .unwrap()
            .lock()
            .unwrap()
            .write_generation_counter();
        inst.harts[1].core.enable_fast_stats();
        inst.harts[1]
            .core
            .write_csr(crate::csr::machine::MTVEC, stop_pc)
            .unwrap();
        inst.harts[1].core.write_csr(0x680, hgatp_val).unwrap();
        inst.harts[1].core.write_csr(0x280, vsatp_val).unwrap();
        inst.harts[1].core.state_mut().privilege = crate::PrivilegeMode::Supervisor;
        inst.harts[1]
            .core
            .state_mut()
            .csr
            .set_privilege(crate::PrivilegeMode::Supervisor);
        inst.harts[1].core.state_mut().virtualized = true;
        inst.harts[1].core.state_mut().csr.set_virtualized(true);
        inst.harts[1].core.state_mut().regs[18] = va_data;
        inst.harts[1].core.state_mut().regs[13] = 0;
        inst.harts[1].core.state_mut().pc = va_code;
        inst.active_hart_cursor = 1;
        inst.slice_turns_completed = 0;
        if !use_fast {
            let _ = inst.harts[1].core.state();
        }
        (machine, inst, write_gen)
    };
    let reenter_v1 = |inst: &mut Installed| {
        // Re-enter V=1 without rewriting vsatp/hgatp so only the target fence
        // instruction itself can invalidate the resident SoftwareTlb entry.
        inst.harts[1].core.state_mut().privilege = crate::PrivilegeMode::Supervisor;
        inst.harts[1]
            .core
            .state_mut()
            .csr
            .set_privilege(crate::PrivilegeMode::Supervisor);
        inst.harts[1].core.state_mut().virtualized = true;
        inst.harts[1].core.state_mut().csr.set_virtualized(true);
        inst.harts[1].core.state_mut().regs[18] = va_data;
        inst.harts[1].core.state_mut().regs[20] = 0;
        inst.harts[1].core.state_mut().regs[13] = 0;
        inst.harts[1].core.state_mut().pc = va_code;
        inst.active_hart_cursor = 1;
        inst.slice_turns_completed = 0;
    };
    let enter_hs = |inst: &mut Installed, pc: u64| {
        inst.harts[1].core.state_mut().privilege = crate::PrivilegeMode::Supervisor;
        inst.harts[1]
            .core
            .state_mut()
            .csr
            .set_privilege(crate::PrivilegeMode::Supervisor);
        inst.harts[1].core.state_mut().virtualized = false;
        inst.harts[1].core.state_mut().csr.set_virtualized(false);
        inst.harts[1].core.state_mut().pc = pc;
        inst.active_hart_cursor = 1;
        inst.slice_turns_completed = 0;
    };

    let (fm, mut fast, f_gen) = setup_machine(true);
    let (sm, mut slow, s_gen) = setup_machine(false);
    let f_gen0 = f_gen.load(Ordering::Acquire);
    let s_gen0 = s_gen.load(Ordering::Acquire);

    // Phase 1: Warm V=1 SoftwareTlb entries with zero RAM writes.
    run_phase(&mut fast, &fm.inner.gate, true, stop_pc);
    run_phase(&mut slow, &sm.inner.gate, false, stop_pc);
    assert_bit_exact_parity(&fast, &slow, &format!("{label}_warm"));
    assert_eq!(fast.harts[1].core.state().regs[20], 0x1111_AAAA_0000_0001);
    assert_eq!(f_gen.load(Ordering::Acquire), f_gen0);
    assert_eq!(s_gen.load(Ordering::Acquire), s_gen0);
    fast.harts[1].core.sync_tlb_stats_into_fast_stats();
    slow.harts[1].core.sync_tlb_stats_into_fast_stats();
    let f_warm = fast.harts[1].core.fast_stats_mut().unwrap().clone();
    let s_warm = slow.harts[1].core.fast_stats_mut().unwrap().clone();
    assert!(
        f_warm.tlb.software_tlb_admissions > 0,
        "{label}: fast warm phase must admit SoftwareTlb entries"
    );
    assert!(
        s_warm.tlb.software_tlb_admissions > 0,
        "{label}: slow warm phase must admit SoftwareTlb entries"
    );

    // Phase 2: No-fence control in HS-mode (NOP; ebreak), then re-enter V=1.
    enter_hs(&mut fast, hs_nop_pc);
    enter_hs(&mut slow, hs_nop_pc);
    run_phase(&mut fast, &fm.inner.gate, true, stop_pc);
    run_phase(&mut slow, &sm.inner.gate, false, stop_pc);
    reenter_v1(&mut fast);
    reenter_v1(&mut slow);
    run_phase(&mut fast, &fm.inner.gate, true, stop_pc);
    run_phase(&mut slow, &sm.inner.gate, false, stop_pc);
    assert_bit_exact_parity(&fast, &slow, &format!("{label}_nop_control"));
    assert_eq!(f_gen.load(Ordering::Acquire), f_gen0);
    assert_eq!(s_gen.load(Ordering::Acquire), s_gen0);
    fast.harts[1].core.sync_tlb_stats_into_fast_stats();
    slow.harts[1].core.sync_tlb_stats_into_fast_stats();
    let f_ctrl = fast.harts[1].core.fast_stats_mut().unwrap().clone();
    let s_ctrl = slow.harts[1].core.fast_stats_mut().unwrap().clone();
    assert_eq!(
        f_ctrl.tlb.software_tlb_misses,
        f_warm.tlb.software_tlb_misses
    );
    assert_eq!(
        f_ctrl.tlb.software_tlb_invalidations,
        f_warm.tlb.software_tlb_invalidations
    );
    assert!(f_ctrl.tlb.software_tlb_hits > f_warm.tlb.software_tlb_hits);
    assert_eq!(
        s_ctrl.tlb.software_tlb_misses,
        s_warm.tlb.software_tlb_misses
    );
    assert_eq!(
        s_ctrl.tlb.software_tlb_invalidations,
        s_warm.tlb.software_tlb_invalidations
    );
    assert!(s_ctrl.tlb.software_tlb_hits > s_warm.tlb.software_tlb_hits);

    // Phase 3: Live fence in HS-mode (fence_insn; ebreak), then re-enter V=1.
    enter_hs(&mut fast, hs_fence_pc);
    enter_hs(&mut slow, hs_fence_pc);
    run_phase(&mut fast, &fm.inner.gate, true, stop_pc);
    run_phase(&mut slow, &sm.inner.gate, false, stop_pc);
    reenter_v1(&mut fast);
    reenter_v1(&mut slow);
    run_phase(&mut fast, &fm.inner.gate, true, stop_pc);
    run_phase(&mut slow, &sm.inner.gate, false, stop_pc);
    assert_bit_exact_parity(&fast, &slow, &format!("{label}_post_fence"));
    assert_eq!(fast.harts[1].core.state().regs[20], 0x1111_AAAA_0000_0001);
    assert_eq!(f_gen.load(Ordering::Acquire), f_gen0);
    assert_eq!(s_gen.load(Ordering::Acquire), s_gen0);
    let f_post = fast.harts[1].core.take_fast_stats().unwrap();
    let s_post = slow.harts[1].core.take_fast_stats().unwrap();
    assert!(
        f_post.tlb.software_tlb_invalidations > f_ctrl.tlb.software_tlb_invalidations,
        "{label}: fast fence must invalidate SoftwareTlb with write_generation unchanged"
    );
    assert!(
        f_post.tlb.software_tlb_misses > f_ctrl.tlb.software_tlb_misses,
        "{label}: fast post-fence guest access must miss SoftwareTlb"
    );
    assert!(
        s_post.tlb.software_tlb_invalidations > s_ctrl.tlb.software_tlb_invalidations,
        "{label}: slow fence must invalidate SoftwareTlb with write_generation unchanged"
    );
    assert!(
        s_post.tlb.software_tlb_misses > s_ctrl.tlb.software_tlb_misses,
        "{label}: slow post-fence guest access must miss SoftwareTlb"
    );
}

#[test]
fn hfence_vvma_invalidates_vs_tlb_without_write_gen_bump() {
    assert_smp_hfence_invalidates_tlb_without_write_gen_bump("hfence_vvma", hfence_vvma(0, 0));
}

#[test]
fn hfence_gvma_invalidates_g_tlb_without_write_gen_bump() {
    assert_smp_hfence_invalidates_tlb_without_write_gen_bump("hfence_gvma", hfence_gvma(0, 0));
}
