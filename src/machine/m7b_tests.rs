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

const PARITY_CSRS: &[u16] = &[
    // M-mode
    0x300, 0x301, 0x302, 0x303, 0x304, 0x305, 0x306, 0x30A, 0x310, 0x340, 0x341, 0x342, 0x343,
    0x344, 0xB00, 0xB02, 0xF11, 0xF12, 0xF13, 0xF14, // S-mode
    0x100, 0x104, 0x105, 0x106, 0x10A, 0x140, 0x141, 0x142, 0x143, 0x144, 0x14D, 0x180,
    // H-mode
    0x600, 0x602, 0x603, 0x604, 0x605, 0x606, 0x60A, 0x643, 0x644, 0x645, 0x64A, 0x680,
    // VS-mode
    0x200, 0x204, 0x205, 0x240, 0x241, 0x242, 0x243, 0x244, 0x24D, 0x280,
];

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
        for &addr in PARITY_CSRS {
            let fv = fast.harts[h].core.read_csr_as_machine(addr);
            let sv = slow.harts[h].core.read_csr_as_machine(addr);
            assert_eq!(
                fv.is_ok(),
                sv.is_ok(),
                "{label}: hart {h} csr {addr:#x} presence mismatch"
            );
            if let (Ok(fval), Ok(sval)) = (fv, sv) {
                assert_eq!(fval, sval, "{label}: hart {h} csr {addr:#x}");
            }
        }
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
    // 1. Verify HFENCE.VVMA / HFENCE.GVMA execute cleanly with H-extension enabled
    //    and maintain fast-vs-single-step parity with zero stale state.
    let prog = [
        addi(5, 5, 1),
        hfence_vvma(0, 0),
        addi(6, 6, 1),
        hfence_gvma(0, 0),
        jal(0, 0),
    ];
    let cfg = base_cfg(2, 16).with_hypervisor(true);
    let (fast, f_trace, f_events, _) = run_installed(&cfg, raw_image(&prog), 40, true);
    let (slow, s_trace, s_events, _) = run_installed(&cfg, raw_image(&prog), 40, false);
    assert_full_parity(
        (&fast, &f_trace, &f_events),
        (&slow, &s_trace, &s_events),
        "hfence_vvma_gvma_parity",
    );

    // 2. Slow-store-after-remote-write matrix: Hart 1 writes DATA_BASE via fast store,
    //    then Hart 0 executes an AMO (slow store) on DATA_BASE and reads back the
    //    updated value while preserving bit-exact fast-vs-single-step parity.
    let [la0, la1, la2] = load_paddr_hi(11, DATA_BASE);
    let matrix = [
        csrr(10, 0xF14),
        la0,
        la1,
        la2,
        bne(10, 0, 28), // hart 1 -> word 11 (4 + 7 = 11)
        // hart 0: wait until DATA_BASE != 0, then amoadd.d(+1) (slow store!)
        ld(12, 11, 0),
        bne(12, 0, 8),
        jal(0, -8),
        addi(13, 0, 1),
        amoadd_d(20, 13, 11), // x20 = old (100), memory = 101
        jal(0, 0),
        // hart 1: write 100
        addi(14, 0, 100),
        sd(14, 11, 0),
        jal(0, 0),
    ];
    let cfg_m = base_cfg(2, 8);
    let (fm, ft, fe, _) = run_installed(&cfg_m, raw_image(&matrix), 120, true);
    let (sm, st, se, _) = run_installed(&cfg_m, raw_image(&matrix), 120, false);
    assert_full_parity(
        (&fm, &ft, &fe),
        (&sm, &st, &se),
        "slow_store_after_remote_write",
    );
    assert_eq!(fm.harts[0].core.state().regs[20], 100);
    let final_val = u64::from_le_bytes(
        fm.platform
            .ram
            .host_read(DATA_BASE - RAM_BASE, 8)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(final_val, 101);
}
