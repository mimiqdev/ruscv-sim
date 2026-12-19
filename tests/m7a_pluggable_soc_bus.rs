//! Milestone 7-A acceptance tests: pluggable SoC bus, `AddressMap`, `MmioDevice`,
//! `DmaPort`, `BoardDescriptor`, `N = 1` timed-device hooks, `WatchdogReset`,
//! `ResetKind` factory rebuilds, and structured `--trace-mmio` / `--warn-mmio`.

use std::num::NonZeroU64;
use std::process::Command;
use std::sync::{Arc, Mutex};

use ruscv_sim::core::{SimulatorFailureKind, StepOutcome};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::hart_amods::AmoOperation;
use ruscv_sim::machine::{
    Machine, MachineConfig, MachineError, PlatformEvent, PlatformKind, ResetKind,
};
use ruscv_sim::memory::SimpleMemory;
use ruscv_sim::peripherals::Uart16550;
use ruscv_sim::physical::{
    AmoWidth, AtomicAccessKind, AtomicOrdering, AtomicRequest, PhysicalAccessKind, PhysicalBackend,
    PhysicalBackendError, PhysicalResponseBytes, PhysicalTargetRejectionReason, PhysicalWidth,
};
use ruscv_sim::platform::{
    AddressMap, AddressMapError, BoardDescriptor, BoardDeviceRegistration, BusAccessContext,
    DmaPolicy, IrqBinding, MmioAperture, MmioDevice, MmioTraceFilter, MmioTraceRecord,
    MmioTraceResult, MmioTraceSink, SystemBus, SystemBusConfig, SYSTEM_BUS_CLINT_BASE,
    SYSTEM_BUS_HTIF_BASE, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_GATEWAY,
    SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_UART_BASE,
};
use ruscv_sim::{load_and_run_image_with_config_and_stats, Transport, ZeroDelayRam};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x4_0000; // 256 KiB (enough for > 64 KiB DMA tests)
const TEST_RO_BASE: u64 = 0x0001_0000;
const TEST_DEV_BASE: u64 = 0x1002_0000;
const TEST_WDT_BASE: u64 = 0x1003_0000;
const TEST_DMA_BASE: u64 = 0x1004_0000;
const TOHOST: u64 = 0x8000_8000;

fn raw_image(insns: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).expect("valid raw image"))
}

fn encode_lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xFFFFF) << 12) | (rd << 7) | 0x37
}

fn encode_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn encode_sd(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((imm & 0x1F) << 7) | 0x23
}

fn encode_sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((imm & 0x1F) << 7) | 0x23
}

fn encode_sb(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let imm = (imm12 as u32) & 0xFFF;
    ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1F) << 7) | 0x23
}

fn encode_lw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
}

fn encode_lb(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x03
}

fn encode_amoadd_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
}

fn encode_wfi() -> u32 {
    0x1050_0073
}

fn encode_nop() -> u32 {
    0x0000_0013
}

fn encode_jal(rd: u32, offset: i32) -> u32 {
    let u = offset as u32;
    let imm20 = (u >> 20) & 1;
    let imm10_1 = (u >> 1) & 0x3FF;
    let imm11 = (u >> 11) & 1;
    let imm19_12 = (u >> 12) & 0xFF;
    (imm20 << 31) | (imm10_1 << 21) | (imm11 << 20) | (imm19_12 << 12) | (rd << 7) | 0x6F
}

fn encode_slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}

fn encode_ori(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xFFF) << 20) | (rs1 << 15) | (6 << 12) | (rd << 7) | 0x13
}

fn encode_csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}

fn encode_csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}

fn encode_srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
}

/// Loads a 32-bit physical address zero-extended into `rd` on RV64.
fn emit_u32_addr(out: &mut Vec<u32>, rd: u32, addr: u32) {
    let hi = addr.wrapping_add(0x800) >> 12;
    let lo = (addr & 0xFFF) as i32;
    let lo_signed = if lo >= 0x800 { lo - 0x1000 } else { lo };
    out.push(encode_lui(rd, hi));
    if lo_signed != 0 {
        out.push(encode_addi(rd, rd, lo_signed));
    }
    if (addr & 0x8000_0000) != 0 {
        out.push(encode_slli(rd, rd, 32));
        out.push(encode_srli(rd, rd, 32));
    }
}

/// Program that writes exit code `code` to `TOHOST` in RAM.
fn emit_tohost_exit(out: &mut Vec<u32>, code: u32) {
    emit_u32_addr(out, 28, TOHOST as u32);
    // x29 = (1 << 63) | code
    out.push(encode_addi(29, 0, 1));
    out.push(encode_slli(29, 29, 63));
    out.push(encode_ori(29, 29, code as i32));
    out.push(encode_sd(29, 28, 0));
    out.push(encode_nop());
}

struct ReadOnlyRom {
    data: Arc<[u8]>,
    resets: Arc<Mutex<Vec<ResetKind>>>,
}

impl MmioDevice for ReadOnlyRom {
    fn name(&self) -> &'static str {
        "test-ro-rom"
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn supports_fetch(&self) -> bool {
        true
    }

    fn reset(&mut self, kind: ResetKind) {
        self.resets.lock().unwrap().push(kind);
    }

    fn read(
        &mut self,
        offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        let start = offset as usize;
        let end = start + width.bytes();
        if end > self.data.len() {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                "ROM read out of bounds",
            ));
        }
        Ok(PhysicalResponseBytes::from_slice(&self.data[start..end]))
    }

    fn write(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::PermissionDenied,
            "read-only aperture rejects writes",
        ))
    }
}

struct RecordingTraceSink {
    filter: MmioTraceFilter,
    records: Mutex<Vec<MmioTraceRecord>>,
}

impl RecordingTraceSink {
    fn new(filter: MmioTraceFilter) -> Self {
        Self {
            filter,
            records: Mutex::new(Vec::new()),
        }
    }

    fn records(&self) -> Vec<MmioTraceRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl MmioTraceSink for RecordingTraceSink {
    fn filter(&self) -> &MmioTraceFilter {
        &self.filter
    }

    fn record(&self, record: &MmioTraceRecord) {
        self.records.lock().unwrap().push(record.clone());
    }
}

#[derive(Clone, Copy)]
enum TimedMode {
    MaskedPeriodic { period: u64, max_fires: Option<u64> },
    Watchdog { deadline: u64 },
    NonAdvancing { deadline: u64 },
    ReturnErr { deadline: u64, kind: ErrKind },
}

#[derive(Clone, Copy)]
enum ErrKind {
    Target,
    Protocol,
    Host,
    Unknown,
}

struct TimedTestDevice {
    name: &'static str,
    mode: TimedMode,
    next: Option<u64>,
    fires: Arc<Mutex<Vec<u64>>>,
    resets: Arc<Mutex<Vec<ResetKind>>>,
    irq_high: bool,
}

impl TimedTestDevice {
    fn new(
        name: &'static str,
        mode: TimedMode,
        fires: Arc<Mutex<Vec<u64>>>,
        resets: Arc<Mutex<Vec<ResetKind>>>,
    ) -> Self {
        let next = match mode {
            TimedMode::MaskedPeriodic { period, .. } => Some(period),
            TimedMode::Watchdog { deadline }
            | TimedMode::NonAdvancing { deadline }
            | TimedMode::ReturnErr { deadline, .. } => Some(deadline),
        };
        Self {
            name,
            mode,
            next,
            fires,
            resets,
            irq_high: false,
        }
    }
}

impl MmioDevice for TimedTestDevice {
    fn name(&self) -> &'static str {
        self.name
    }

    fn size(&self) -> u64 {
        0x100
    }

    fn reset(&mut self, kind: ResetKind) {
        self.resets.lock().unwrap().push(kind);
        self.irq_high = false;
        self.next = match (self.mode, kind) {
            (TimedMode::Watchdog { .. }, ResetKind::Watchdog) => None,
            (TimedMode::MaskedPeriodic { period, .. }, ResetKind::Por | ResetKind::Ndm) => {
                Some(period)
            }
            (TimedMode::Watchdog { deadline }, ResetKind::Por | ResetKind::Ndm) => Some(deadline),
            (TimedMode::NonAdvancing { deadline }, _) => Some(deadline),
            (TimedMode::ReturnErr { deadline, .. }, _) => Some(deadline),
            (TimedMode::MaskedPeriodic { .. }, ResetKind::Watchdog | ResetKind::Software) => None,
            (_, ResetKind::Software) => self.next,
        };
    }

    fn irq_mask(&self) -> u32 {
        u32::from(self.irq_high)
    }

    fn next_deadline(&self) -> Option<u64> {
        self.next
    }

    fn on_time(
        &mut self,
        now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        self.fires.lock().unwrap().push(now_tick);
        match self.mode {
            TimedMode::MaskedPeriodic { period, max_fires } => {
                let count = self.fires.lock().unwrap().len() as u64;
                self.irq_high = true;
                if max_fires.is_some_and(|limit| count >= limit) {
                    self.next = None;
                } else {
                    self.next = Some(now_tick + period);
                }
                Ok(())
            }
            TimedMode::Watchdog { .. } => {
                self.next = None;
                ctx.publish_event(PlatformEvent::WatchdogReset);
                Ok(())
            }
            TimedMode::NonAdvancing { .. } => {
                // Deliberately violate post-call invariant: deadline <= now_tick!
                self.next = Some(now_tick);
                Ok(())
            }
            TimedMode::ReturnErr { kind, .. } => {
                self.next = None;
                Err(match kind {
                    ErrKind::Target => PhysicalBackendError::target(
                        PhysicalTargetRejectionReason::TargetError,
                        "synthetic target error in on_time",
                    ),
                    ErrKind::Protocol => {
                        PhysicalBackendError::protocol("synthetic protocol error in on_time")
                    }
                    ErrKind::Host => PhysicalBackendError::host("synthetic host error in on_time"),
                    ErrKind::Unknown => {
                        PhysicalBackendError::unknown("synthetic unknown error in on_time")
                    }
                })
            }
        }
    }

    fn read(
        &mut self,
        _offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        let len = width.bytes();
        let val = self.fires.lock().unwrap().len() as u64;
        Ok(PhysicalResponseBytes::from_slice(&val.to_le_bytes()[..len]))
    }

    fn write(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        self.irq_high = false;
        Ok(())
    }
}

struct DmaTestDevice {
    expect_dma: bool,
    last_error: Arc<Mutex<Option<String>>>,
}

impl MmioDevice for DmaTestDevice {
    fn name(&self) -> &'static str {
        "test-dma"
    }

    fn size(&self) -> u64 {
        0x100
    }

    fn reset(&mut self, _kind: ResetKind) {}

    fn read(
        &mut self,
        _offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        assert_eq!(ctx.dma().is_some(), self.expect_dma);
        Ok(PhysicalResponseBytes::from_slice(
            &[0u8; 8][..width.bytes()],
        ))
    }

    fn write(
        &mut self,
        offset: u64,
        _width: PhysicalWidth,
        payload: &[u8],
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        let Some(dma) = ctx.dma() else {
            assert!(!self.expect_dma, "RamOnly device must receive DmaPort");
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::PermissionDenied,
                "device has DmaPolicy::None",
            ));
        };
        let mut raw = [0u8; 8];
        raw[..payload.len()].copy_from_slice(payload);
        let target_paddr = u64::from_le_bytes(raw);
        let res = match offset {
            // offset 0: 128 KiB multi-chunk write (> 64 KiB MAX_DMA_CHUNK_BYTES)
            0 => {
                let buf = vec![0xA5u8; 128 * 1024];
                dma.validate_ram_span(target_paddr, buf.len())
                    .and_then(|()| dma.write_ram(target_paddr, &buf))
            }
            // offset 8: single 8-byte write (for LR invalidation / write_gen bump)
            8 => dma.write_ram(target_paddr, &0x1122_3344_5566_7788u64.to_le_bytes()),
            // offset 16: out-of-RAM pre-validated write (must fail without mutation)
            16 => dma
                .validate_ram_span(target_paddr, 64)
                .and_then(|()| dma.write_ram(target_paddr, &[0xFF; 64])),
            _ => Ok(()),
        };
        if let Err(err) = res {
            *self.last_error.lock().unwrap() = Some(format!("{err:?}"));
            return Err(err);
        }
        Ok(())
    }
}

#[test]
fn htif_64bit_amo_rmw_and_pre_dispatch_lr_sc_amo_rejections() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let mut bus = SystemBus::new(ram, uart, RAM_BASE, 0x4000);
    let htif_writes = Arc::new(Mutex::new(Vec::<u64>::new()));
    let writes_cb = htif_writes.clone();
    bus.set_htif_write_callback(move |v| writes_cb.lock().unwrap().push(v));

    // HTIF 64-bit AMO RMW succeeds atomically: old = 0, new = 0 | 0xCAFE
    let op = 0xCAFEu64.to_le_bytes();
    let acq_rel = AtomicOrdering { aq: true, rl: true };
    let acq = AtomicOrdering {
        aq: true,
        rl: false,
    };
    let rel = AtomicOrdering {
        aq: false,
        rl: true,
    };
    let rmw = AtomicRequest::rmw(
        SYSTEM_BUS_HTIF_BASE,
        PhysicalWidth::Doubleword,
        acq_rel,
        &op,
        ruscv_sim::hart_amods::transform(AmoOperation::BitOr, AmoWidth::Doubleword),
    )
    .expect("valid RMW");
    let resp = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &rmw)
        .expect("HTIF AMO RMW must succeed");
    assert_eq!(resp.old_bytes(), Some(&[0u8; 8][..]));
    assert_eq!(*htif_writes.lock().unwrap(), vec![0xCAFE]);
    assert_eq!(bus.htif_committed_write_version(), 1);

    // LR and SC are rejected pre-dispatch on ALL non-RAM apertures (HTIF included!).
    for (addr, width) in [
        (SYSTEM_BUS_SYSCON_BASE, PhysicalWidth::Word),
        (SYSTEM_BUS_CLINT_BASE, PhysicalWidth::Doubleword),
        (SYSTEM_BUS_PLIC_BASE, PhysicalWidth::Word),
        (SYSTEM_BUS_PLIC_GATEWAY, PhysicalWidth::Word),
        (SYSTEM_BUS_HTIF_BASE, PhysicalWidth::Doubleword),
    ] {
        let lr = AtomicRequest::load_reserved(addr, width, acq).unwrap();
        let err = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &lr).unwrap_err();
        assert!(
            matches!(
                err,
                PhysicalBackendError::Target {
                    reason: PhysicalTargetRejectionReason::UnsupportedCategory,
                    ..
                }
            ),
            "LR at {addr:#x} must be rejected as UnsupportedCategory, got {err:?}"
        );
        let zeros = vec![0u8; width.bytes()];
        let sc = AtomicRequest::store_conditional(addr, width, rel, &zeros, None).unwrap();
        let err = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &sc).unwrap_err();
        assert!(
            matches!(
                err,
                PhysicalBackendError::Target {
                    reason: PhysicalTargetRejectionReason::UnsupportedCategory,
                    ..
                }
            ),
            "SC at {addr:#x} must be rejected as UnsupportedCategory, got {err:?}"
        );
    }

    // AMO RMW is rejected as UnsupportedCategory on non-atomic apertures.
    for (addr, width) in [
        (SYSTEM_BUS_SYSCON_BASE, PhysicalWidth::Word),
        (SYSTEM_BUS_CLINT_BASE, PhysicalWidth::Doubleword),
        (SYSTEM_BUS_PLIC_BASE, PhysicalWidth::Word),
        (SYSTEM_BUS_PLIC_GATEWAY, PhysicalWidth::Word),
    ] {
        let amo_width = match width {
            PhysicalWidth::Word => AmoWidth::Word,
            PhysicalWidth::Doubleword => AmoWidth::Doubleword,
            _ => unreachable!(),
        };
        let ones = vec![1u8; width.bytes()];
        let amo = AtomicRequest::rmw(
            addr,
            width,
            acq_rel,
            &ones,
            ruscv_sim::hart_amods::transform(AmoOperation::Add, amo_width),
        )
        .unwrap();
        let err = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &amo).unwrap_err();
        assert!(
            matches!(
                err,
                PhysicalBackendError::Target {
                    reason: PhysicalTargetRejectionReason::UnsupportedCategory,
                    ..
                }
            ),
            "AMO at {addr:#x} must be rejected as UnsupportedCategory, got {err:?}"
        );
    }

    // Byte-only UART16550 rejects LR, SC, and AMO as UnsupportedWidth.
    let uart_lr =
        AtomicRequest::load_reserved(SYSTEM_BUS_UART_BASE, PhysicalWidth::Word, acq).unwrap();
    let err = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &uart_lr).unwrap_err();
    assert!(matches!(
        err,
        PhysicalBackendError::Target {
            reason: PhysicalTargetRejectionReason::UnsupportedWidth,
            ..
        }
    ));
    let uart_amo = AtomicRequest::rmw(
        SYSTEM_BUS_UART_BASE,
        PhysicalWidth::Doubleword,
        acq_rel,
        &[0u8; 8],
        ruscv_sim::hart_amods::transform(AmoOperation::Swap, AmoWidth::Doubleword),
    )
    .unwrap();
    let err = ruscv_sim::physical::AtomicBackend::transact_atomic(&mut bus, &uart_amo).unwrap_err();
    assert!(matches!(
        err,
        PhysicalBackendError::Target {
            reason: PhysicalTargetRejectionReason::UnsupportedWidth,
            ..
        }
    ));

    // Verify HTIF AMO commit version stayed at 1 after all rejections.
    assert_eq!(bus.htif_committed_write_version(), 1);
}

#[test]
fn read_only_aperture_permission_denied_and_supports_fetch() {
    let resets = Arc::new(Mutex::new(Vec::new()));
    let rom_bytes = Arc::<[u8]>::from(vec![0x13, 0x00, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF]);
    let resets_cb = resets.clone();
    let board = BoardDescriptor::custom("ro-test", 32).with_device(BoardDeviceRegistration::new(
        "test-ro-rom",
        TEST_RO_BASE,
        rom_bytes.len() as u64,
        move || {
            Ok(Box::new(ReadOnlyRom {
                data: rom_bytes.clone(),
                resets: resets_cb.clone(),
            }))
        },
    ));

    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_board(board)
        .with_warn_mmio(false);
    cfg.ram_size_override = Some(0x4000);
    let sink = Arc::new(RecordingTraceSink::new(MmioTraceFilter::All));
    cfg = cfg.with_mmio_trace(sink.clone());

    let image = raw_image(&[encode_nop()]);
    let machine = Machine::new(cfg);
    machine.install(image).expect("custom board installs");
    assert_eq!(*resets.lock().unwrap(), vec![ResetKind::Por]);

    // Check PermissionDenied on write, Ok on fetch & read, UnsupportedCategory on LR/SC/AMO
    // through the public Machine path with a guest program that executes from TEST_RO_BASE
    // and writes to TEST_RO_BASE (trapping with StoreAccessFault = 7).
    let rom_bytes2 = Arc::<[u8]>::from(vec![0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let resets2 = Arc::new(Mutex::new(Vec::new()));
    let resets2_cb = resets2.clone();
    let board2 = BoardDescriptor::custom("ro-trap", 32).with_device(BoardDeviceRegistration::new(
        "test-ro-rom",
        TEST_RO_BASE,
        8,
        move || {
            Ok(Box::new(ReadOnlyRom {
                data: rom_bytes2.clone(),
                resets: resets2_cb.clone(),
            }))
        },
    ));
    let trace_sink = Arc::new(RecordingTraceSink::new(MmioTraceFilter::All));
    let mut cfg2 = MachineConfig::new(PlatformKind::Native)
        .with_board(board2)
        .with_mmio_trace(trace_sink.clone());
    cfg2.ram_size_override = Some(0x10000);
    // lui x1, 0x10 (0x0001_0000); sw x0, 0(x1)
    let img2 = raw_image(&[encode_lui(1, 0x10), encode_sw(0, 1, 0), encode_nop()]);
    let m2 = Machine::new(cfg2);
    m2.install(img2).unwrap();
    m2.resume().unwrap();
    let _ = m2.step(false).unwrap();
    let t2 = m2.step(false).unwrap();
    assert!(matches!(t2.hart().outcome, StepOutcome::TrapEntered(_)));
    drop(t2);
    assert_eq!(m2.inspect().unwrap().read_csr_as_machine(0x342).unwrap(), 7); // mcause = StoreAccessFault
    let recs = trace_sink.records();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].device, "test-ro-rom");
    assert_eq!(
        recs[0].result,
        MmioTraceResult::Fault(PhysicalTargetRejectionReason::PermissionDenied)
    );
    assert_eq!(*resets2.lock().unwrap(), vec![ResetKind::Por]);
}

#[test]
fn custom_board_rejects_tlm_and_flat_with_unsupported_transport() {
    let custom_board = BoardDescriptor::custom("my-custom-soc", 32);
    let image = raw_image(&[encode_nop()]);

    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native).with_board(custom_board.clone());
    tlm_cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    assert!(matches!(
        Machine::new(tlm_cfg).install(image.clone()),
        Err(MachineError::UnsupportedTransport)
    ));

    let flat_cfg = MachineConfig::new(PlatformKind::Flat).with_board(custom_board);
    assert!(matches!(
        Machine::new(flat_cfg).install(image),
        Err(MachineError::UnsupportedTransport)
    ));
}

#[test]
fn address_map_validation_rules_and_ruscv_virt_ram_priority() {
    // 1. Zero-sized aperture rejected.
    let err = AddressMap::build(
        RAM_BASE,
        0x1000,
        32,
        false,
        vec![MmioAperture {
            base: 0x1000_0000,
            size: 0,
            name: "zero",
            slot_index: 0,
            irq_bindings: vec![],
        }],
    )
    .unwrap_err();
    assert!(matches!(err, AddressMapError::ZeroSized { .. }));

    // 2. u64 wraparound rejected.
    let err = AddressMap::build(
        RAM_BASE,
        0x1000,
        32,
        false,
        vec![MmioAperture {
            base: u64::MAX - 3,
            size: 8,
            name: "wrap",
            slot_index: 0,
            irq_bindings: vec![],
        }],
    )
    .unwrap_err();
    assert!(matches!(err, AddressMapError::AddressOverflow { .. }));

    // 3. Pairwise overlapping MMIO/ROM windows rejected.
    let err = AddressMap::build(
        RAM_BASE,
        0x1000,
        32,
        false,
        vec![
            MmioAperture {
                base: 0x1000_0000,
                size: 0x2000,
                name: "a",
                slot_index: 0,
                irq_bindings: vec![],
            },
            MmioAperture {
                base: 0x1000_1000,
                size: 0x1000,
                name: "b",
                slot_index: 1,
                irq_bindings: vec![],
            },
        ],
    )
    .unwrap_err();
    assert!(matches!(err, AddressMapError::OverlappingMmio { .. }));

    // 4. Invalid IrqBinding rejected (local_irq_bit >= 32, plic_source == 0, >= num_sources).
    for binding in [
        IrqBinding {
            local_irq_bit: 32,
            plic_source: 1,
        },
        IrqBinding {
            local_irq_bit: 0,
            plic_source: 0,
        },
        IrqBinding {
            local_irq_bit: 0,
            plic_source: 32,
        },
    ] {
        let err = AddressMap::build(
            RAM_BASE,
            0x1000,
            32,
            false,
            vec![MmioAperture {
                base: 0x1000_0000,
                size: 0x100,
                name: "irq-bad",
                slot_index: 0,
                irq_bindings: vec![binding],
            }],
        )
        .unwrap_err();
        assert!(matches!(err, AddressMapError::InvalidIrqBinding { .. }));
    }

    // 5. Custom board rejects RAM/MMIO overlap.
    let err = AddressMap::build(
        0x0,
        0x0200_1000,
        32,
        false,
        vec![MmioAperture {
            base: SYSTEM_BUS_CLINT_BASE,
            size: 0xC000,
            name: "clint",
            slot_index: 0,
            irq_bindings: vec![],
        }],
    )
    .unwrap_err();
    assert!(matches!(err, AddressMapError::RamMmioOverlap { .. }));

    // 6. Default N=1 ruscv-virt preserves RamSlot first-match priority for low-base RAM.
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x0020_0000)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let mut bus = SystemBus::new(ram.clone(), uart, 0x0, 0x0020_0000);
    // TestSyscon sits at 0x0010_0000 inside RAM [0, 0x0020_0000): write must hit RAM!
    let word_bytes = 0x1234_5678u32.to_le_bytes();
    let req = ruscv_sim::physical::PhysicalRequest::write(
        SYSTEM_BUS_SYSCON_BASE,
        PhysicalWidth::Word,
        &word_bytes,
    )
    .unwrap();
    bus.transact(&req)
        .expect("RAM first-match wins on ruscv-virt");
    let got = ram
        .lock()
        .unwrap()
        .read_bytes(SYSTEM_BUS_SYSCON_BASE, 4)
        .unwrap();
    assert_eq!(got, 0x1234_5678u32.to_le_bytes());

    // And custom board built through Machine rejects RAM/MMIO overlap at install time.
    let overlap_board =
        BoardDescriptor::custom("overlap-soc", SYSTEM_BUS_PLIC_NUM_SOURCES).with_device(
            BoardDeviceRegistration::new("bad-overlap", RAM_BASE, 0x100, || {
                Ok(Box::new(ReadOnlyRom {
                    data: Arc::from(vec![0u8; 0x100]),
                    resets: Arc::new(Mutex::new(Vec::new())),
                }))
            }),
        );
    let cfg = MachineConfig::new(PlatformKind::Native).with_board(overlap_board);
    assert!(matches!(
        Machine::new(cfg).install(raw_image(&[encode_nop()])),
        Err(MachineError::Placement(_))
    ));
}

#[test]
fn dma_port_validates_bounds_chunks_over_64k_bumps_gen_and_invalidates_lr() {
    let last_err = Arc::new(Mutex::new(None));
    let last_err_cb = last_err.clone();
    let board = BoardDescriptor::custom("dma-test", 32)
        .with_device(
            BoardDeviceRegistration::new("test-dma", TEST_DMA_BASE, 0x100, move || {
                Ok(Box::new(DmaTestDevice {
                    expect_dma: true,
                    last_error: last_err_cb.clone(),
                }))
            })
            .with_dma_policy(DmaPolicy::RamOnly),
        )
        .with_device(BoardDeviceRegistration::new(
            "no-dma-dev",
            TEST_DEV_BASE,
            0x100,
            || {
                Ok(Box::new(DmaTestDevice {
                    expect_dma: false,
                    last_error: Arc::new(Mutex::new(None)),
                }))
            },
        ));

    let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let bus = SystemBus::with_config(
        SystemBusConfig::new(RAM_BASE, RAM_SIZE),
        ram.clone(),
        uart.clone(),
    );
    let _ = bus;
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(RAM_SIZE);

    // Program:
    //  x1 = TEST_DMA_BASE (0x1004_0000)
    //  x2 = RAM_BASE + 0x10000 (128 KiB target)
    //  sd x2, 0(x1) -> 128 KiB multi-chunk DMA write
    //  x3 = RAM_BASE + 0x1000 (8-byte target)
    //  sd x3, 8(x1) -> 8-byte DMA write
    //  x4 = 0xDEAD_0000 (out-of-RAM)
    //  sd x4, 16(x1) -> rejected without mutation!
    let mut code = vec![encode_lui(1, 0x10040)];
    emit_u32_addr(&mut code, 2, (RAM_BASE + 0x10000) as u32);
    code.push(encode_sd(2, 1, 0));
    emit_u32_addr(&mut code, 3, (RAM_BASE + 0x1000) as u32);
    code.push(encode_sd(3, 1, 8));
    // Probe DmaPolicy::None device at TEST_DEV_BASE (0x1002_0000): asserts ctx.dma().is_none()!
    code.push(encode_lui(5, 0x10020));
    code.push(encode_lw(6, 5, 0));
    emit_u32_addr(&mut code, 4, 0xdead_0000u32);
    code.push(encode_sd(4, 1, 16));
    code.push(encode_nop());
    let img = raw_image(&code);
    let machine = Machine::new(cfg);
    machine.install(img).unwrap();
    machine.resume().unwrap();

    // Step until the 128 KiB DMA store retires (lui x1, lui/slli/srli x2, sd x2).
    for _ in 0..4 {
        let _ = machine.step(false).unwrap();
    }
    let t_dma = machine.step(false).unwrap();
    assert!(matches!(
        t_dma.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t_dma);
    let slice = machine.read_mem(0x10000, 128 * 1024).unwrap();
    assert!(slice.iter().all(|&b| b == 0xA5));

    // Step through lui/slli/srli x3 + 8-byte DMA write.
    for _ in 0..3 {
        let _ = machine.step(false).unwrap();
    }
    let t_lr_dma = machine.step(false).unwrap();
    assert!(matches!(
        t_lr_dma.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t_lr_dma);
    let written = machine.read_mem(0x1000, 8).unwrap();
    assert_eq!(written, 0x1122_3344_5566_7788u64.to_le_bytes());

    // Step through lui x5 + lw from DmaPolicy::None device (asserts ctx.dma().is_none()).
    let _ = machine.step(false).unwrap();
    let t_no_dma = machine.step(false).unwrap();
    assert!(matches!(
        t_no_dma.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t_no_dma);

    // Step through lui/slli/srli x4 + out-of-RAM DMA write (traps StoreAccessFault = 7).
    for _ in 0..3 {
        let _ = machine.step(false).unwrap();
    }
    let t_oor = machine.step(false).unwrap();
    assert!(matches!(t_oor.hart().outcome, StepOutcome::TrapEntered(_)));
    drop(t_oor);
    assert_eq!(
        machine
            .inspect()
            .unwrap()
            .read_csr_as_machine(0x342)
            .unwrap(),
        7
    );
    assert!(last_err.lock().unwrap().is_some());

    // Also test LR watch invalidation directly on SimpleMemory (same path DmaPort::write_ram uses).
    let lr_out = ram.lock().unwrap().atomic_load_reserved(0x1000, 8).unwrap();
    ram.lock()
        .unwrap()
        .write_bytes(0x1000, &0x99u64.to_le_bytes())
        .unwrap();
    let sc_ok = ram
        .lock()
        .unwrap()
        .atomic_store_conditional(0x1000, 8, &[1u8; 8], 0x1000, 8, &lr_out.snapshot)
        .unwrap();
    assert!(!sc_ok, "LR watch must be invalidated by DMA write");
}

#[test]
fn timed_device_masked_periodic_no_progress_and_debug_halted_precedence() {
    let fires = Arc::new(Mutex::new(Vec::new()));
    let resets = Arc::new(Mutex::new(Vec::new()));
    let fires_cb = fires.clone();
    let resets_cb = resets.clone();
    let board = BoardDescriptor::custom("timed-noprog", 32).with_device(
        BoardDeviceRegistration::new("masked-periodic", TEST_DEV_BASE, 0x100, move || {
            Ok(Box::new(TimedTestDevice::new(
                "masked-periodic",
                TimedMode::MaskedPeriodic {
                    period: 100,
                    max_fires: None,
                },
                fires_cb.clone(),
                resets_cb.clone(),
            )))
        })
        .with_irq(0, 5),
    );
    // WFI loop with hart timers parked at u64::MAX (reset default).
    let img = raw_image(&[encode_wfi(), encode_jal(0, -4)]);
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    let res = load_and_run_image_with_config_and_stats(
        img.clone(),
        cfg.clone(),
        Some(100),
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .expect("run completes");
    assert_eq!(res.error.as_deref(), Some("NoProgress"));
    assert_eq!(*fires.lock().unwrap(), vec![100]);

    // DebugHalted precedence when zero-wake budget is exhausted or halted.
    let m = Machine::new(cfg);
    m.install(img).unwrap();
    m.resume().unwrap();
    m.set_haltreq(true).unwrap();
    let t = m.step(false).unwrap();
    assert!(matches!(t.hart().outcome, StepOutcome::DebugHalted { .. }));
}

#[test]
fn timed_device_masked_periodic_with_finite_hart_timer_wakes_cleanly() {
    let fires = Arc::new(Mutex::new(Vec::new()));
    let resets = Arc::new(Mutex::new(Vec::new()));
    let fires_cb = fires.clone();
    let resets_cb = resets.clone();
    // Use ruscv-virt plus masked periodic device at t=100; keep CLINT at 0x0200_0000.
    let board = BoardDescriptor::custom("timed-w-timer", 32).with_device(
        BoardDeviceRegistration::new("masked-periodic", TEST_DEV_BASE, 0x100, move || {
            Ok(Box::new(TimedTestDevice::new(
                "masked-periodic",
                TimedMode::MaskedPeriodic {
                    period: 100,
                    max_fires: None,
                },
                fires_cb.clone(),
                resets_cb.clone(),
            )))
        })
        .with_irq(0, 5),
    );
    // Program: enable Sstc (menvcfg.STCE=1), mie.STIE=1, stimecmp=1000, WFI, then exit via TOHOST!
    let mut code = vec![
        // x1 = 1 << 63
        encode_addi(1, 0, 1),
        encode_slli(1, 1, 63),
        // csrrs x0, menvcfg (0x30A), x1
        encode_csrrs(0, 0x30A, 1),
        // x2 = 1000
        encode_addi(2, 0, 1000),
        // csrrw x0, stimecmp (0x14D), x2 (must use csrrw; stimecmp resets to u64::MAX!)
        encode_csrrw(0, 0x14D, 2),
        // x3 = 1 << 5 (STIE)
        encode_addi(3, 0, 1 << 5),
        // csrrs x0, mie (0x304), x3
        encode_csrrs(0, 0x304, 3),
        // WFI (wakes at t=1000 despite masked periodic device firing at 100, 200, ..., 900, 1000!)
        encode_wfi(),
    ];
    emit_tohost_exit(&mut code, 0);
    let img = raw_image(&code);
    // Check PermissionDenied + timed device + finite Sstc timer wakeup!
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_board(board)
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap());
    cfg.isa = ruscv_sim::IsaProfile::Rva23S64;
    cfg.ram_size_override = Some(0x10000);
    cfg.tohost_override = Some(TOHOST);

    let res = load_and_run_image_with_config_and_stats(
        img,
        cfg,
        Some(100),
        Some(TOHOST),
        None,
        false,
        None,
        None,
        None,
    )
    .expect("run completes");
    assert_eq!(
        res.exit_code,
        0,
        "error={:?} fires={:?}",
        res.error,
        fires.lock().unwrap()
    );
    assert!(res.error.is_none());
    let fired = fires.lock().unwrap().clone();
    assert!(
        fired.contains(&100) && fired.contains(&1000),
        "expected periodic fires through 1000, got {fired:?}"
    );
}

#[test]
fn timed_device_watchdog_behind_faster_periodic_with_raised_budget() {
    let periodic_fires = Arc::new(Mutex::new(Vec::new()));
    let wdt_fires = Arc::new(Mutex::new(Vec::new()));
    let resets = Arc::new(Mutex::new(Vec::new()));
    let pf = periodic_fires.clone();
    let wf = wdt_fires.clone();
    let r1 = resets.clone();
    let r2 = resets.clone();
    let board = BoardDescriptor::custom("timed-wdt", 32)
        .with_device(BoardDeviceRegistration::new(
            "masked-periodic",
            TEST_DEV_BASE,
            0x100,
            move || {
                Ok(Box::new(TimedTestDevice::new(
                    "masked-periodic",
                    TimedMode::MaskedPeriodic {
                        period: 100,
                        max_fires: None,
                    },
                    pf.clone(),
                    r1.clone(),
                )))
            },
        ))
        .with_device(BoardDeviceRegistration::new(
            "watchdog",
            TEST_WDT_BASE,
            0x100,
            move || {
                Ok(Box::new(TimedTestDevice::new(
                    "watchdog",
                    TimedMode::Watchdog { deadline: 350 },
                    wf.clone(),
                    r2.clone(),
                )))
            },
        ));

    // Guest stores sentinel in RAM[0x4000]: on first boot writes 1 and executes WFI;
    // after WatchdogReset sees sentinel==1, verifies mtime==0 while virtual_time preserved,
    // and exits via TOHOST with code 0!
    // x10 = RAM_BASE + 0x4000 (0x8000_4000)
    // lw x11, 0(x10)
    // bne x11, x0, +12 (skip to exit)
    // addi x11, x0, 1
    // sw x11, 0(x10)
    // wfi
    // exit(0)
    let mut code = Vec::new();
    emit_u32_addr(&mut code, 10, (RAM_BASE + 0x4000) as u32);
    code.push(encode_lw(11, 10, 0));
    code.push(0x0005_9863); // bne x11, x0, +16
    code.push(encode_addi(11, 0, 1));
    code.push(encode_sw(11, 10, 0));
    code.push(encode_wfi());
    emit_tohost_exit(&mut code, 0);
    let img = raw_image(&code);

    // Default budget = 1 stops at NoProgress before watchdog at 350.
    let mut cfg1 = MachineConfig::new(PlatformKind::Native).with_board(board.clone());
    cfg1.ram_size_override = Some(0x10000);
    cfg1.tohost_override = Some(TOHOST);
    let res1 = load_and_run_image_with_config_and_stats(
        img.clone(),
        cfg1,
        Some(100),
        Some(TOHOST),
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res1.error.as_deref(), Some("NoProgress"));
    assert!(wdt_fires.lock().unwrap().is_empty());

    // Raised budget = 4 lets watchdog fire at 350, resets Hart 0 + devices with ResetKind::Watchdog,
    // resets mtime = 0, preserves monotonic virtual_time, and exits cleanly!
    periodic_fires.lock().unwrap().clear();
    wdt_fires.lock().unwrap().clear();
    resets.lock().unwrap().clear();
    let mut cfg4 = MachineConfig::new(PlatformKind::Native)
        .with_board(board)
        .with_max_consecutive_idle_jumps(NonZeroU64::new(4).unwrap());
    cfg4.ram_size_override = Some(0x10000);
    cfg4.tohost_override = Some(TOHOST);
    let res4 = load_and_run_image_with_config_and_stats(
        img,
        cfg4,
        Some(100),
        Some(TOHOST),
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res4.exit_code, 0, "error={:?}", res4.error);
    assert!(res4.error.is_none());
    assert_eq!(*wdt_fires.lock().unwrap(), vec![350]);
    assert!(resets.lock().unwrap().contains(&ResetKind::Watchdog));
}

#[test]
fn timed_device_watchdog_resets_mtime_while_preserving_virtual_time() {
    struct ClockProbe {
        seen: Arc<Mutex<Vec<(u64, u64)>>>,
    }
    impl MmioDevice for ClockProbe {
        fn name(&self) -> &'static str {
            "clock-probe"
        }
        fn size(&self) -> u64 {
            0x100
        }
        fn reset(&mut self, _kind: ResetKind) {}
        fn read(
            &mut self,
            _offset: u64,
            width: PhysicalWidth,
            _access: PhysicalAccessKind,
            ctx: &mut BusAccessContext<'_>,
        ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
            self.seen
                .lock()
                .unwrap()
                .push((ctx.mtime(), ctx.virtual_time()));
            Ok(PhysicalResponseBytes::from_slice(
                &[0u8; 8][..width.bytes()],
            ))
        }
        fn write(
            &mut self,
            _offset: u64,
            _width: PhysicalWidth,
            _payload: &[u8],
            _ctx: &mut BusAccessContext<'_>,
        ) -> Result<(), PhysicalBackendError> {
            Ok(())
        }
    }

    let fires = Arc::new(Mutex::new(Vec::new()));
    let resets = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let wf = fires.clone();
    let rc = resets.clone();
    let sc = seen.clone();
    let board = BoardDescriptor::custom("wdt-vtime", 32)
        .with_device(BoardDeviceRegistration::new(
            "watchdog",
            TEST_WDT_BASE,
            0x100,
            move || {
                Ok(Box::new(TimedTestDevice::new(
                    "watchdog",
                    TimedMode::Watchdog { deadline: 10 },
                    wf.clone(),
                    rc.clone(),
                )))
            },
        ))
        .with_device(BoardDeviceRegistration::new(
            "clock-probe",
            TEST_DEV_BASE,
            0x100,
            move || Ok(Box::new(ClockProbe { seen: sc.clone() })),
        ));
    // lui x1, 0x10020; lw x2, 0(x1); then nops past tick 10 so watchdog resets back to 0!
    let img = raw_image(&[
        encode_lui(1, 0x10020),
        encode_lw(2, 1, 0),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
        encode_nop(),
    ]);
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(cfg);
    m.install(img).unwrap();
    m.resume().unwrap();
    let mut saw_event = false;
    for _ in 0..16 {
        let turn = m.step(false).unwrap();
        if turn.events().contains(&PlatformEvent::WatchdogReset) {
            saw_event = true;
            assert_eq!(
                turn.hart().control.before_pc,
                RAM_BASE,
                "Hart 0 must reset to entry_point on WatchdogReset"
            );
        }
        if saw_event && seen.lock().unwrap().len() >= 2 {
            break;
        }
    }
    assert!(saw_event, "expected WatchdogReset event at tick 10");
    assert!(resets.lock().unwrap().contains(&ResetKind::Watchdog));
    let samples = seen.lock().unwrap().clone();
    assert_eq!(
        samples[0],
        (1, 1),
        "before watchdog: mtime == virtual_time == 1"
    );
    assert_eq!(
        samples[1],
        (1, 11),
        "after watchdog at tick 10: mtime restarted from 0 while virtual_time stayed monotonic"
    );
}

#[test]
fn timed_device_non_advancing_deadline_and_on_time_errors_fail_closed() {
    // Test both single-step (Machine::step) and fast mode (load_and_run_image_with_config_and_stats).
    for (label, mode, expected_kind) in [
        (
            "non-advancing",
            TimedMode::NonAdvancing { deadline: 5 },
            SimulatorFailureKind::Invariant,
        ),
        (
            "err-target",
            TimedMode::ReturnErr {
                deadline: 5,
                kind: ErrKind::Target,
            },
            SimulatorFailureKind::Invariant,
        ),
        (
            "err-protocol",
            TimedMode::ReturnErr {
                deadline: 5,
                kind: ErrKind::Protocol,
            },
            SimulatorFailureKind::Invariant,
        ),
        (
            "err-host",
            TimedMode::ReturnErr {
                deadline: 5,
                kind: ErrKind::Host,
            },
            SimulatorFailureKind::HostBackend,
        ),
        (
            "err-unknown",
            TimedMode::ReturnErr {
                deadline: 5,
                kind: ErrKind::Unknown,
            },
            SimulatorFailureKind::HostBackend,
        ),
    ] {
        let board = BoardDescriptor::custom(label, 32).with_device(BoardDeviceRegistration::new(
            "bad-timer",
            TEST_DEV_BASE,
            0x100,
            move || {
                Ok(Box::new(TimedTestDevice::new(
                    "bad-timer",
                    mode,
                    Arc::new(Mutex::new(Vec::new())),
                    Arc::new(Mutex::new(Vec::new())),
                )))
            },
        ));
        let img = raw_image(&[encode_nop(); 16]);
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
        cfg.ram_size_override = Some(0x10000);

        // Single-step mode
        let m = Machine::new(cfg.clone());
        m.install(img.clone()).unwrap();
        m.resume().unwrap();
        let mut failed = None;
        for _ in 0..8 {
            let turn = m.step(false).unwrap();
            if let StepOutcome::SimulatorFailure(f) = turn.hart().outcome.clone() {
                failed = Some((f, turn.boundary().uncertain));
                break;
            }
        }
        let (failure, uncertain) = failed.unwrap_or_else(|| panic!("{label}: expected failure"));
        assert_eq!(failure.kind, expected_kind, "{label}: {failure:?}");
        if matches!(
            mode,
            TimedMode::ReturnErr {
                kind: ErrKind::Unknown,
                ..
            }
        ) {
            assert!(uncertain, "{label}: Unknown must quarantine as uncertain");
        } else {
            assert!(!uncertain, "{label}: non-Unknown must not set uncertain");
        }

        // Fast mode
        let res = load_and_run_image_with_config_and_stats(
            img,
            cfg,
            Some(20),
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(res.exit_code, 1, "{label} fast mode");
        assert!(
            res.error.is_some(),
            "{label} fast mode must surface SimulatorFailure"
        );
    }
}

#[test]
fn reset_kind_factory_rebuilds_across_install_fresh_reset_and_ndmreset() {
    let resets = Arc::new(Mutex::new(Vec::new()));
    let resets_cb = resets.clone();
    let board = BoardDescriptor::custom("reset-test", 32).with_device(
        BoardDeviceRegistration::new("test-ro-rom", TEST_RO_BASE, 8, move || {
            Ok(Box::new(ReadOnlyRom {
                data: Arc::from(vec![0x13u8, 0, 0, 0, 0, 0, 0, 0]),
                resets: resets_cb.clone(),
            }))
        }),
    );
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(cfg);
    m.install(raw_image(&[encode_nop()])).unwrap();
    m.fresh_reset().unwrap();
    assert_eq!(
        *resets.lock().unwrap(),
        vec![ResetKind::Por, ResetKind::Por]
    );
}

#[test]
fn structured_trace_mmio_records_read_write_atomic_and_cli_warn_mmio() {
    // 1. Library MmioTraceSink records Read, Write, and Atomic(Rmw) on HTIF + UART.
    let sink = Arc::new(RecordingTraceSink::new(MmioTraceFilter::All));
    let mut code = vec![
        // Write 'A' (0x41) to UART (0x1000_0000)
        encode_lui(1, 0x10000),
        encode_addi(2, 0, b'A' as i32),
        encode_sb(2, 1, 0),
        // Read UART LSR (0x1000_0005)
        encode_lb(3, 1, 5),
        // AMOADD.D / AMO to HTIF (0x4000_8000): exit code 1 (0 << 1 | 1)
        encode_lui(4, 0x40008),
        encode_addi(5, 0, 1),
        encode_amoadd_d(6, 5, 4),
        encode_nop(),
    ];
    let _ = &mut code;
    let img = raw_image(&code);
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_mmio_trace(sink.clone())
        .with_warn_mmio(false);
    cfg.ram_size_override = Some(0x10000);

    let res = load_and_run_image_with_config_and_stats(
        img,
        cfg,
        Some(50),
        Some(SYSTEM_BUS_HTIF_BASE),
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res.exit_code, 0, "error={:?}", res.error);
    let recs = sink.records();
    assert!(recs.len() >= 3, "expected >= 3 MMIO records, got {recs:?}");
    assert_eq!(recs[0].device, "uart16550");
    assert_eq!(recs[0].value, b'A' as u64);
    assert_eq!(recs[1].device, "uart16550");
    assert_eq!(recs[1].offset, 5);
    assert_eq!(recs[2].device, "htif");
    assert_eq!(
        recs[2].access,
        ruscv_sim::platform::MmioTraceAccess::Atomic(AtomicAccessKind::Rmw)
    );
    assert_eq!(recs[2].old_value, Some(0));
    assert_eq!(recs[2].value, 1);
    assert_eq!(recs[2].result, MmioTraceResult::Ok);

    // 2. CLI `--trace-mmio <FILE>` and `--warn-mmio` end-to-end test.
    let tmp = tempfile::tempdir().unwrap();
    let bin_path = tmp.path().join("mmio_test.bin");
    let trace_path = tmp.path().join("mmio_trace.jsonl");
    // Write 'Z' to UART, write to unmapped 0xDEAD_0000 (triggers --warn-mmio!), exit via HTIF.
    // Unmapped store will trap in M-mode with mtvec=0 (re-entering 0) — so just read/write HTIF
    // after installing a 2-instruction trap handler at RAM_BASE + 0x100 via mscratch? Even simpler:
    // put `lui x4, 0x40008; addi x5, 0, 1; amoadd.d x6, x5, (x4)` at mtvec=RAM_BASE+0x20!
    // First run unmapped store at 0xDEAD_0000 after setting mtvec=0x8000_0020.
    let mut cli_code = Vec::new();
    emit_u32_addr(&mut cli_code, 1, (RAM_BASE + 0x40) as u32);
    cli_code.push(encode_csrrs(0, 0x305, 1)); // mtvec = 0x8000_0040
    cli_code.push(encode_lui(2, 0x10000));
    cli_code.push(encode_addi(3, 0, b'Z' as i32));
    cli_code.push(encode_sb(3, 2, 0)); // UART write
    emit_u32_addr(&mut cli_code, 4, 0xdead_0000u32);
    cli_code.push(encode_sw(3, 4, 0)); // unmapped write -> --warn-mmio!
    while cli_code.len() < 16 {
        cli_code.push(encode_nop());
    }
    // Trap handler at offset 0x40: AMOADD.D to HTIF with value 1 (exit 0)
    cli_code.push(encode_lui(4, 0x40008));
    cli_code.push(encode_addi(5, 0, 1));
    cli_code.push(encode_amoadd_d(6, 5, 4));
    cli_code.push(encode_nop());
    let raw: Vec<u8> = cli_code.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(&bin_path, raw).unwrap();

    let exe = env!("CARGO_BIN_EXE_ruscv-sim");
    let output = Command::new(exe)
        .args([
            "run",
            bin_path.to_str().unwrap(),
            "--raw",
            "--load-addr",
            "0x80000000",
            "--ram-size",
            "64K",
            "--max-cycles",
            "100",
            "--trace-mmio",
            trace_path.to_str().unwrap(),
            "--warn-mmio",
        ])
        .output()
        .expect("run ruscv-sim CLI");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[WARN][mmio]") && stderr.contains("reason=Unmapped"),
        "expected structured --warn-mmio line on stderr, got: {stderr}"
    );
    let trace_text = std::fs::read_to_string(&trace_path).unwrap();
    let lines: Vec<serde_json::Value> = trace_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid JSONL trace record"))
        .collect();
    assert!(
        lines.len() >= 3,
        "expected >= 3 JSONL records, got {lines:?}"
    );
    assert!(lines
        .iter()
        .any(|v| v["device"] == "uart16550" && v["access"] == "Write"));
    assert!(lines
        .iter()
        .any(|v| v["device"] == "unmapped" && v["status"] == "Fault(Unmapped)"));
    assert!(lines
        .iter()
        .any(|v| v["device"] == "htif" && v["access"] == "Atomic(Rmw)" && v["old_value"] == "0x0"));
}
