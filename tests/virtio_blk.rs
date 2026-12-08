//! Integration and regression tests for the VirtIO-MMIO v2 block device (`virtio-blk`):
//! - Absent window remains unmapped; Flat platform rejects virtio-blk config
//! - MMIO width, alignment, fetch, atomic, and multi-width config-space rules
//! - Full guest split-virtqueue DMA (IN/OUT/FLUSH/GET_ID) + PLIC source 8 IRQ on Native and TLM
//! - `fresh_reset` restoration for in-memory disks
//! - DMA coherence: LR/SC reservation invalidation and fast-path block-cache invalidation
//! - Pre-reset placement validation preserving live TLM generations
//! - CLI `--disk` / `--disk-ro` persistent file-backed round-trip across runs

#![allow(clippy::vec_init_then_push)]

#[allow(dead_code)]
mod common;

use common::public_elf::{self as elf, BASE, TOHOST};
use ruscv_sim::blocking::{
    BlockingCommand, BlockingDebug, BlockingDirectMemInvalidator, BlockingDirectMemQuery,
    BlockingDirectMemResponse, BlockingTarget, BlockingTransaction, Femtoseconds, Transport,
    ZeroDelayRam,
};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::SystemBus;
use ruscv_sim::machine::{
    Machine, MachineConfig, MachineError, PlatformKind, VirtioBlkBackend, VirtioBlkConfig,
};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::peripherals::virtio_blk::{
    desc_flags, irq_bits, reg_offset, req_status, req_type, status_bits, SECTOR_SIZE,
    VIRTIO_DEVICE_ID_BLK, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION,
};
use ruscv_sim::peripherals::{Uart16550, VirtioMmioBlk};
use ruscv_sim::physical::{
    AtomicBackend, AtomicOrdering, AtomicRequest, PhysicalBackend, PhysicalRequest, PhysicalWidth,
};
use ruscv_sim::{
    load_and_run_image_with_config_and_rx, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
    SYSTEM_BUS_UART_BASE, SYSTEM_BUS_VIRTIO_BLK_BASE,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const CSR_SATP: u32 = 0x180;
const CSR_MSTATUS: u32 = 0x300;
const CSR_MIE: u32 = 0x304;
const CSR_MTVEC: u32 = 0x305;
const CSR_MEPC: u32 = 0x341;
const CSR_MCAUSE: u32 = 0x342;

const MRET: u32 = 0x3020_0073;
const SFENCE_VMA: u32 = 0x1200_0073;

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    elf::addi(rd as u8, rs1 as u8, imm)
}
fn lui(rd: u32, imm20: u32) -> u32 {
    elf::lui(rd as u8, imm20)
}
fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x03
}
fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b100 << 12) | (rd << 7) | 0x03
}
fn lhu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x03
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
}
fn sh(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xfff;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (0b001 << 12) | ((u & 0x1f) << 7) | 0x23
}
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xfff;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (0b010 << 12) | ((u & 0x1f) << 7) | 0x23
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    elf::sd(rs2 as u8, rs1 as u8, imm)
}
fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
}
fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
}
fn jal(rd: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3ff) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xff) << 12)
        | (rd << 7)
        | 0x6f
}
fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x67
}
fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b001 << 12)
        | (((u >> 1) & 0xf) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (((u >> 1) & 0xf) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x13
}
fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x13
}
fn ori(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b110 << 12) | (rd << 7) | 0x13
}
fn lr_d(rd: u32, rs1: u32) -> u32 {
    (0b00010 << 27) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x2f
}
fn sc_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (0b00011 << 27) | (rs2 << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x2f
}

fn load_u32(code: &mut Vec<u32>, rd: u32, value: u64) {
    assert!(value <= u32::MAX as u64);
    let val = value as u32;
    let upper = val.wrapping_add(0x800) >> 12;
    let lower = ((val & 0xfff) as i32) << 20 >> 20;
    code.push(lui(rd, upper & 0xf_ffff));
    if lower != 0 {
        code.push(addi(rd, rd, lower));
    }
    if val >= 0x8000_0000 {
        code.push(slli(rd, rd, 32));
        code.push(srli(rd, rd, 32));
    }
}

fn emit_exit(code: &mut Vec<u32>, exit_code: u32) {
    load_u32(code, 30, TOHOST);
    let val = if exit_code == 0 {
        1
    } else {
        (exit_code << 1) | 1
    };
    load_u32(code, 31, u64::from(val));
    code.push(sd(31, 30, 0));
    code.push(jal(0, 0));
}

fn emit_virtio_init(code: &mut Vec<u32>, desc: u64, avail: u64, used: u64) {
    // x10 = VIRTIO_BLK_BASE
    load_u32(code, 10, SYSTEM_BUS_VIRTIO_BLK_BASE);
    // Reset (Status = 0)
    code.push(sw(0, 10, reg_offset::STATUS as i32));
    // Status = ACKNOWLEDGE | DRIVER (3)
    code.push(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER) as i32,
    ));
    code.push(sw(11, 10, reg_offset::STATUS as i32));
    // Negotiate VIRTIO_F_VERSION_1 (DriverFeaturesSel = 1, DriverFeatures = 1)
    code.push(addi(11, 0, 1));
    code.push(sw(11, 10, reg_offset::DRIVER_FEATURES_SEL as i32));
    code.push(sw(11, 10, reg_offset::DRIVER_FEATURES as i32));
    // Status |= FEATURES_OK
    code.push(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK) as i32,
    ));
    code.push(sw(11, 10, reg_offset::STATUS as i32));
    // Queue 0 setup: QueueSel = 0, QueueNum = 16, Desc/Driver/Device addresses, QueueReady = 1
    code.push(sw(0, 10, reg_offset::QUEUE_SEL as i32));
    code.push(addi(11, 0, 16));
    code.push(sw(11, 10, reg_offset::QUEUE_NUM as i32));
    load_u32(code, 11, desc);
    code.push(sw(11, 10, reg_offset::QUEUE_DESC_LOW as i32));
    code.push(sw(0, 10, reg_offset::QUEUE_DESC_HIGH as i32));
    load_u32(code, 11, avail);
    code.push(sw(11, 10, reg_offset::QUEUE_DRIVER_LOW as i32));
    code.push(sw(0, 10, reg_offset::QUEUE_DRIVER_HIGH as i32));
    load_u32(code, 11, used);
    code.push(sw(11, 10, reg_offset::QUEUE_DEVICE_LOW as i32));
    code.push(sw(0, 10, reg_offset::QUEUE_DEVICE_HIGH as i32));
    code.push(addi(11, 0, 1));
    code.push(sw(11, 10, reg_offset::QUEUE_READY as i32));
    // Status |= DRIVER_OK
    code.push(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK) as i32,
    ));
    code.push(sw(11, 10, reg_offset::STATUS as i32));
}

#[allow(clippy::too_many_arguments)]
fn emit_write_desc(
    code: &mut Vec<u32>,
    desc_table: u64,
    idx: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    load_u32(code, 12, desc_table + u64::from(idx) * 16);
    load_u32(code, 13, addr);
    code.push(sd(13, 12, 0));
    load_u32(code, 13, u64::from(len));
    code.push(sw(13, 12, 8));
    code.push(addi(13, 0, i32::from(flags)));
    code.push(sh(13, 12, 12));
    code.push(addi(13, 0, i32::from(next)));
    code.push(sh(13, 12, 14));
}

fn step_until_tohost(machine: &Machine, max_steps: usize) -> Option<u32> {
    for _ in 0..max_steps {
        let turn = machine.step(false).unwrap();
        if let Some(Ok(val)) = turn.tohost().map(|s| &s.value) {
            if (*val & 1) != 0 {
                return Some((*val >> 1) as u32);
            }
        }
    }
    None
}

#[test]
fn virtio_blk_absent_leaves_window_unmapped_and_rejects_flat_platform() {
    // 1. Without virtio_blk attached, 0x1000_1000 is unmapped.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let bus = Arc::new(Mutex::new(SystemBus::new(ram, uart, BASE, 0x4000)));
    let mut backend = SystemBus::physical_backend(bus);
    let err = backend
        .transact(&PhysicalRequest::read(SYSTEM_BUS_VIRTIO_BLK_BASE, PhysicalWidth::Word).unwrap())
        .expect_err("unattached virtio-blk window must fault as unmapped");
    assert!(
        format!("{err:?}").contains("Unmapped"),
        "expected Unmapped, got {err:?}"
    );

    // 2. Flat platform rejects virtio_blk configuration with UnsupportedTransport.
    let raw: Vec<u8> = [0x0000_0013u32]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Flat);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0u8; SECTOR_SIZE]),
        read_only: false,
    });
    let m = Machine::new(cfg);
    assert!(matches!(
        m.install(image),
        Err(MachineError::UnsupportedTransport)
    ));
}

#[test]
fn virtio_blk_mmio_access_rules_width_alignment_fetch_and_atomics() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let bus = Arc::new(Mutex::new(SystemBus::new(ram, uart, BASE, 0x4000)));
    bus.lock()
        .unwrap()
        .set_virtio_blk(VirtioMmioBlk::from_memory(vec![0u8; 8 * SECTOR_SIZE], false).unwrap());
    let mut backend = SystemBus::physical_backend(bus.clone());

    // Fetch rejected
    assert!(backend
        .transact(&PhysicalRequest::fetch(SYSTEM_BUS_VIRTIO_BLK_BASE, PhysicalWidth::Word).unwrap())
        .is_err());
    // Atomic rejected
    let lr = AtomicRequest::load_reserved(
        SYSTEM_BUS_VIRTIO_BLK_BASE,
        PhysicalWidth::Word,
        AtomicOrdering {
            aq: false,
            rl: false,
        },
    )
    .unwrap();
    assert!(bus.lock().unwrap().transact_atomic(&lr).is_err());
    // Control space requires 4-byte aligned Word
    assert!(backend
        .transact(&PhysicalRequest::read(SYSTEM_BUS_VIRTIO_BLK_BASE, PhysicalWidth::Byte).unwrap())
        .is_err());
    assert!(backend
        .transact(
            &PhysicalRequest::read(SYSTEM_BUS_VIRTIO_BLK_BASE + 2, PhysicalWidth::Word).unwrap()
        )
        .is_err());
    let magic = backend
        .transact(&PhysicalRequest::read(SYSTEM_BUS_VIRTIO_BLK_BASE, PhysicalWidth::Word).unwrap())
        .unwrap();
    assert_eq!(
        u32::from_le_bytes(magic.read_bytes().unwrap().try_into().unwrap()),
        VIRTIO_MMIO_MAGIC
    );

    // Config space (0x100..0x200) accepts Byte, Halfword, Word, and Doubleword reads!
    let cap_base = SYSTEM_BUS_VIRTIO_BLK_BASE + reg_offset::CONFIG_BASE;
    let b0 = backend
        .transact(&PhysicalRequest::read(cap_base, PhysicalWidth::Byte).unwrap())
        .unwrap();
    assert_eq!(b0.read_bytes().unwrap(), &[8u8]);
    let h0 = backend
        .transact(&PhysicalRequest::read(cap_base, PhysicalWidth::Halfword).unwrap())
        .unwrap();
    assert_eq!(
        u16::from_le_bytes(h0.read_bytes().unwrap().try_into().unwrap()),
        8
    );
    let w0 = backend
        .transact(&PhysicalRequest::read(cap_base, PhysicalWidth::Word).unwrap())
        .unwrap();
    assert_eq!(
        u32::from_le_bytes(w0.read_bytes().unwrap().try_into().unwrap()),
        8
    );
    let d0 = backend
        .transact(&PhysicalRequest::read(cap_base, PhysicalWidth::Doubleword).unwrap())
        .unwrap();
    assert_eq!(
        u64::from_le_bytes(d0.read_bytes().unwrap().try_into().unwrap()),
        8
    );
    let blk_sz = backend
        .transact(&PhysicalRequest::read(cap_base + 20, PhysicalWidth::Word).unwrap())
        .unwrap();
    assert_eq!(
        u32::from_le_bytes(blk_sz.read_bytes().unwrap().try_into().unwrap()),
        SECTOR_SIZE as u32
    );
    // Misaligned halfword in config space rejected
    assert!(backend
        .transact(&PhysicalRequest::read(cap_base + 1, PhysicalWidth::Halfword).unwrap())
        .is_err());
}

#[test]
fn virtio_blk_guest_dma_read_write_flush_and_plic_irq_on_native_and_tlm() {
    // Full guest program on BOTH Native and TLM RAM routes:
    // - Verifies Magic/Version/DeviceID/capacity/blk_size
    // - Enables PLIC ctx 0 source 8 + MIE/MEIE
    // - Issues IN (sector 0), waits for PLIC source 8 IRQ, checks "INIT_SEC"
    // - Overwrites buffer with "MODIFIED", issues OUT (sector 0) + FLUSH (waits for IRQs)
    // - Issues IN (sector 0) into a second buffer, verifies "MODIFIED"
    // - Also proves fresh_reset restores VirtioBlkBackend::Memory back to "INIT_SEC"!
    const M_VEC: u64 = BASE + 0x800;
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const BUF_A: u64 = BASE + 0x6000;
    const BUF_B: u64 = BASE + 0x7000;
    const STATUS_BYTE: u64 = BASE + 0x8000;
    const PLIC_PRIO_8: u64 = SYSTEM_BUS_PLIC_BASE + (SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE as u64) * 4;
    const PLIC_ENABLE_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x2000;
    const PLIC_THRESH_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x200000;
    const PLIC_CLAIM_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x200004;

    let mut code = vec![0u32; 0x300];
    let mut main = Vec::new();
    // Install mtvec and enable PLIC source 8 + MEIE + MIE
    load_u32(&mut main, 5, M_VEC);
    main.push(csrrw(0, CSR_MTVEC, 5));
    load_u32(&mut main, 5, PLIC_PRIO_8);
    main.push(addi(6, 0, 1));
    main.push(sw(6, 5, 0));
    load_u32(&mut main, 5, PLIC_ENABLE_CTX0);
    main.push(addi(6, 0, 1 << SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE));
    main.push(sw(6, 5, 0));
    load_u32(&mut main, 5, PLIC_THRESH_CTX0);
    main.push(sw(0, 5, 0));
    load_u32(&mut main, 5, 1 << 11); // MEIE
    main.push(csrrw(0, CSR_MIE, 5));
    main.push(addi(5, 0, 1 << 3)); // MIE
    main.push(csrrs(0, CSR_MSTATUS, 5));

    // Check Magic, Version, DeviceID, config.capacity (4 sectors)
    load_u32(&mut main, 10, SYSTEM_BUS_VIRTIO_BLK_BASE);
    main.push(lw(5, 10, reg_offset::MAGIC_VALUE as i32));
    load_u32(&mut main, 6, u64::from(VIRTIO_MMIO_MAGIC));
    let br_fail1 = main.len();
    main.push(0);
    main.push(lw(5, 10, reg_offset::VERSION as i32));
    main.push(addi(6, 0, VIRTIO_MMIO_VERSION as i32));
    let br_fail2 = main.len();
    main.push(0);
    main.push(lw(5, 10, reg_offset::DEVICE_ID as i32));
    main.push(addi(6, 0, VIRTIO_DEVICE_ID_BLK as i32));
    let br_fail3 = main.len();
    main.push(0);
    main.push(ld(5, 10, reg_offset::CONFIG_BASE as i32));
    main.push(addi(6, 0, 4));
    let br_fail4 = main.len();
    main.push(0);

    emit_virtio_init(&mut main, DESC, AVAIL, USED);

    // 1. Submit IN (sector 0) into BUF_A
    load_u32(&mut main, 5, HDR);
    main.push(sw(0, 5, 0)); // req_type::IN = 0
    main.push(sw(0, 5, 4));
    main.push(sd(0, 5, 8)); // sector = 0
    emit_write_desc(&mut main, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut main,
        DESC,
        1,
        BUF_A,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut main, DESC, 2, STATUS_BYTE, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(sh(0, 5, 4)); // avail.ring[0] = 0
    main.push(addi(6, 0, 1));
    main.push(sh(6, 5, 2)); // avail.idx = 1
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    // Wait for IRQ #1 (x20 increments in mtvec)
    let wait1 = main.len();
    main.push(addi(6, 0, 1));
    main.push(bne(20, 6, -4));
    let _ = wait1;
    // Check status == 0 and first word of BUF_A == 0x5449_4E49 ("INIT")
    load_u32(&mut main, 5, STATUS_BYTE);
    main.push(lbu(6, 5, 0));
    let br_fail5 = main.len();
    main.push(0);
    load_u32(&mut main, 5, BUF_A);
    main.push(lw(21, 5, 0)); // save initial sector word in x21
    load_u32(&mut main, 6, 0x5449_4E49);
    let br_fail6 = main.len();
    main.push(0);

    // 2. Write 0x444F_4D21 ("!MOD") into BUF_A and submit OUT (sector 0)
    load_u32(&mut main, 6, 0x444F_4D21);
    main.push(sw(6, 5, 0));
    load_u32(&mut main, 5, HDR);
    main.push(addi(6, 0, req_type::OUT as i32));
    main.push(sw(6, 5, 0));
    emit_write_desc(&mut main, DESC, 3, HDR, 16, desc_flags::NEXT, 4);
    emit_write_desc(
        &mut main,
        DESC,
        4,
        BUF_A,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        5,
    );
    emit_write_desc(&mut main, DESC, 5, STATUS_BYTE, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(addi(6, 0, 3));
    main.push(sh(6, 5, 6)); // avail.ring[1] = 3
    main.push(addi(6, 0, 2));
    main.push(sh(6, 5, 2)); // avail.idx = 2
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    main.push(addi(6, 0, 2));
    main.push(bne(20, 6, -4));

    // 3. Submit FLUSH
    load_u32(&mut main, 5, HDR);
    main.push(addi(6, 0, req_type::FLUSH as i32));
    main.push(sw(6, 5, 0));
    emit_write_desc(&mut main, DESC, 6, HDR, 16, desc_flags::NEXT, 7);
    emit_write_desc(&mut main, DESC, 7, STATUS_BYTE, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(addi(6, 0, 6));
    main.push(sh(6, 5, 8)); // avail.ring[2] = 6
    main.push(addi(6, 0, 3));
    main.push(sh(6, 5, 2)); // avail.idx = 3
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    main.push(addi(6, 0, 3));
    main.push(bne(20, 6, -4));

    // 4. Read sector 0 back into BUF_B and verify 0x444F_4D21
    load_u32(&mut main, 5, HDR);
    main.push(sw(0, 5, 0)); // req_type::IN
    emit_write_desc(&mut main, DESC, 8, HDR, 16, desc_flags::NEXT, 9);
    emit_write_desc(
        &mut main,
        DESC,
        9,
        BUF_B,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        10,
    );
    emit_write_desc(&mut main, DESC, 10, STATUS_BYTE, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(addi(6, 0, 8));
    main.push(sh(6, 5, 10)); // avail.ring[3] = 8
    main.push(addi(6, 0, 4));
    main.push(sh(6, 5, 2)); // avail.idx = 4
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    main.push(addi(6, 0, 4));
    main.push(bne(20, 6, -4));

    load_u32(&mut main, 5, BUF_B);
    main.push(lw(22, 5, 0));
    load_u32(&mut main, 6, 0x444F_4D21);
    let br_fail7 = main.len();
    main.push(0);
    emit_exit(&mut main, 0);

    let fail_idx = main.len();
    main[br_fail1] = bne(5, 6, ((fail_idx - br_fail1) * 4) as i32);
    main[br_fail2] = bne(5, 6, ((fail_idx - br_fail2) * 4) as i32);
    main[br_fail3] = bne(5, 6, ((fail_idx - br_fail3) * 4) as i32);
    main[br_fail4] = bne(5, 6, ((fail_idx - br_fail4) * 4) as i32);
    main[br_fail5] = bne(6, 0, ((fail_idx - br_fail5) * 4) as i32);
    main[br_fail6] = bne(21, 6, ((fail_idx - br_fail6) * 4) as i32);
    main[br_fail7] = bne(22, 6, ((fail_idx - br_fail7) * 4) as i32);
    emit_exit(&mut main, 9);
    assert!(
        main.len() <= 0x200,
        "main overflowed 0x800 bytes: {}",
        main.len()
    );
    code[..main.len()].copy_from_slice(&main);

    // M-mode trap handler at M_VEC (word offset 0x200):
    // Verify MEIP, claim PLIC ctx 0 -> expect source 8, ACK virtio InterruptStatus,
    // complete PLIC source 8, increment x20, mret.
    let mut m_vec = Vec::new();
    m_vec.push(csrrs(25, CSR_MCAUSE, 0));
    m_vec.push(addi(26, 0, 1));
    m_vec.push(slli(26, 26, 63));
    m_vec.push(ori(26, 26, 11)); // MEIP
    let br_bad_irq = m_vec.len();
    m_vec.push(0);
    load_u32(&mut m_vec, 27, PLIC_CLAIM_CTX0);
    m_vec.push(lw(28, 27, 0));
    m_vec.push(addi(26, 0, SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE as i32));
    let br_bad_src = m_vec.len();
    m_vec.push(0);
    load_u32(&mut m_vec, 29, SYSTEM_BUS_VIRTIO_BLK_BASE);
    m_vec.push(lw(26, 29, reg_offset::INTERRUPT_STATUS as i32));
    m_vec.push(sw(26, 29, reg_offset::INTERRUPT_ACK as i32));
    m_vec.push(sw(28, 27, 0)); // PLIC complete
    m_vec.push(addi(20, 20, 1));
    m_vec.push(MRET);
    let irq_fail = m_vec.len();
    m_vec[br_bad_irq] = bne(25, 26, ((irq_fail - br_bad_irq) * 4) as i32);
    m_vec[br_bad_src] = bne(28, 26, ((irq_fail - br_bad_src) * 4) as i32);
    emit_exit(&mut m_vec, 12);
    code[0x200..0x200 + m_vec.len()].copy_from_slice(&m_vec);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let mut initial_disk = vec![0u8; 4 * SECTOR_SIZE];
    initial_disk[0..4].copy_from_slice(&0x5449_4E49u32.to_le_bytes());

    for (label, transport) in [
        ("native", Transport::Native),
        ("tlm", Transport::tlm(Arc::new(ZeroDelayRam::new()))),
    ] {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.transport = transport;
        cfg.ram_size_override = Some(0x10000);
        cfg.virtio_blk = Some(VirtioBlkConfig {
            backend: VirtioBlkBackend::Memory(initial_disk.clone()),
            read_only: false,
        });
        let machine = Machine::new(cfg);
        machine.install(image.clone()).unwrap();

        // Run TWO generations across fresh_reset: gen 1 overwrites sector 0 in memory,
        // gen 2 MUST see "INIT" restored cleanly!
        for gen in 0..2 {
            machine.resume().unwrap();
            let exit = step_until_tohost(&machine, 5_000);
            assert_eq!(exit, Some(0), "{label} gen {gen}: virtio-blk guest failed");
            let snap = machine.inspect().unwrap();
            assert_eq!(
                snap.hart.regs[20], 4,
                "{label} gen {gen}: 4 PLIC source 8 IRQs"
            );
            assert_eq!(snap.hart.regs[21] as u32, 0x5449_4E49);
            assert_eq!(snap.hart.regs[22] as u32, 0x444F_4D21);
            machine.request_quiesce().unwrap();
            machine.try_drain().unwrap();
            machine.fresh_reset().unwrap();
        }
    }
}

#[test]
fn virtio_blk_dma_invalidates_lr_sc_reservation_and_fast_path_code_cache() {
    // Proves two critical coherence properties of RamSlot-backed DMA:
    // 1. DMA write into guest RAM invalidates an active LR.D reservation so SC.D fails.
    // 2. DMA read from disk overwriting executable RAM invalidates the fast-path basic-block
    //    cache so jumping back executes the newly DMA-loaded instruction (not stale cache!).
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const STATUS_BYTE: u64 = BASE + 0x6000;
    const PATCH_FN: u64 = BASE + 0x7000; // 512-byte aligned executable page

    // Disk sector 0 holds the replacement function: `addi x20, x0, 42; ret`
    let mut disk = vec![0u8; SECTOR_SIZE];
    let replacement_fn: [u32; 2] = [addi(20, 0, 42), jalr(0, 1, 0)];
    for (i, w) in replacement_fn.iter().enumerate() {
        disk[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }

    let mut code = vec![0u32; 0x200];
    let mut main = Vec::new();
    // Write initial function at PATCH_FN: `addi x20, x0, 7; ret`
    load_u32(&mut main, 5, PATCH_FN);
    load_u32(&mut main, 6, u64::from(addi(20, 0, 7)));
    main.push(sw(6, 5, 0));
    load_u32(&mut main, 6, u64::from(jalr(0, 1, 0)));
    main.push(sw(6, 5, 4));
    // Call PATCH_FN once to warm the fast-path basic-block cache -> x20 == 7
    main.push(jalr(1, 5, 0));
    main.push(addi(6, 0, 7));
    let br_fail1 = main.len();
    main.push(0);

    // Initialize virtio-blk and set up IN descriptor overwriting PATCH_FN (512 bytes)
    emit_virtio_init(&mut main, DESC, AVAIL, USED);
    load_u32(&mut main, 5, HDR);
    main.push(sw(0, 5, 0)); // req_type::IN
    main.push(sw(0, 5, 4));
    main.push(sd(0, 5, 8));
    emit_write_desc(&mut main, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut main,
        DESC,
        1,
        PATCH_FN,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut main, DESC, 2, STATUS_BYTE, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(sh(0, 5, 4));
    main.push(addi(6, 0, 1));
    main.push(sh(6, 5, 2));

    // Take LR.D reservation on PATCH_FN BEFORE DMA!
    load_u32(&mut main, 15, PATCH_FN);
    main.push(lr_d(16, 15));
    // Trigger QueueNotify -> DMA overwrites PATCH_FN!
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    // Poll used.idx until == 1
    load_u32(&mut main, 5, USED);
    main.push(lhu(6, 5, 2));
    main.push(beq(6, 0, -4));
    // Execute SC.D on PATCH_FN -> MUST FAIL (x17 != 0) because DMA wrote PATCH_FN!
    main.push(sc_d(17, 16, 15));
    let br_fail2 = main.len();
    main.push(0); // beq(17, 0, fail)

    // Jump to PATCH_FN again (WITHOUT fence.i!) -> fast-path block cache MUST
    // notice write_generation bump and execute the new instruction (x20 == 42)!
    main.push(jalr(1, 15, 0));
    main.push(addi(6, 0, 42));
    let br_fail3 = main.len();
    main.push(0);
    emit_exit(&mut main, 0);

    let fail_idx = main.len();
    main[br_fail1] = bne(20, 6, ((fail_idx - br_fail1) * 4) as i32);
    main[br_fail2] = beq(17, 0, ((fail_idx - br_fail2) * 4) as i32);
    main[br_fail3] = bne(20, 6, ((fail_idx - br_fail3) * 4) as i32);
    emit_exit(&mut main, 5);
    code[..main.len()].copy_from_slice(&main);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(disk),
        read_only: false,
    });
    // Run via fast-path Runner (exercises fast basic-block cache invalidation!)
    let result = load_and_run_image_with_config_and_rx(
        image,
        cfg,
        Some(50_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        result.exit_code, 0,
        "DMA LR/SC + fast-path coherence check failed: {result:?}"
    );
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

struct CountingRamTarget {
    inner: ZeroDelayRam,
    resets: AtomicUsize,
}

impl CountingRamTarget {
    fn new() -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            resets: AtomicUsize::new(0),
        }
    }
    fn reset_count(&self) -> usize {
        self.resets.load(Ordering::SeqCst)
    }
}

impl BlockingTarget for CountingRamTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }
    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        self.inner.b_transport(transaction);
    }
    fn transport_dbg(&self, transaction: &mut BlockingDebug<'_>) -> usize {
        self.inner.transport_dbg(transaction)
    }
    fn transport_reset(&self) -> bool {
        self.resets.fetch_add(1, Ordering::SeqCst);
        self.inner.transport_reset()
    }
}

#[test]
fn virtio_blk_rejected_invalid_disk_preserves_live_tlm_generation() {
    let target = Arc::new(CountingRamTarget::new());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.transport = Transport::tlm(target.clone());
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0u8; SECTOR_SIZE]),
        read_only: false,
    });

    let raw = [0x0000_0013u32]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect::<Vec<_>>();
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw).unwrap());
    let machine = Machine::new(cfg);
    machine.install(image.clone()).unwrap();
    machine.resume().unwrap();
    assert_eq!(target.reset_count(), 1);
    machine
        .memory()
        .unwrap()
        .lock()
        .unwrap()
        .write_word(0x200, 0xABCD_1234)
        .unwrap();

    // Now test that constructing a Machine with an invalid disk (non-512-byte)
    // fails BEFORE resetting the shared TLM target or mutating backing RAM!
    let mut bad_cfg = MachineConfig::new(PlatformKind::Native);
    bad_cfg.transport = Transport::tlm(target.clone());
    bad_cfg.ram_size_override = Some(0x10000);
    bad_cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0u8; 511]),
        read_only: false,
    });
    let bad_machine = Machine::new(bad_cfg);
    assert!(matches!(
        bad_machine.install(image),
        Err(MachineError::Placement(_))
    ));
    assert_eq!(
        target.reset_count(),
        1,
        "invalid virtio-blk config must reject before resetting shared TLM target"
    );
    assert_eq!(
        machine
            .memory()
            .unwrap()
            .lock()
            .unwrap()
            .read_word(0x200)
            .unwrap(),
        0xABCD_1234
    );
}

#[test]
fn virtio_blk_file_backed_persists_across_runs_and_cli_disk_ro_enforced() {
    let pid = std::process::id();
    let disk_path = std::env::temp_dir().join(format!("ruscv-virtio-persist-{pid}.img"));
    let bad_disk = std::env::temp_dir().join(format!("ruscv-virtio-bad-{pid}.img"));
    let writer_elf = std::env::temp_dir().join(format!("ruscv-virtio-writer-{pid}.elf"));
    let reader_elf = std::env::temp_dir().join(format!("ruscv-virtio-reader-{pid}.elf"));
    std::fs::write(&disk_path, vec![0u8; 2 * SECTOR_SIZE]).unwrap();
    std::fs::write(&bad_disk, vec![0u8; 100]).unwrap();

    // CLI validation: --disk-ro without --disk exits 2; non-512 disk exits cleanly (not 101).
    let ro_err = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .args(["run", "nonexistent.elf", "--disk-ro"])
        .output()
        .unwrap();
    assert_eq!(ro_err.status.code(), Some(2));

    // Build writer ELF: writes 0x5045_5253 ("PERS") to sector 0 + FLUSH -> exits 0
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const BUF: u64 = BASE + 0x6000;
    const ST: u64 = BASE + 0x7000;

    let mut wcode = Vec::new();
    emit_virtio_init(&mut wcode, DESC, AVAIL, USED);
    load_u32(&mut wcode, 5, BUF);
    load_u32(&mut wcode, 6, 0x5352_4550); // "PERS" LE
    wcode.push(sw(6, 5, 0));
    load_u32(&mut wcode, 5, HDR);
    wcode.push(addi(6, 0, req_type::OUT as i32));
    wcode.push(sw(6, 5, 0));
    wcode.push(sw(0, 5, 4));
    wcode.push(sd(0, 5, 8));
    emit_write_desc(&mut wcode, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut wcode,
        DESC,
        1,
        BUF,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut wcode, DESC, 2, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut wcode, 5, AVAIL);
    wcode.push(sh(0, 5, 4));
    wcode.push(addi(6, 0, 1));
    wcode.push(sh(6, 5, 2));
    wcode.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    // FLUSH
    load_u32(&mut wcode, 5, HDR);
    wcode.push(addi(6, 0, req_type::FLUSH as i32));
    wcode.push(sw(6, 5, 0));
    emit_write_desc(&mut wcode, DESC, 3, HDR, 16, desc_flags::NEXT, 4);
    emit_write_desc(&mut wcode, DESC, 4, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut wcode, 5, AVAIL);
    wcode.push(addi(6, 0, 3));
    wcode.push(sh(6, 5, 6));
    wcode.push(addi(6, 0, 2));
    wcode.push(sh(6, 5, 2));
    wcode.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut wcode, 5, ST);
    wcode.push(lbu(6, 5, 0));
    let w_fail = wcode.len();
    wcode.push(0);
    emit_exit(&mut wcode, 0);
    let w_fail_dst = wcode.len();
    wcode[w_fail] = bne(6, 0, ((w_fail_dst - w_fail) * 4) as i32);
    emit_exit(&mut wcode, 7);
    let w_bytes = elf::elf_with_code(&wcode, 0, true, false, 0x10000);
    std::fs::write(&writer_elf, &w_bytes).unwrap();

    // Non-512-byte disk rejected cleanly
    let bad_out = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .args([
            "run",
            writer_elf.to_str().unwrap(),
            "--disk",
            bad_disk.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    assert_ne!(bad_out.status.code(), Some(101));

    // Run 1 (RW): persists "PERS" to disk_path
    let run1 = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .args([
            "run",
            writer_elf.to_str().unwrap(),
            "--disk",
            disk_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "run 1 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run1.stdout),
        String::from_utf8_lossy(&run1.stderr)
    );
    let persisted = std::fs::read(&disk_path).unwrap();
    assert_eq!(&persisted[0..4], b"PERS");

    // Build reader ELF: reads sector 0 (verifies "PERS"), attempts OUT overwrite (expects IOERR!)
    let mut rcode = Vec::new();
    emit_virtio_init(&mut rcode, DESC, AVAIL, USED);
    load_u32(&mut rcode, 5, HDR);
    rcode.push(sw(0, 5, 0)); // IN
    rcode.push(sw(0, 5, 4));
    rcode.push(sd(0, 5, 8));
    emit_write_desc(&mut rcode, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut rcode,
        DESC,
        1,
        BUF,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut rcode, DESC, 2, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut rcode, 5, AVAIL);
    rcode.push(sh(0, 5, 4));
    rcode.push(addi(6, 0, 1));
    rcode.push(sh(6, 5, 2));
    rcode.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut rcode, 5, BUF);
    rcode.push(lw(20, 5, 0));
    load_u32(&mut rcode, 6, 0x5352_4550);
    let r_fail1 = rcode.len();
    rcode.push(0);
    // Attempt OUT write on --disk-ro -> must return VIRTIO_BLK_S_IOERR (1)!
    load_u32(&mut rcode, 5, BUF);
    rcode.push(sw(0, 5, 0));
    load_u32(&mut rcode, 5, HDR);
    rcode.push(addi(6, 0, req_type::OUT as i32));
    rcode.push(sw(6, 5, 0));
    emit_write_desc(&mut rcode, DESC, 3, HDR, 16, desc_flags::NEXT, 4);
    emit_write_desc(
        &mut rcode,
        DESC,
        4,
        BUF,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        5,
    );
    emit_write_desc(&mut rcode, DESC, 5, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut rcode, 5, AVAIL);
    rcode.push(addi(6, 0, 3));
    rcode.push(sh(6, 5, 6));
    rcode.push(addi(6, 0, 2));
    rcode.push(sh(6, 5, 2));
    rcode.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut rcode, 5, ST);
    rcode.push(lbu(21, 5, 0));
    rcode.push(addi(6, 0, i32::from(req_status::IOERR)));
    let r_fail2 = rcode.len();
    rcode.push(0);
    emit_exit(&mut rcode, 0);
    let r_fail_dst = rcode.len();
    rcode[r_fail1] = bne(20, 6, ((r_fail_dst - r_fail1) * 4) as i32);
    rcode[r_fail2] = bne(21, 6, ((r_fail_dst - r_fail2) * 4) as i32);
    emit_exit(&mut rcode, 8);
    let r_bytes = elf::elf_with_code(&rcode, 0, true, false, 0x10000);
    std::fs::write(&reader_elf, &r_bytes).unwrap();

    // Run 2 (--disk-ro): verifies persisted "PERS" and read-only write rejection!
    let run2 = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .args([
            "run",
            reader_elf.to_str().unwrap(),
            "--disk",
            disk_path.to_str().unwrap(),
            "--disk-ro",
        ])
        .output()
        .unwrap();
    assert!(
        run2.status.success(),
        "run 2 (--disk-ro) failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run2.stdout),
        String::from_utf8_lossy(&run2.stderr)
    );
    let after_ro = std::fs::read(&disk_path).unwrap();
    assert_eq!(&after_ro[0..4], b"PERS");

    let _ = std::fs::remove_file(&disk_path);
    let _ = std::fs::remove_file(&bad_disk);
    let _ = std::fs::remove_file(&writer_elf);
    let _ = std::fs::remove_file(&reader_elf);
}

fn load_u64(code: &mut Vec<u32>, rd: u32, tmp: u32, value: u64) {
    load_u32(code, rd, value >> 32);
    code.push(slli(rd, rd, 32));
    load_u32(code, tmp, value & 0xFFFF_FFFF);
    // or rd, rd, tmp
    code.push((tmp << 20) | (rd << 15) | (0b110 << 12) | (rd << 7) | 0x33);
}

#[test]
fn virtio_blk_queue_error_delivers_config_change_irq_over_plic_and_resets_cleanly() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let mut bus = SystemBus::new(ram.clone(), uart, BASE, 0x10000);
    let dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
    bus.set_virtio_blk(dev);

    let write_mmio = |bus: &mut SystemBus, paddr: u64, value: u32| {
        let bytes = value.to_le_bytes();
        let req = PhysicalRequest::data_write(paddr, PhysicalWidth::Word, &bytes).unwrap();
        bus.transact(&req).unwrap();
    };
    let read_mmio = |bus: &mut SystemBus, paddr: u64| -> u32 {
        let req = PhysicalRequest::data_read(paddr, PhysicalWidth::Word).unwrap();
        let resp = bus.transact(&req).unwrap();
        u32::from_le_bytes(resp.read_bytes().unwrap().try_into().unwrap())
    };

    // Enable PLIC source 8 for context 0.
    let plic_prio = SYSTEM_BUS_PLIC_BASE + u64::from(SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE) * 4;
    let plic_enable = SYSTEM_BUS_PLIC_BASE + 0x2000;
    let plic_threshold = SYSTEM_BUS_PLIC_BASE + 0x20_0000;
    let plic_claim = SYSTEM_BUS_PLIC_BASE + 0x20_0004;
    write_mmio(&mut bus, plic_prio, 1);
    write_mmio(
        &mut bus,
        plic_enable,
        1u32 << SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
    );
    write_mmio(&mut bus, plic_threshold, 0);

    let desc_pa = BASE + 0x2000;
    let avail_pa = BASE + 0x3000;
    let bad_used_pa = 0xFFFF_0000u64; // unmapped

    // Standard modern v2 handshake.
    let v = SYSTEM_BUS_VIRTIO_BLK_BASE;
    write_mmio(&mut bus, v + reg_offset::STATUS, 0);
    write_mmio(&mut bus, v + reg_offset::STATUS, status_bits::ACKNOWLEDGE);
    write_mmio(
        &mut bus,
        v + reg_offset::STATUS,
        status_bits::ACKNOWLEDGE | status_bits::DRIVER,
    );
    write_mmio(&mut bus, v + reg_offset::DRIVER_FEATURES_SEL, 1);
    write_mmio(&mut bus, v + reg_offset::DRIVER_FEATURES, 1);
    write_mmio(
        &mut bus,
        v + reg_offset::STATUS,
        status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK,
    );
    write_mmio(&mut bus, v + reg_offset::QUEUE_SEL, 0);
    write_mmio(&mut bus, v + reg_offset::QUEUE_NUM, 16);
    write_mmio(&mut bus, v + reg_offset::QUEUE_DESC_LOW, desc_pa as u32);
    write_mmio(
        &mut bus,
        v + reg_offset::QUEUE_DESC_HIGH,
        (desc_pa >> 32) as u32,
    );
    write_mmio(&mut bus, v + reg_offset::QUEUE_DRIVER_LOW, avail_pa as u32);
    write_mmio(
        &mut bus,
        v + reg_offset::QUEUE_DRIVER_HIGH,
        (avail_pa >> 32) as u32,
    );
    write_mmio(
        &mut bus,
        v + reg_offset::QUEUE_DEVICE_LOW,
        bad_used_pa as u32,
    );
    write_mmio(
        &mut bus,
        v + reg_offset::QUEUE_DEVICE_HIGH,
        (bad_used_pa >> 32) as u32,
    );
    write_mmio(&mut bus, v + reg_offset::QUEUE_READY, 1);
    write_mmio(
        &mut bus,
        v + reg_offset::STATUS,
        status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK,
    );

    // Seed avail ring with VIRTQ_AVAIL_F_NO_INTERRUPT (flags = 1) and 1 FLUSH request.
    {
        let mut r = ram.lock().unwrap();
        let hdr_off = 0x4000u64;
        let st_off = 0x5000u64;
        r.write_word(hdr_off, req_type::FLUSH).unwrap();
        // desc 0: header
        r.write_dword(0x2000, BASE + hdr_off).unwrap();
        r.write_word(0x2008, 16).unwrap();
        r.write_half(0x200C, desc_flags::NEXT).unwrap();
        r.write_half(0x200E, 1).unwrap();
        // desc 1: status
        r.write_dword(0x2010, BASE + st_off).unwrap();
        r.write_word(0x2018, 1).unwrap();
        r.write_half(0x201C, desc_flags::WRITE).unwrap();
        r.write_half(0x201E, 0).unwrap();
        // avail: flags=1 (NO_INTERRUPT), idx=1, ring[0]=0
        r.write_half(0x3000, 1).unwrap();
        r.write_half(0x3002, 1).unwrap();
        r.write_half(0x3004, 0).unwrap();
    }

    // Trigger QueueNotify -> ring write to bad_used_pa fails -> DEVICE_NEEDS_RESET + CONFIG_CHANGE IRQ!
    write_mmio(&mut bus, v + reg_offset::QUEUE_NOTIFY, 0);
    assert_ne!(
        read_mmio(&mut bus, v + reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );
    assert_eq!(
        read_mmio(&mut bus, v + reg_offset::INTERRUPT_STATUS),
        irq_bits::CONFIG_CHANGE_NOTIFICATION
    );
    assert_eq!(
        read_mmio(&mut bus, plic_claim),
        SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
        "CONFIG_CHANGE_NOTIFICATION must raise PLIC source 8 even with VIRTQ_AVAIL_F_NO_INTERRUPT"
    );

    // Non-zero status write must retain DEVICE_NEEDS_RESET.
    write_mmio(
        &mut bus,
        v + reg_offset::STATUS,
        status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK,
    );
    assert_ne!(
        read_mmio(&mut bus, v + reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );

    // Ack config-change interrupt + complete PLIC -> line deasserts cleanly.
    write_mmio(
        &mut bus,
        v + reg_offset::INTERRUPT_ACK,
        irq_bits::CONFIG_CHANGE_NOTIFICATION,
    );
    write_mmio(&mut bus, plic_claim, SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE);
    assert_eq!(read_mmio(&mut bus, v + reg_offset::INTERRUPT_STATUS), 0);
    assert_eq!(read_mmio(&mut bus, plic_claim), 0);

    // Reset via STATUS = 0 clears DEVICE_NEEDS_RESET.
    write_mmio(&mut bus, v + reg_offset::STATUS, 0);
    assert_eq!(read_mmio(&mut bus, v + reg_offset::STATUS), 0);
}

#[cfg(unix)]
#[test]
fn virtio_blk_disk_ro_fifo_fails_without_hanging() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let pid = std::process::id();
    let fifo_path = std::env::temp_dir().join(format!("ruscv-virtio-fifo-{pid}"));
    let elf_path = std::env::temp_dir().join(format!("ruscv-virtio-fifo-elf-{pid}.elf"));
    let _ = std::fs::remove_file(&fifo_path);
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo should be available on Unix");
    assert!(mkfifo.success());

    let mut code = Vec::new();
    emit_exit(&mut code, 0);
    std::fs::write(
        &elf_path,
        elf::elf_with_code(&code, 0, true, false, 0x10000),
    )
    .unwrap();

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
        .args([
            "run",
            elf_path.to_str().unwrap(),
            "--disk",
            fifo_path.to_str().unwrap(),
            "--disk-ro",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&fifo_path);
            let _ = std::fs::remove_file(&elf_path);
            panic!("ruscv-sim hung opening a FIFO with --disk-ro");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(&fifo_path);
    let _ = std::fs::remove_file(&elf_path);

    assert!(!status.success());
    assert_ne!(status.code(), Some(101));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a regular file"),
        "expected regular-file rejection on FIFO, got stderr: {stderr}"
    );
}

struct DmiTrackingRamTarget {
    inner: ZeroDelayRam,
    watched_offset: u64,
    dmi_grants: AtomicUsize,
    b_transport_watched_reads: AtomicUsize,
}

impl DmiTrackingRamTarget {
    fn new(watched_offset: u64) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            watched_offset,
            dmi_grants: AtomicUsize::new(0),
            b_transport_watched_reads: AtomicUsize::new(0),
        }
    }

    fn dmi_grants(&self) -> usize {
        self.dmi_grants.load(Ordering::SeqCst)
    }

    fn b_transport_watched_reads(&self) -> usize {
        self.b_transport_watched_reads.load(Ordering::SeqCst)
    }
}

impl BlockingTarget for DmiTrackingRamTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }

    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        if transaction.address() == self.watched_offset
            && transaction.command() == BlockingCommand::Read
            && transaction.atomic_extension_mut().is_none()
        {
            self.b_transport_watched_reads
                .fetch_add(1, Ordering::SeqCst);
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
        let resp = self.inner.get_direct_mem_ptr(query);
        if matches!(resp, BlockingDirectMemResponse::Granted(_)) {
            self.dmi_grants.fetch_add(1, Ordering::SeqCst);
        }
        resp
    }

    fn register_direct_mem_invalidator(&self, invalidator: BlockingDirectMemInvalidator) {
        self.inner.register_direct_mem_invalidator(invalidator);
    }
}

#[test]
fn virtio_blk_tlm_dmi_observes_dma_and_distinguishes_overlapping_vs_disjoint_lr_sc() {
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const ST: u64 = BASE + 0x6000;
    const DMA_BUF: u64 = BASE + 0x7000;
    const DISJOINT: u64 = BASE + 0x8000;
    const MAGIC: u64 = 0x1122_3344_5566_7788;
    const DISJOINT_VAL: u64 = 0xCAFE_BABE_DEAD_BEEF;

    let mut disk = vec![0u8; SECTOR_SIZE];
    disk[0..8].copy_from_slice(&MAGIC.to_le_bytes());

    let mut main = Vec::new();
    // 1. Warm DMI grant on DMA_BUF page via an initial load (b_transport -> DMI grant),
    //    followed by a second load that hits the cached DMI grant.
    load_u32(&mut main, 15, DMA_BUF);
    main.push(ld(5, 15, 0));
    main.push(ld(6, 15, 0));

    // 2. Initialize VirtIO-blk and prepare IN request writing 512 bytes into DMA_BUF.
    emit_virtio_init(&mut main, DESC, AVAIL, USED);
    load_u32(&mut main, 5, HDR);
    main.push(sw(0, 5, 0)); // req_type::IN
    main.push(sw(0, 5, 4));
    main.push(sd(0, 5, 8));
    emit_write_desc(&mut main, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut main,
        DESC,
        1,
        DMA_BUF,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut main, DESC, 2, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut main, 5, AVAIL);
    main.push(sh(0, 5, 4)); // ring[0] = 0
    main.push(sh(0, 5, 6)); // ring[1] = 0 (reused for second DMA)
    main.push(addi(6, 0, 1));
    main.push(sh(6, 5, 2)); // avail.idx = 1

    // 3. Overlapping LR.D on DMA_BUF -> DMA into DMA_BUF -> SC.D MUST FAIL (x17 != 0).
    main.push(lr_d(16, 15));
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut main, 5, USED);
    main.push(lhu(6, 5, 2));
    main.push(beq(6, 0, -4));
    main.push(sc_d(17, 16, 15));

    // 4. Read DMA_BUF through the cached DMI grant -> MUST observe MAGIC in x18!
    main.push(ld(18, 15, 0));

    // 5. Disjoint LR.D on DISJOINT (outside DMA_BUF 0x7000..0x7200) ->
    //    second DMA into DMA_BUF -> SC.D MUST SUCCEED (x19 == 0)!
    load_u32(&mut main, 20, DISJOINT);
    load_u64(&mut main, 21, 22, DISJOINT_VAL);
    load_u32(&mut main, 5, AVAIL);
    main.push(addi(6, 0, 2));
    main.push(sh(6, 5, 2)); // avail.idx = 2
    main.push(lr_d(23, 20));
    main.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut main, 5, USED);
    main.push(addi(7, 0, 2));
    main.push(lhu(6, 5, 2));
    main.push(bne(6, 7, -4));
    main.push(sc_d(19, 21, 20));
    main.push(ld(24, 20, 0));

    emit_exit(&mut main, 0);

    let elf_bytes = elf::elf_with_code(&main, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let target = Arc::new(DmiTrackingRamTarget::new(DMA_BUF));
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.transport = Transport::tlm(target.clone());
    cfg.dmi = true;
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(disk),
        read_only: false,
    });

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    let exit = step_until_tohost(&machine, 10_000);
    assert_eq!(exit, Some(0), "TLM+DMI coherence guest failed");
    let snap = machine.inspect().unwrap();

    assert!(
        target.dmi_grants() > 0,
        "TLM+DMI run must acquire at least one direct-memory grant"
    );
    assert_eq!(
        target.b_transport_watched_reads(),
        1,
        "only the initial warm load should hit b_transport; subsequent and post-DMA loads must hit DMI"
    );
    assert_ne!(
        snap.hart.regs[17], 0,
        "overlapping LR.D/SC.D on DMA_BUF must fail after VirtIO DMA write"
    );
    assert_eq!(
        snap.hart.regs[18], MAGIC,
        "post-DMA load through cached DMI grant must observe DMA-written bytes"
    );
    assert_eq!(
        snap.hart.regs[19], 0,
        "disjoint LR.D/SC.D outside DMA span must succeed across VirtIO DMA write"
    );
    assert_eq!(snap.hart.regs[24], DISJOINT_VAL);
}

#[test]
fn virtio_blk_dma_pte_update_invalidates_sv39_tlb() {
    // 128 KiB RAM: 0x8000_0000..0x8002_0000
    const RAM_SIZE: usize = 0x20000;
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const ST: u64 = BASE + 0x6000;

    const L2_PA: u64 = BASE + 0x10000;
    const L1_PA: u64 = BASE + 0x11000;
    const L0_PA: u64 = BASE + 0x12000;
    const PAGE_A_PA: u64 = BASE + 0x13000;
    const PAGE_B_PA: u64 = BASE + 0x14000;
    // ALIAS_VA maps through L2[2] -> L1[0] -> L0[32] (byte offset 256 inside L0's first 512B).
    const ALIAS_VA: u64 = BASE + 0x20000;
    const VAL_A: u64 = 0x1111_2222_3333_4444;
    const VAL_B: u64 = 0xAAAA_BBBB_CCCC_DDDD;

    const PTE_V: u64 = 1 << 0;
    const PTE_RWAD: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 6) | (1 << 7);
    const PTE_RWXAD: u64 = PTE_RWAD | (1 << 3);
    let make_pte = |pa: u64, flags: u64| -> u64 { ((pa >> 12) << 10) | flags };

    // Build replacement first 512 bytes of L0 on disk sector 0: identical identity map
    // for L0[0..32], except L0[32] (ALIAS_VA) now points to PAGE_B instead of PAGE_A.
    let mut disk = vec![0u8; SECTOR_SIZE];
    for idx in 0..32u64 {
        let pte = make_pte(BASE + idx * 0x1000, PTE_RWXAD);
        let off = (idx as usize) * 8;
        disk[off..off + 8].copy_from_slice(&pte.to_le_bytes());
    }
    let pte_b = make_pte(PAGE_B_PA, PTE_RWAD);
    disk[32 * 8..33 * 8].copy_from_slice(&pte_b.to_le_bytes());

    // Build guest code: M-mode bootstrap switches to S-mode with Sv39 enabled,
    // warms ALIAS_VA (reads VAL_A), overwrites L0[0..512] via VirtIO DMA, then
    // re-reads ALIAS_VA WITHOUT sfence.vma (must observe VAL_B!).
    let mut code = Vec::new();
    // satp = (8 << 60) | (L2_PA >> 12)
    let satp_val = (8u64 << 60) | (L2_PA >> 12);
    load_u64(&mut code, 5, 6, satp_val);
    code.push(csrrw(0, CSR_SATP, 5));
    code.push(SFENCE_VMA);

    // mstatus.MPP = S (01 << 11 = 0x800)
    load_u32(&mut code, 5, 0x800);
    code.push(csrrw(0, CSR_MSTATUS, 5));

    // mepc = s_mode_entry (patched once offset is known)
    let mepc_patch_idx = code.len();
    code.push(0); // lui x5, ...
    code.push(0); // addi x5, x5, ...
    code.push(0); // slli x5, x5, 32
    code.push(0); // srli x5, x5, 32
    code.push(csrrw(0, CSR_MEPC, 5));
    code.push(MRET);

    let s_mode_entry_pa = BASE + (code.len() as u64) * 4;
    let mut patch_buf = Vec::new();
    load_u32(&mut patch_buf, 5, s_mode_entry_pa);
    assert!(patch_buf.len() <= 4);
    for (i, &insn) in patch_buf.iter().enumerate() {
        code[mepc_patch_idx + i] = insn;
    }
    for i in patch_buf.len()..4 {
        code[mepc_patch_idx + i] = addi(0, 0, 0); // nop
    }

    // --- S-mode execution under Sv39 ---
    // 1. Warm Sv39 software TLB for ALIAS_VA -> must read VAL_A into x21.
    load_u32(&mut code, 15, ALIAS_VA);
    code.push(ld(21, 15, 0));

    // 2. Initialize VirtIO-blk (via identity-mapped gigapage L2[0]) and DMA disk sector 0
    //    directly into L0_PA, remapping ALIAS_VA from PAGE_A to PAGE_B!
    emit_virtio_init(&mut code, DESC, AVAIL, USED);
    load_u32(&mut code, 5, HDR);
    code.push(sw(0, 5, 0)); // req_type::IN
    code.push(sw(0, 5, 4));
    code.push(sd(0, 5, 8));
    emit_write_desc(&mut code, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut code,
        DESC,
        1,
        L0_PA,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut code, DESC, 2, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut code, 5, AVAIL);
    code.push(sh(0, 5, 4));
    code.push(addi(6, 0, 1));
    code.push(sh(6, 5, 2));
    code.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    load_u32(&mut code, 5, USED);
    code.push(lhu(6, 5, 2));
    code.push(beq(6, 0, -4));

    // 3. Re-read ALIAS_VA WITHOUT sfence.vma -> DMA write_generation bump must
    //    invalidate the software TLB so x22 observes VAL_B!
    code.push(ld(22, 15, 0));
    emit_exit(&mut code, 0);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, RAM_SIZE);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(disk),
        read_only: false,
    });
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    // Populate initial Sv39 page tables and PAGE_A / PAGE_B data in guest RAM.
    {
        let mem = machine.memory().unwrap();
        let mut r = mem.lock().unwrap();
        // L2[0]: 1 GiB gigapage mapping 0x0000_0000..0x3FFF_FFFF (covers VirtIO MMIO)
        r.write_dword(L2_PA - BASE, make_pte(0, PTE_RWAD)).unwrap();
        // L2[2]: pointer to L1 (covers 0x8000_0000..0xBFFF_FFFF)
        r.write_dword((L2_PA - BASE) + 2 * 8, make_pte(L1_PA, PTE_V))
            .unwrap();
        // L1[0]: pointer to L0 (covers 0x8000_0000..0x801F_FFFF)
        r.write_dword(L1_PA - BASE, make_pte(L0_PA, PTE_V)).unwrap();
        // L0[0..32]: identity map all 32 RAM pages
        for idx in 0..32u64 {
            r.write_dword(
                (L0_PA - BASE) + idx * 8,
                make_pte(BASE + idx * 0x1000, PTE_RWXAD),
            )
            .unwrap();
        }
        // L0[32]: ALIAS_VA -> PAGE_A
        r.write_dword((L0_PA - BASE) + 32 * 8, make_pte(PAGE_A_PA, PTE_RWAD))
            .unwrap();
        // Seed PAGE_A and PAGE_B values
        r.write_dword(PAGE_A_PA - BASE, VAL_A).unwrap();
        r.write_dword(PAGE_B_PA - BASE, VAL_B).unwrap();
    }

    let exit = step_until_tohost(&machine, 10_000);
    assert_eq!(exit, Some(0), "Sv39 DMA PTE coherence guest failed");
    let snap = machine.inspect().unwrap();
    assert_eq!(
        snap.hart.regs[21], VAL_A,
        "initial Sv39 load should warm TLB with PAGE_A"
    );
    assert_eq!(
        snap.hart.regs[22], VAL_B,
        "post-DMA Sv39 load must observe updated PTE pointing to PAGE_B"
    );
}

struct ShortDebugReadRamTarget {
    inner: ZeroDelayRam,
    fail_read_addr: u64,
}

impl ShortDebugReadRamTarget {
    fn new(fail_read_addr: u64) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            fail_read_addr,
        }
    }
}

impl BlockingTarget for ShortDebugReadRamTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }

    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        self.inner.b_transport(transaction);
    }

    fn transport_dbg(&self, transaction: &mut BlockingDebug<'_>) -> usize {
        if transaction.command() == BlockingCommand::Read
            && transaction.address() == self.fail_read_addr
        {
            // Simulate a TLM target returning a short debug read for an in-aperture span.
            return 0;
        }
        self.inner.transport_dbg(transaction)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }
}

#[test]
fn virtio_blk_tlm_short_second_segment_read_leaves_disk_unchanged() {
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const ST: u64 = BASE + 0x6000;
    const SEG1: u64 = BASE + 0x7000;
    const SEG2: u64 = BASE + 0x8000;

    let pid = std::process::id();
    let disk_path = std::env::temp_dir().join(format!("ruscv-virtio-tlm-short-{pid}.img"));
    let initial = vec![0xA5u8; 2 * SECTOR_SIZE];
    std::fs::write(&disk_path, &initial).unwrap();

    let mut code = Vec::new();
    emit_virtio_init(&mut code, DESC, AVAIL, USED);
    // Write distinct marker into SEG1 so any partial disk write would be visible.
    load_u32(&mut code, 5, SEG1);
    load_u32(&mut code, 6, 0xDEAD_BEEF);
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, HDR);
    code.push(addi(6, 0, req_type::OUT as i32));
    code.push(sw(6, 5, 0));
    code.push(sw(0, 5, 4));
    code.push(sd(0, 5, 8));
    emit_write_desc(&mut code, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut code,
        DESC,
        1,
        SEG1,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        2,
    );
    emit_write_desc(
        &mut code,
        DESC,
        2,
        SEG2,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        3,
    );
    emit_write_desc(&mut code, DESC, 3, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut code, 5, AVAIL);
    code.push(sh(0, 5, 4));
    code.push(addi(6, 0, 1));
    code.push(sh(6, 5, 2));
    code.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    emit_exit(&mut code, 0);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let target = Arc::new(ShortDebugReadRamTarget::new(SEG2));
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.transport = Transport::tlm(target);
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::File(disk_path.clone()),
        read_only: false,
    });

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    let mut saw_failed = false;
    for _ in 0..5_000 {
        let turn = machine.step(false).unwrap();
        let failed = matches!(
            turn.hart().outcome,
            ruscv_sim::core::StepOutcome::SimulatorFailure(_)
        );
        let exited = matches!(turn.tohost().map(|s| &s.value), Some(Ok(v)) if (*v & 1) != 0);
        drop(turn);
        if failed {
            saw_failed = true;
            break;
        }
        assert!(
            !exited,
            "short TLM debug read must fail the step, not exit cleanly"
        );
    }
    assert!(
        saw_failed,
        "short TLM debug read on second scatter segment must report a step failure"
    );
    let status = machine.status().unwrap();
    assert!(status.failed);
    assert!(!status.uncertain);

    let after = std::fs::read(&disk_path).unwrap();
    let _ = std::fs::remove_file(&disk_path);
    assert_eq!(
        after, initial,
        "TLM preflight must reject short second-segment debug read before mutating disk"
    );
}

struct ReadOnlyStatusDebugRamTarget {
    inner: ZeroDelayRam,
    ro_status_addr: u64,
}

impl ReadOnlyStatusDebugRamTarget {
    fn new(ro_status_addr: u64) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            ro_status_addr,
        }
    }
}

impl BlockingTarget for ReadOnlyStatusDebugRamTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }

    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        self.inner.b_transport(transaction);
    }

    fn transport_dbg(&self, transaction: &mut BlockingDebug<'_>) -> usize {
        if transaction.command() == BlockingCommand::Write
            && transaction.address() == self.ro_status_addr
            && transaction.len() == 1
        {
            // Accept reads at ro_status_addr, but reject 1-byte status writes.
            return 0;
        }
        self.inner.transport_dbg(transaction)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }
}

#[test]
fn virtio_blk_tlm_unwritable_status_byte_leaves_disk_unchanged() {
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const ST: u64 = BASE + 0x6000;
    const PAYLOAD: u64 = BASE + 0x7000;

    let pid = std::process::id();
    let disk_path = std::env::temp_dir().join(format!("ruscv-virtio-tlm-ro-status-{pid}.img"));
    let initial = vec![0xA5u8; SECTOR_SIZE];
    std::fs::write(&disk_path, &initial).unwrap();

    let mut code = Vec::new();
    emit_virtio_init(&mut code, DESC, AVAIL, USED);
    load_u32(&mut code, 5, PAYLOAD);
    load_u32(&mut code, 6, 0xDEAD_BEEF);
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, HDR);
    code.push(addi(6, 0, req_type::OUT as i32));
    code.push(sw(6, 5, 0));
    code.push(sw(0, 5, 4));
    code.push(sd(0, 5, 8));
    emit_write_desc(&mut code, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut code,
        DESC,
        1,
        PAYLOAD,
        SECTOR_SIZE as u32,
        desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut code, DESC, 2, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut code, 5, AVAIL);
    code.push(sh(0, 5, 4));
    code.push(addi(6, 0, 1));
    code.push(sh(6, 5, 2));
    code.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    emit_exit(&mut code, 0);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let target = Arc::new(ReadOnlyStatusDebugRamTarget::new(ST));
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.transport = Transport::tlm(target);
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::File(disk_path.clone()),
        read_only: false,
    });

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    let mut saw_failed = false;
    for _ in 0..5_000 {
        let turn = machine.step(false).unwrap();
        let failed = matches!(
            turn.hart().outcome,
            ruscv_sim::core::StepOutcome::SimulatorFailure(_)
        );
        let exited = matches!(turn.tohost().map(|s| &s.value), Some(Ok(v)) if (*v & 1) != 0);
        drop(turn);
        if failed {
            saw_failed = true;
            break;
        }
        assert!(
            !exited,
            "unwritable status byte on TLM target must fail the step, not exit cleanly"
        );
    }
    assert!(
        saw_failed,
        "unwritable status byte on TLM target must report a step failure"
    );
    let status = machine.status().unwrap();
    assert!(status.failed);
    assert!(!status.uncertain);

    let after = std::fs::read(&disk_path).unwrap();
    let _ = std::fs::remove_file(&disk_path);
    assert_eq!(
        after, initial,
        "TLM preflight must reject readable-but-unwritable status byte before mutating disk"
    );
}

struct PanickingDebugRamTarget {
    inner: ZeroDelayRam,
    panic_read_addr: u64,
}

impl PanickingDebugRamTarget {
    fn new(panic_read_addr: u64) -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            panic_read_addr,
        }
    }
}

impl BlockingTarget for PanickingDebugRamTarget {
    fn declared_max_delay(&self) -> Femtoseconds {
        self.inner.declared_max_delay()
    }

    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        self.inner.b_transport(transaction);
    }

    fn transport_dbg(&self, transaction: &mut BlockingDebug<'_>) -> usize {
        if transaction.command() == BlockingCommand::Read
            && transaction.address() == self.panic_read_addr
        {
            panic!("simulated TLM target panic during virtio-blk DMA debug read");
        }
        self.inner.transport_dbg(transaction)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }
}

#[test]
fn virtio_blk_tlm_debug_panic_preserves_unknown_completion() {
    const DESC: u64 = BASE + 0x2000;
    const AVAIL: u64 = BASE + 0x3000;
    const USED: u64 = BASE + 0x4000;
    const HDR: u64 = BASE + 0x5000;
    const ST: u64 = BASE + 0x6000;

    let mut code = Vec::new();
    emit_virtio_init(&mut code, DESC, AVAIL, USED);
    load_u32(&mut code, 5, HDR);
    code.push(addi(6, 0, req_type::FLUSH as i32));
    code.push(sw(6, 5, 0));
    emit_write_desc(&mut code, DESC, 0, HDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(&mut code, DESC, 1, ST, 1, desc_flags::WRITE, 0);
    load_u32(&mut code, 5, AVAIL);
    code.push(sh(0, 5, 4));
    code.push(addi(6, 0, 1));
    code.push(sh(6, 5, 2));
    code.push(sw(0, 10, reg_offset::QUEUE_NOTIFY as i32));
    emit_exit(&mut code, 0);

    let elf_bytes = elf::elf_with_code(&code, 0, true, false, 0x10000);
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    let target = Arc::new(PanickingDebugRamTarget::new(AVAIL));
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.transport = Transport::tlm(target);
    cfg.ram_size_override = Some(0x10000);
    cfg.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0u8; SECTOR_SIZE]),
        read_only: false,
    });

    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    let mut saw_uncertain = false;
    for _ in 0..5_000 {
        let turn = machine.step(false).unwrap();
        let uncertain = turn.boundary().uncertain;
        let outcome = turn.hart().outcome.clone();
        drop(turn);
        if uncertain {
            assert!(
                matches!(
                    outcome,
                    ruscv_sim::core::StepOutcome::SimulatorFailure(_)
                ),
                "TLM debug panic during QueueNotify must report SimulatorFailure with uncertain=true, got {outcome:?}"
            );
            saw_uncertain = true;
            break;
        }
        assert!(
            !matches!(
                outcome,
                ruscv_sim::core::StepOutcome::SimulatorFailure(_)
            ),
            "TLM debug panic must mark generation uncertain (Unknown completion), not ordinary Host failure: {outcome:?}"
        );
    }
    assert!(
        saw_uncertain,
        "TLM debug panic during QueueNotify must mark the Machine generation uncertain"
    );
    let status = machine.status().unwrap();
    assert!(status.uncertain);
    assert!(matches!(
        machine.inspect(),
        Err(MachineError::UnknownCompletion)
    ));
}
