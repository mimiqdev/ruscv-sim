//! Milestone 10-B part 1 public ELF-path proofs (ADR-0008 §10).

#![allow(dead_code)]

mod common;

use common::rv64::{
    add, addi, csrr, csrrw, csrs, csrw, lbu, lw, mret, sb, sd, sh, srli, sw, wfi, Asm,
};
use ruscv_sim::csr::{machine, mstatus};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::machine::{
    Machine, MachineConfig, PlatformKind, RestoreHosts, VirtioBlkBackend, VirtioBlkConfig,
};
use ruscv_sim::peripherals::virtio_blk::{desc_flags, reg_offset, status_bits, SECTOR_SIZE};
use ruscv_sim::platform::{
    SYSTEM_BUS_APLIC_ROOT_BASE, SYSTEM_BUS_UART_BASE, SYSTEM_BUS_VIRTIO_BLK_BASE,
};
use ruscv_sim::AiaMode;
use std::io::Cursor;
use std::sync::mpsc;
use std::sync::Arc;
use tempfile::NamedTempFile;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const TOHOST: u64 = RAM_BASE + 0x1000;
const ROOT: u64 = SYSTEM_BUS_APLIC_ROOT_BASE;
const UART: u64 = SYSTEM_BUS_UART_BASE;
const VIRTIO: u64 = SYSTEM_BUS_VIRTIO_BLK_BASE;

const DOMAINCFG: u64 = 0x0000;
const SOURCECFG_BASE: u64 = 0x0004;
const MMSI_LOW: u64 = 0x1BC0;
const MMSI_HIGH: u64 = 0x1BC4;
const SMSI_LOW: u64 = 0x1BC8;
const SMSI_HIGH: u64 = 0x1BCC;
const SETIPNUM: u64 = 0x1CDC;
const SETIENUM: u64 = 0x1EDC;
const TARGET_BASE: u64 = 0x3000;
const IDC_BASE: u64 = 0x4000;

fn exit_ok(a: &mut Asm) {
    a.exit_with_code(TOHOST, 0);
}

fn raw_image(words: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap())
}

fn config_for(mode: AiaMode, geilen: u8, harts: u32) -> MachineConfig {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(mode)
        .with_geilen(geilen)
        .with_hypervisor(geilen > 0)
        .with_num_harts(harts)
        .with_smp_slice_turns(std::num::NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    cfg
}

fn run_runner_parity_rx(
    image: Arc<LoadImage>,
    config: MachineConfig,
    max_cycles: u64,
    rx_bytes: Vec<u8>,
) -> ruscv_sim::executor::ExecutionResult {
    let run = |log: Option<std::path::PathBuf>| {
        let (tx, rx) = mpsc::channel::<u8>();
        for byte in &rx_bytes {
            tx.send(*byte).unwrap();
        }
        drop(tx);
        load_and_run_image_with_config_and_rx(
            image.clone(),
            config.clone(),
            Some(max_cycles),
            Some(TOHOST),
            log,
            false,
            None,
            Some(rx),
        )
        .expect("AIA APLIC guest")
    };
    let fast = run(None);
    let tmp = NamedTempFile::new().expect("temp commit log");
    let slow = run(Some(tmp.path().to_path_buf()));
    assert_eq!(fast.exit_code, slow.exit_code, "fast/slow exit mismatch");
    assert_eq!(fast.cycles, slow.cycles, "fast/slow cycle mismatch");
    assert_eq!(fast.final_pc, slow.final_pc, "fast/slow final_pc mismatch");
    assert_eq!(fast.timed_out, slow.timed_out, "fast/slow timeout mismatch");
    assert_eq!(fast.error, slow.error, "fast/slow error mismatch");
    fast
}

fn scfg_off(source: u32) -> u64 {
    SOURCECFG_BASE + (u64::from(source) - 1) * 4
}
fn target_off(source: u32) -> u64 {
    TARGET_BASE + u64::from(source) * 4
}
fn idc_off(hart: u32, reg: u64) -> u64 {
    IDC_BASE + u64::from(hart) * 32 + reg
}

fn emit_aplic_msi_config(a: &mut Asm, lhxw: u64) {
    // M base PPN 0x24000, LHXW = 1, LHXS = 0, HHXW = 0, HHXS = 0.
    a.write_mmio(ROOT + MMSI_LOW, 0x0002_4000);
    a.write_mmio(ROOT + MMSI_HIGH, lhxw << 12);
    a.write_mmio(ROOT + SMSI_LOW, 0x0002_8000);
    a.write_mmio(ROOT + SMSI_HIGH, 3 << 20);
}

fn emit_imsic_m_file_config(a: &mut Asm, eie_mask: u64) {
    a.li(10, 0xC0);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, eie_mask);
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x70);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 1);
    a.emit(csrw(machine::MIREG, 11));
    a.li(10, 0x72);
    a.emit(csrw(machine::MISELECT, 10));
    a.li(11, 0);
    a.emit(csrw(machine::MIREG, 11));
}

fn emit_uart_enable(a: &mut Asm) {
    a.li(10, UART);
    a.li(11, 0x08);
    a.emit(sb(11, 10, 4)); // MCR.OUT2
    a.li(11, 0x01);
    a.emit(sb(11, 10, 1)); // IER.ERBFI
}

fn emit_virtio_init(a: &mut Asm, desc: u64, avail: u64, used: u64) {
    a.li(10, VIRTIO);
    a.emit(sw(0, 10, reg_offset::STATUS as i32));
    a.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER) as i32,
    ));
    a.emit(sw(11, 10, reg_offset::STATUS as i32));
    a.emit(addi(11, 0, 1));
    a.emit(sw(11, 10, reg_offset::DRIVER_FEATURES_SEL as i32));
    a.emit(sw(11, 10, reg_offset::DRIVER_FEATURES as i32));
    a.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK) as i32,
    ));
    a.emit(sw(11, 10, reg_offset::STATUS as i32));
    a.emit(sw(0, 10, reg_offset::QUEUE_SEL as i32));
    a.emit(addi(11, 0, 16));
    a.emit(sw(11, 10, reg_offset::QUEUE_NUM as i32));
    a.li(11, desc);
    a.emit(sw(11, 10, reg_offset::QUEUE_DESC_LOW as i32));
    a.emit(sw(0, 10, reg_offset::QUEUE_DESC_HIGH as i32));
    a.li(11, avail);
    a.emit(sw(11, 10, reg_offset::QUEUE_DRIVER_LOW as i32));
    a.emit(sw(0, 10, reg_offset::QUEUE_DRIVER_HIGH as i32));
    a.li(11, used);
    a.emit(sw(11, 10, reg_offset::QUEUE_DEVICE_LOW as i32));
    a.emit(sw(0, 10, reg_offset::QUEUE_DEVICE_HIGH as i32));
    a.emit(addi(11, 0, 1));
    a.emit(sw(11, 10, reg_offset::QUEUE_READY as i32));
    a.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK) as i32,
    ));
    a.emit(sw(11, 10, reg_offset::STATUS as i32));
}

fn emit_write_desc(a: &mut Asm, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
    a.li(12, table + u64::from(idx) * 16);
    a.li(13, addr);
    a.emit(sd(13, 12, 0));
    a.li(13, u64::from(len));
    a.emit(sw(13, 12, 8));
    a.emit(addi(13, 0, i32::from(flags)));
    a.emit(sh(13, 12, 12));
    a.emit(addi(13, 0, i32::from(next)));
    a.emit(sh(13, 12, 14));
}

fn emit_virtio_in_request(
    a: &mut Asm,
    desc: u64,
    avail: u64,
    hdr: u64,
    buf: u64,
    status_byte: u64,
) {
    a.li(5, hdr);
    a.emit(sw(0, 5, 0)); // IN
    a.emit(sw(0, 5, 4));
    a.emit(sd(0, 5, 8));
    emit_write_desc(a, desc, 0, hdr, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        a,
        desc,
        1,
        buf,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(a, desc, 2, status_byte, 1, desc_flags::WRITE, 0);
    a.li(5, avail);
    a.emit(sh(0, 5, 4));
    a.emit(addi(6, 0, 1));
    a.emit(sh(6, 5, 2));
    a.li(10, VIRTIO);
    a.emit(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
}

fn build_uart_virtio_elf(msi: bool) -> Arc<LoadImage> {
    const DESC: u64 = RAM_BASE + 0x4000;
    const AVAIL: u64 = RAM_BASE + 0x5000;
    const USED: u64 = RAM_BASE + 0x6000;
    const HDR: u64 = RAM_BASE + 0x7000;
    const BUF: u64 = RAM_BASE + 0x8000;
    const STATUS_BYTE: u64 = RAM_BASE + 0x9000;

    let mut a = Asm::new();
    a.la(5, "handler");
    a.emit(csrw(machine::MTVEC, 5));
    if msi {
        emit_aplic_msi_config(&mut a, 1);
    }
    // Root sources 10 and 8: Level1, targets Hart 0, enabled, IE + IDC.
    a.write_mmio(ROOT + scfg_off(10), 6);
    a.write_mmio(ROOT + scfg_off(8), 6);
    if msi {
        a.write_mmio(ROOT + target_off(10), 10);
        a.write_mmio(ROOT + target_off(8), 8);
    } else {
        a.write_mmio(ROOT + target_off(10), 2);
        a.write_mmio(ROOT + target_off(8), 1);
    }
    a.write_mmio(ROOT + SETIENUM, 10);
    a.write_mmio(ROOT + SETIENUM, 8);
    if msi {
        emit_imsic_m_file_config(&mut a, (1 << 10) | (1 << 8));
    } else {
        a.write_mmio(ROOT + idc_off(0, 0x00), 1);
        a.write_mmio(ROOT + idc_off(0, 0x08), 0);
    }
    a.write_mmio(ROOT + DOMAINCFG, 1 << 8);
    emit_uart_enable(&mut a);
    emit_virtio_init(&mut a, DESC, AVAIL, USED);
    emit_virtio_in_request(&mut a, DESC, AVAIL, HDR, BUF, STATUS_BYTE);
    a.li(20, 0);
    // Enable MEIE and MIE.
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MIE, 5));
    a.li(5, mstatus::MIE);
    a.emit(csrs(machine::MSTATUS, 5));
    a.label("wait");
    a.li(5, 2);
    a.bne(20, 5, "wait");
    exit_ok(&mut a);

    a.label("handler");
    if msi {
        a.emit(csrrw(21, machine::MTOPEI, 0));
        a.emit(srli(22, 21, 16));
    } else {
        a.li(27, ROOT + idc_off(0, 0x1C));
        a.emit(lw(21, 27, 0));
        a.emit(srli(22, 21, 16));
    }
    a.li(23, 10);
    a.beq(22, 23, "uart_irq");
    a.li(23, 8);
    a.beq(22, 23, "virtio_irq");
    a.jal(0, "fail_handler");

    a.label("uart_irq");
    a.li(24, UART);
    a.emit(lbu(25, 24, 0));
    a.emit(addi(20, 20, 1));
    a.emit(mret());

    a.label("virtio_irq");
    a.li(24, VIRTIO);
    a.emit(lw(26, 24, reg_offset::INTERRUPT_STATUS as i32));
    a.emit(sw(26, 24, reg_offset::INTERRUPT_ACK as i32));
    a.emit(addi(20, 20, 1));
    a.emit(mret());

    a.label("fail_handler");
    a.exit_with_code(TOHOST, 9);
    raw_image(&a.finish())
}

// Dummy marker used to keep the instruction stream aligned in crafted tests.

fn test_virtio_config() -> VirtioBlkConfig {
    let mut disk = vec![0u8; 4 * SECTOR_SIZE];
    disk[0..4].copy_from_slice(&0x5449_4E49u32.to_le_bytes());
    VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(disk),
        read_only: false,
    }
}

#[test]
fn uart_and_virtio_interrupts_through_aplic_direct_elf() {
    let image = build_uart_virtio_elf(false);
    let mut cfg = config_for(AiaMode::Aplic, 0, 1);
    cfg.virtio_blk = Some(test_virtio_config());
    let result = run_runner_parity_rx(image, cfg, 20000, vec![b'U']);
    assert_eq!(
        result.exit_code, 0,
        "direct guest failed: {:?}",
        result.error
    );
    assert!(!result.timed_out);
}

#[test]
fn uart_and_virtio_interrupts_through_aplic_imsic_elf() {
    let image = build_uart_virtio_elf(true);
    let mut cfg = config_for(AiaMode::AplicImsic, 0, 1);
    cfg.virtio_blk = Some(test_virtio_config());
    let result = run_runner_parity_rx(image, cfg, 20000, vec![b'U']);
    assert_eq!(result.exit_code, 0, "MSI guest failed: {:?}", result.error);
    assert!(!result.timed_out);
}

fn build_held_level_msi_elf() -> Arc<LoadImage> {
    let mut a = Asm::new();
    a.la(5, "handler");
    a.emit(csrw(machine::MTVEC, 5));
    emit_aplic_msi_config(&mut a, 1);
    a.write_mmio(ROOT + scfg_off(10), 6);
    a.write_mmio(ROOT + target_off(10), 10);
    a.write_mmio(ROOT + SETIENUM, 10);
    a.write_mmio(ROOT + DOMAINCFG, 1 << 8);
    emit_imsic_m_file_config(&mut a, 1 << 10);
    emit_uart_enable(&mut a);
    a.li(20, 0);
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MIE, 5));
    a.li(5, mstatus::MIE);
    a.emit(csrs(machine::MSTATUS, 5));
    a.label("wait1");
    a.li(5, 1);
    a.bne(20, 5, "wait1");
    // Held level source must not forward again without setipnum.
    a.li(6, 256);
    a.label("delay");
    a.li(5, 1);
    a.bne(20, 5, "fail");
    a.emit(addi(6, 6, -1));
    a.bne(6, 0, "delay");
    a.write_mmio(ROOT + SETIPNUM, 10);
    a.label("wait2");
    a.li(5, 2);
    a.bne(20, 5, "wait2");
    // Read RBR to lower the UART line before exiting.
    a.li(24, UART);
    a.emit(lbu(25, 24, 0));
    exit_ok(&mut a);

    a.label("handler");
    a.emit(csrrw(21, machine::MTOPEI, 0));
    a.emit(srli(22, 21, 16));
    a.li(23, 10);
    a.bne(22, 23, "fail");
    a.emit(addi(20, 20, 1));
    a.emit(mret());

    a.label("fail");
    a.exit_with_code(TOHOST, 1);
    raw_image(&a.finish())
}

#[test]
fn held_level_source_msi_waits_for_setipnum_elf() {
    let image = build_held_level_msi_elf();
    let cfg = config_for(AiaMode::AplicImsic, 0, 1);
    let result = run_runner_parity_rx(image, cfg, 20000, vec![b'L']);
    assert_eq!(
        result.exit_code, 0,
        "held-level guest failed: {:?}",
        result.error
    );
    assert!(!result.timed_out);
}

fn build_wfi_other_hart_elf(msi: bool, target: u32) -> Arc<LoadImage> {
    const FLAG: u64 = RAM_BASE + 0x1800;
    let mut a = Asm::new();
    a.la(5, "handler");
    a.emit(csrw(machine::MTVEC, 5));
    a.emit(csrr(5, 0xF14)); // mhartid
    a.li(6, 0);
    a.beq(5, 6, "hart0");
    a.li(6, u64::from(target));
    a.beq(5, 6, "target");
    a.label("spin_other");
    a.jal(0, "spin_other");

    a.label("hart0");
    if msi {
        emit_aplic_msi_config(&mut a, 2);
    }
    a.write_mmio(ROOT + scfg_off(5), 4); // Edge1
    a.write_mmio(
        ROOT + target_off(5),
        if msi {
            (u64::from(target) << 18) | 5
        } else {
            (u64::from(target) << 18) | 1
        },
    );
    a.write_mmio(ROOT + SETIENUM, 5);
    a.write_mmio(ROOT + DOMAINCFG, 1 << 8);
    if !msi {
        a.write_mmio(ROOT + idc_off(target, 0x00), 1);
        a.write_mmio(ROOT + idc_off(target, 0x04), 0);
        a.write_mmio(ROOT + idc_off(target, 0x08), 0);
    }
    a.li(5, FLAG);
    a.li(6, 1);
    a.emit(sw(6, 5, 0));
    a.label("spin0");
    a.jal(0, "spin0");

    a.label("target");
    if msi {
        emit_imsic_m_file_config(&mut a, 1 << 5);
    }
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MIE, 5));
    a.li(5, mstatus::MIE);
    a.emit(csrs(machine::MSTATUS, 5));
    a.label("wait_flag");
    a.li(5, FLAG);
    a.emit(lw(6, 5, 0));
    a.li(7, 1);
    a.bne(6, 7, "wait_flag");
    a.emit(wfi());
    a.label("spin_target");
    a.jal(0, "spin_target");

    a.label("handler");
    if msi {
        a.emit(csrrw(21, machine::MTOPEI, 0));
        a.emit(srli(22, 21, 16));
    } else {
        a.li(27, ROOT + idc_off(target, 0x1C));
        a.emit(lw(21, 27, 0));
        a.emit(srli(22, 21, 16));
    }
    a.li(23, 5);
    a.bne(22, 23, "fail");
    exit_ok(&mut a);
    a.label("fail");
    a.exit_with_code(TOHOST, 1);
    raw_image(&a.finish())
}

#[test]
fn source_to_nonzero_hart_with_n4_includes_wfi_both_modes() {
    const TARGET: u32 = 2;
    for (mode, msi) in [(AiaMode::Aplic, false), (AiaMode::AplicImsic, true)] {
        let image = build_wfi_other_hart_elf(msi, TARGET);
        let machine = Machine::new(config_for(mode, 0, 4));
        machine.install(image).unwrap();
        machine.resume().unwrap();
        let mut observed_wfi = false;
        for _ in 0..200_000 {
            let turn = machine.step(false).unwrap();
            let hart_id = turn.hart_id();
            let retired_wfi = matches!(
                turn.hart().outcome,
                ruscv_sim::core::StepOutcome::InstructionRetired(ref r)
                    if r.instruction == 0x1050_0073
            );
            let waiting = turn.boundary().waiting;
            let failure = match turn.hart().outcome {
                ruscv_sim::core::StepOutcome::SimulatorFailure(ref f) => Some(f.clone()),
                _ => None,
            };
            drop(turn);
            assert!(failure.is_none(), "{mode:?} simulator failure {failure:?}");
            if hart_id == TARGET && (waiting || retired_wfi) {
                observed_wfi = true;
                break;
            }
            let word = u64::from_le_bytes(
                machine
                    .read_mem(TOHOST - RAM_BASE, 8)
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(word, 0, "{mode:?} guest exited before WFI");
        }
        assert!(
            observed_wfi,
            "{mode:?}: target Hart {TARGET} never observed WFI"
        );
        machine.set_external_irq(5, true).unwrap();
        let mut exit = None;
        for _ in 0..20_000 {
            let _ = machine.step(false).unwrap();
            let word = u64::from_le_bytes(
                machine
                    .read_mem(TOHOST - RAM_BASE, 8)
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            if word != 0 {
                exit = Some(((word & 0xffff_ffff) >> 1) as u32);
                break;
            }
        }
        assert_eq!(
            exit,
            Some(0),
            "{mode:?}: Hart {TARGET} source delivery failed"
        );
    }
}

fn build_checkpoint_level_elf() -> Arc<LoadImage> {
    let mut a = Asm::new();
    a.la(5, "handler");
    a.emit(csrw(machine::MTVEC, 5));
    emit_aplic_msi_config(&mut a, 1);
    a.write_mmio(ROOT + scfg_off(10), 6);
    a.write_mmio(ROOT + target_off(10), 10);
    a.write_mmio(ROOT + SETIENUM, 10);
    a.write_mmio(ROOT + DOMAINCFG, 1 << 8);
    emit_imsic_m_file_config(&mut a, 1 << 10);
    emit_uart_enable(&mut a);
    a.li(20, 0);
    a.li(21, 0);
    a.li(23, 0);
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MIE, 5));
    a.li(5, mstatus::MIE);
    a.emit(csrs(machine::MSTATUS, 5));
    a.label("wait1");
    a.li(5, 1);
    a.bne(20, 5, "wait1");
    a.li(21, 0xA1);
    a.li(22, 64);
    a.label("delay");
    a.emit(addi(22, 22, -1));
    a.bne(22, 0, "delay");
    a.li(23, 0x5E);
    a.write_mmio(ROOT + SETIPNUM, 10);
    a.label("wait2");
    a.li(5, 2);
    a.bne(20, 5, "wait2");
    exit_ok(&mut a);

    a.label("handler");
    a.emit(csrrw(24, machine::MTOPEI, 0));
    a.emit(srli(25, 24, 16));
    a.li(26, 10);
    a.bne(25, 26, "fail");
    a.li(26, 1);
    a.beq(20, 26, "second");
    a.emit(addi(20, 20, 1));
    a.emit(mret());
    a.label("second");
    a.emit(addi(20, 20, 1));
    a.li(26, UART);
    a.emit(lbu(27, 26, 0));
    a.emit(mret());

    a.label("fail");
    a.exit_with_code(TOHOST, 1);
    raw_image(&a.finish())
}

#[test]
fn checkpoint_restore_with_level_source_awaiting_setipnum_elf() {
    let image = build_checkpoint_level_elf();
    let cfg = config_for(AiaMode::AplicImsic, 0, 1);
    let machine = Machine::new(cfg.clone());
    machine.install(image.clone()).unwrap();
    machine.resume().unwrap();
    machine.receive_uart(b'Q').unwrap();
    let mut checkpoint_turn = None;
    for _ in 0..200_000 {
        let turn = machine.step(false).unwrap();
        let outcome = turn.hart().outcome.clone();
        drop(turn);
        if matches!(outcome, ruscv_sim::core::StepOutcome::SimulatorFailure(_)) {
            panic!("guest simulator failure");
        }
        let insp = machine.inspect().unwrap();
        if insp.hart.regs[21] == 0xA1 {
            checkpoint_turn = Some(machine.hart_counters().unwrap()[0].completed_turns);
            break;
        }
    }
    let checkpoint_turn = checkpoint_turn.expect("guest did not reach checkpoint marker");
    machine.request_quiesce().unwrap();
    let report = machine.try_drain().unwrap();
    assert!(report.events.is_empty());
    let mut bytes = Vec::new();
    machine.checkpoint(&mut bytes).unwrap();
    machine.resume().unwrap();
    // Original continuation to guest exit.
    let mut original_exit = None;
    for _ in 0..200_000 {
        let _ = machine.step(false).unwrap();
        let word = u64::from_le_bytes(
            machine
                .read_mem(TOHOST - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        if word != 0 {
            original_exit = Some(((word & 0xffff_ffff) >> 1) as u32);
            break;
        }
    }
    assert_eq!(original_exit, Some(0));
    machine.request_quiesce().unwrap();
    let _ = machine.try_drain().unwrap();
    let original_digest = machine.architectural_digest().unwrap();
    let original_turns = machine.hart_counters().unwrap()[0].completed_turns;

    // Restored continuation: no second MSI until setipnum, then identical exit.
    let restored = Machine::restore(Cursor::new(&bytes), RestoreHosts::default()).unwrap();
    restored.resume().unwrap();
    let mut saw_write_marker = false;
    let mut restored_exit = None;
    for _ in 0..200_000 {
        let _ = restored.step(false).unwrap();
        let insp = restored.inspect().unwrap();
        if insp.hart.regs[23] == 0x5E && !saw_write_marker {
            saw_write_marker = true;
            assert_eq!(
                insp.hart.regs[20], 1,
                "restored held level source must not forward before setipnum"
            );
        }
        let word = u64::from_le_bytes(
            restored
                .read_mem(TOHOST - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        if word != 0 {
            restored_exit = Some(((word & 0xffff_ffff) >> 1) as u32);
            break;
        }
    }
    assert!(saw_write_marker);
    assert_eq!(restored_exit, Some(0));
    restored.request_quiesce().unwrap();
    let _ = restored.try_drain().unwrap();
    assert_eq!(restored.architectural_digest().unwrap(), original_digest);
    assert_eq!(
        restored.hart_counters().unwrap()[0].completed_turns - checkpoint_turn,
        original_turns - checkpoint_turn
    );
}

fn build_record_replay_uart_elf() -> Arc<LoadImage> {
    let mut a = Asm::new();
    a.la(5, "handler");
    a.emit(csrw(machine::MTVEC, 5));
    emit_aplic_msi_config(&mut a, 1);
    a.write_mmio(ROOT + scfg_off(10), 6);
    a.write_mmio(ROOT + target_off(10), 10);
    a.write_mmio(ROOT + SETIENUM, 10);
    a.write_mmio(ROOT + DOMAINCFG, 1 << 8);
    emit_imsic_m_file_config(&mut a, 1 << 10);
    emit_uart_enable(&mut a);
    a.li(20, 0);
    a.li(25, 0);
    a.li(21, 0);
    a.li(5, 1 << 11);
    a.emit(csrw(machine::MIE, 5));
    a.li(5, mstatus::MIE);
    a.emit(csrs(machine::MSTATUS, 5));
    a.li(21, 1); // ready marker
    a.li(27, 0);
    a.label("wait");
    a.emit(addi(27, 27, 1));
    a.li(5, 2);
    a.bne(20, 5, "wait");
    // 'H' + 'i' = 177.
    a.li(6, 177);
    a.bne(25, 6, "fail");
    exit_ok(&mut a);

    a.label("handler");
    a.emit(csrrw(22, machine::MTOPEI, 0));
    a.emit(srli(23, 22, 16));
    a.li(24, 10);
    a.bne(23, 24, "fail");
    a.li(24, UART);
    a.emit(lbu(26, 24, 0));
    a.emit(add(25, 25, 26));
    a.emit(addi(20, 20, 1));
    a.emit(mret());

    a.label("fail");
    a.exit_with_code(TOHOST, 1);
    raw_image(&a.finish())
}

#[test]
fn record_replay_host_uart_input_in_aplic_imsic_mode_elf() {
    let image = build_record_replay_uart_elf();
    let tmp = tempfile::tempdir().unwrap();
    let replay_path = tmp.path().join("uart_aplic.jsonl");

    let mut rec_cfg = config_for(AiaMode::AplicImsic, 0, 1);
    rec_cfg.record_inputs = Some(replay_path.clone());
    let recorded = Machine::new(rec_cfg);
    recorded.install(image.clone()).unwrap();
    recorded.resume().unwrap();
    // Wait until guest ready marker, then inject two host UART bytes while it spins.
    for _ in 0..20_000 {
        let _ = recorded.step(false).unwrap();
        if recorded.inspect().unwrap().hart.regs[21] == 1 {
            break;
        }
    }
    assert_eq!(recorded.inspect().unwrap().hart.regs[21], 1);
    recorded.receive_uart(b'H').unwrap();
    for _ in 0..20_000 {
        let _ = recorded.step(false).unwrap();
        if recorded.inspect().unwrap().hart.regs[20] == 1 {
            break;
        }
    }
    assert_eq!(recorded.inspect().unwrap().hart.regs[20], 1);
    recorded.receive_uart(b'i').unwrap();
    let mut rec_exit = None;
    for _ in 0..20_000 {
        let _ = recorded.step(false).unwrap();
        let word = u64::from_le_bytes(
            recorded
                .read_mem(TOHOST - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        if word != 0 {
            rec_exit = Some(((word & 0xffff_ffff) >> 1) as u32);
            break;
        }
    }
    assert_eq!(rec_exit, Some(0));
    let rec_insp = recorded.inspect().unwrap();
    let rec_sum = rec_insp.hart.regs[25];
    let rec_loop = rec_insp.hart.regs[27];
    assert_eq!(rec_sum, 177);
    let rec_turns = recorded.hart_counters().unwrap()[0].completed_turns;
    // The replay header records the omitted-when-off AIA entry when AIA is on.
    let header_line = std::fs::read_to_string(&replay_path).unwrap();
    let header: serde_json::Value =
        serde_json::from_str(header_line.lines().next().unwrap()).unwrap();
    assert_eq!(header["header"]["aia"]["mode"], "aplic-imsic");
    assert_eq!(header["header"]["aia"]["geilen"], 0);

    let mut replay_cfg = config_for(AiaMode::AplicImsic, 0, 1);
    replay_cfg.replay_inputs = Some(replay_path.clone());
    let replayed = Machine::new(replay_cfg);
    replayed.install(image.clone()).unwrap();
    replayed.resume().unwrap();
    let mut rep_exit = None;
    for _ in 0..20_000 {
        let _ = replayed.step(false).unwrap();
        let word = u64::from_le_bytes(
            replayed
                .read_mem(TOHOST - RAM_BASE, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        if word != 0 {
            rep_exit = Some(((word & 0xffff_ffff) >> 1) as u32);
            break;
        }
    }
    assert_eq!(rep_exit, Some(0));
    let rep_insp = replayed.inspect().unwrap();
    assert_eq!(rep_insp.hart.regs[25], 177);
    assert_eq!(rep_insp.hart.regs[27], rec_loop);
    assert_eq!(
        replayed.hart_counters().unwrap()[0].completed_turns,
        rec_turns
    );

    // A replay recorded under AIA must fail closed against an AIA-off Machine.
    let mut off_cfg = config_for(AiaMode::None, 0, 1);
    off_cfg.replay_inputs = Some(replay_path);
    let off = Machine::new(off_cfg);
    let err = match off.install(image) {
        Ok(()) => panic!("AIA-on replay must reject AIA-off configuration"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("replay header mismatch"), "{err}");
}
