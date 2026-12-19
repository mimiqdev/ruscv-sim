//! Milestone 7-C integration tests:
//! - CLI `--cpus` / `--smp-slice` / `--record-inputs` / `--replay-inputs` validation
//! - OpenSBI v1.9 `BootRegs` / `boot_a2` / `FwDynamicInfo` handoff across all harts
//! - Deterministic native-only input record & replay across repeated multi-hart runs
//! - `N = 1` final non-waking replay input at `t = 100` followed by watchdog / timer at `t = 1000`
//! - Fail-closed header mismatch, transport, and debugger/DMI rejection

use assert_cmd::cargo::cargo_bin_cmd;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::machine::{
    BoardDescriptor, Machine, MachineConfig, MachineError, PlatformKind, SecondaryHartResetPolicy,
};
use ruscv_sim::physical::{
    PhysicalAccessKind, PhysicalBackendError, PhysicalResponseBytes, PhysicalWidth,
};
use ruscv_sim::{
    BoardDeviceRegistration, BootBlob, BootRegs, BusAccessContext, FwDynamicInfo, MmioDevice,
    PlatformEvent, ReplayEvent, ReplayPayload, ResetKind, StepOutcome, Transport, VirtioBlkBackend,
    VirtioBlkConfig, ZeroDelayRam, OPENSBI_FW_DYNAMIC_INFO_MAGIC, OPENSBI_FW_DYNAMIC_INFO_VERSION,
    REPLAY_SOURCE_EXTERNAL_IRQ, REPLAY_SOURCE_UART_RX, SYSTEM_BUS_CLINT_BASE,
    SYSTEM_BUS_CLINT_SIZE, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_SIZE, SYSTEM_BUS_SYSCON_BASE,
    SYSTEM_BUS_SYSCON_SIZE, SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW,
};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x0010_0000; // 1 MiB
const TEST_WATCHDOG_BASE: u64 = 0x1002_0000;
const TEST_WATCHDOG_SIZE: u64 = 0x1000;

fn encode_u32s(insns: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(insns.len() * 4);
    for &i in insns {
        out.extend_from_slice(&i.to_le_bytes());
    }
    out
}

fn raw_image(insns: &[u32]) -> Arc<LoadImage> {
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &encode_u32s(insns)).unwrap())
}

fn wfi() -> u32 {
    0x1050_0073
}

fn nop() -> u32 {
    0x0000_0013
}

/// Write a tiny valid RV64 raw binary to `path` that exits immediately via syscon poweroff (`0x5555`).
fn write_syscon_exit_bin(path: &Path) {
    // lui t0, 0x100      (t0 = 0x0010_0000)
    // lui t1, 0x5        (t1 = 0x5000)
    // addi t1, t1, 0x555 (t1 = 0x5555)
    // sw t1, 0(t0)
    // wfi; j .
    let insns = [
        0x0010_02b7,
        0x0000_5337,
        0x5553_0313,
        0x0062_a023,
        wfi(),
        0x0000_006f,
    ];
    std::fs::write(path, encode_u32s(&insns)).unwrap();
}

#[test]
fn cli_validates_cpus_smp_slice_and_replay_exclusions() {
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("exit.bin");
    write_syscon_exit_bin(&bin);
    let rec = tmp.path().join("rec.jsonl");
    let rep = tmp.path().join("rep.jsonl");

    // Reject --cpus 0 and --cpus 33.
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--cpus", "0"])
        .arg(&bin)
        .assert()
        .code(2);
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--cpus", "33"])
        .arg(&bin)
        .assert()
        .code(2);

    // Reject --cpus > 1 with --transport tlm.
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--cpus", "2", "--transport", "tlm"])
        .arg(&bin)
        .assert()
        .code(2);

    // Reject --smp-slice 0.
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--smp-slice", "0"])
        .arg(&bin)
        .assert()
        .code(2);

    // Reject simultaneous --record-inputs and --replay-inputs.
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--record-inputs"])
        .arg(&rec)
        .arg("--replay-inputs")
        .arg(&rep)
        .arg(&bin)
        .assert()
        .code(2);

    // Reject --record-inputs / --replay-inputs with --transport tlm (with and without --dmi).
    for flag in ["--record-inputs", "--replay-inputs"] {
        let p = if flag == "--record-inputs" {
            &rec
        } else {
            &rep
        };
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--transport", "tlm", flag])
            .arg(p)
            .arg(&bin)
            .assert()
            .code(2);
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--transport", "tlm", "--dmi", flag])
            .arg(p)
            .arg(&bin)
            .assert()
            .code(2);
        // Reject with --rbb-port and --halted.
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--rbb-port", "4444", flag])
            .arg(p)
            .arg(&bin)
            .assert()
            .code(2);
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--rbb-port", "4444", "--halted", flag])
            .arg(p)
            .arg(&bin)
            .assert()
            .code(2);
    }

    // Valid --cpus 4 --smp-slice 16 --record-inputs succeeds and --replay-inputs matches.
    let out1 = cargo_bin_cmd!("ruscv-sim")
        .args([
            "run",
            "--raw",
            "--cpus",
            "4",
            "--smp-slice",
            "16",
            "--record-inputs",
        ])
        .arg(&rec)
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "record run failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let out2 = cargo_bin_cmd!("ruscv-sim")
        .args([
            "run",
            "--raw",
            "--cpus",
            "4",
            "--smp-slice",
            "16",
            "--replay-inputs",
        ])
        .arg(&rec)
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "replay run failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(out1.stdout, out2.stdout);

    // Replay with different --smp-slice fails closed!
    cargo_bin_cmd!("ruscv-sim")
        .args([
            "run",
            "--raw",
            "--cpus",
            "4",
            "--smp-slice",
            "32",
            "--replay-inputs",
        ])
        .arg(&rec)
        .arg(&bin)
        .assert()
        .failure();
}

#[test]
fn fw_dynamic_info_and_boot_regs_seed_every_hart_across_resets() {
    let dtb_paddr = RAM_BASE + 0x0002_0000;
    let info_paddr = RAM_BASE + 0x0003_0000;
    let kernel_paddr = RAM_BASE + 0x0004_0000;

    let info = FwDynamicInfo::new_supervisor(kernel_paddr);
    let bytes = info.to_bytes();
    assert_eq!(bytes.len(), 48);
    assert_eq!(
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        OPENSBI_FW_DYNAMIC_INFO_MAGIC
    );
    assert_eq!(
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        OPENSBI_FW_DYNAMIC_INFO_VERSION
    );
    assert_eq!(
        u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        kernel_paddr
    );
    assert_eq!(u64::from_le_bytes(bytes[24..32].try_into().unwrap()), 1); // S-mode
    assert_eq!(u64::from_le_bytes(bytes[32..40].try_into().unwrap()), 0); // options
    assert_eq!(u64::from_le_bytes(bytes[40..48].try_into().unwrap()), 0); // boot_hart

    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(4)
        .with_boot_a2(Some(info_paddr));
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.boot_regs = Some(BootRegs {
        a0: 99, // overridden to mhartid when num_harts > 1
        a1: dtb_paddr,
    });
    cfg.boot_blobs.push(BootBlob {
        paddr: dtb_paddr,
        bytes: vec![0xd0, 0x0d, 0xfe, 0xed],
    });
    cfg.boot_blobs.push(info.into_boot_blob(info_paddr));

    let m = Machine::new(cfg);
    m.install(raw_image(&[nop(), nop(), wfi()])).unwrap();

    let verify_harts = || {
        let all = m.inspect_all().unwrap();
        assert_eq!(all.len(), 4);
        for (h, insp) in all.iter().enumerate() {
            assert_eq!(insp.hart.regs[10], h as u64, "hart {h} a0 != mhartid");
            assert_eq!(insp.hart.regs[11], dtb_paddr, "hart {h} a1 != dtb_paddr");
            assert_eq!(insp.hart.regs[12], info_paddr, "hart {h} a2 != info_paddr");
        }
        let readback = m.read_mem(info_paddr - RAM_BASE, 48).unwrap();
        assert_eq!(readback, bytes);
    };

    verify_harts();
    m.fresh_reset().unwrap();
    verify_harts();

    // fw_jump style (no boot_a2): a2 == 0, a0 == mhartid, a1 == dtb_paddr.
    let mut cfg_jump = MachineConfig::new(PlatformKind::Native).with_num_harts(4);
    cfg_jump.ram_size_override = Some(RAM_SIZE);
    cfg_jump.boot_regs = Some(BootRegs {
        a0: 0,
        a1: dtb_paddr,
    });
    let m_jump = Machine::new(cfg_jump);
    m_jump.install(raw_image(&[nop()])).unwrap();
    for (h, insp) in m_jump.inspect_all().unwrap().iter().enumerate() {
        assert_eq!(insp.hart.regs[10], h as u64);
        assert_eq!(insp.hart.regs[11], dtb_paddr);
        assert_eq!(insp.hart.regs[12], 0);
    }
}

#[test]
fn replay_is_bit_identical_for_uart_irq_and_fromhost_in_canonical_order() {
    let tmp = TempDir::new().unwrap();
    let rec_path = tmp.path().join("multi.jsonl");

    // Simple 2-hart loop that executes NOPs while recording UartRx,
    // ExternalIrqLevel, and FromhostWrite at deterministic boundaries.
    let insns = [nop(), nop(), nop(), nop(), 0x0000_006f];
    let img = raw_image(&insns);

    let uart_log_rec = Arc::new(Mutex::new(Vec::<u8>::new()));
    let uart_log_rep1 = Arc::new(Mutex::new(Vec::<u8>::new()));
    let uart_log_rep2 = Arc::new(Mutex::new(Vec::<u8>::new()));

    let fromhost_addr = RAM_BASE + 0x0001_0000;
    let make_cfg = |uart: Arc<Mutex<Vec<u8>>>| {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(2)
            .with_smp_slice_turns(NonZeroU64::new(4).unwrap());
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.fromhost_override = Some(fromhost_addr);
        cfg.uart_output = Some(Arc::new(move |b| uart.lock().unwrap().push(b)));
        cfg
    };

    // Record run: inject all 3 input types at specific virtual times.
    let mut cfg_rec = make_cfg(uart_log_rec.clone()).with_record_inputs(&rec_path);
    cfg_rec.boot_regs = Some(BootRegs {
        a0: 0,
        a1: RAM_BASE + 0x0002_0000,
    });
    let m_rec = Machine::new(cfg_rec);
    m_rec.install(img.clone()).unwrap();
    m_rec.resume().unwrap();

    for _ in 0..5 {
        let _ = m_rec.step(false).unwrap();
    }
    m_rec.receive_uart(b'X').unwrap();
    m_rec.set_external_irq(5, true).unwrap();
    m_rec.write_fromhost(0x1234_5678_9abc_def0).unwrap();
    for _ in 0..8 {
        let _ = m_rec.step(false).unwrap();
    }
    m_rec.set_external_irq(5, false).unwrap();
    m_rec.receive_uart(b'Y').unwrap();
    for _ in 0..10 {
        let _ = m_rec.step(false).unwrap();
    }
    let rec_fromhost = m_rec.read_fromhost().unwrap();
    let rec_uart = m_rec.inspect().unwrap().uart;
    let rec_vtime = m_rec.virtual_time().unwrap();
    let rec_harts = m_rec.inspect_all().unwrap();
    assert_eq!(rec_fromhost, 0x1234_5678_9abc_def0);

    // Replay twice and confirm bit-identical state + events.
    for log in [&uart_log_rep1, &uart_log_rep2] {
        let mut cfg_rep = make_cfg(log.clone()).with_replay_inputs(&rec_path);
        cfg_rep.boot_regs = Some(BootRegs {
            a0: 0,
            a1: RAM_BASE + 0x0002_0000,
        });
        let m_rep = Machine::new(cfg_rep);
        m_rep.install(img.clone()).unwrap();
        m_rep.resume().unwrap();
        // Attempting unrecorded live inputs during active replay fails closed.
        assert!(matches!(
            m_rep.receive_uart(b'Z'),
            Err(MachineError::Replay(_))
        ));
        assert!(matches!(
            m_rep.set_external_irq(5, true),
            Err(MachineError::Replay(_))
        ));
        assert!(matches!(
            m_rep.write_fromhost(1),
            Err(MachineError::Replay(_))
        ));

        for _ in 0..23 {
            let _ = m_rep.step(false).unwrap();
        }
        assert_eq!(m_rep.virtual_time().unwrap(), rec_vtime);
        assert_eq!(m_rep.read_fromhost().unwrap(), rec_fromhost);
        assert_eq!(
            m_rep.inspect().unwrap().uart.as_ref().unwrap().rx_fifo,
            rec_uart.as_ref().unwrap().rx_fifo
        );
        let rep_harts = m_rep.inspect_all().unwrap();
        for (a, b) in rec_harts.iter().zip(rep_harts.iter()) {
            assert_eq!(a.hart.pc, b.hart.pc);
            assert_eq!(a.hart.regs, b.hart.regs);
        }
    }

    // Shuffle events in the recorded file at the same timestamp and confirm canonical
    // `(virtual_time, source_id, admission_seq)` sorting replays them in exact order.
    let raw_lines: Vec<String> = std::fs::read_to_string(&rec_path)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(raw_lines.len(), 6); // 1 header + 5 events
    let mut header: serde_json::Value = serde_json::from_str(&raw_lines[0]).unwrap();
    let _ = header.get_mut("header").unwrap();
    let shuffled = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n",
        raw_lines[0], raw_lines[3], raw_lines[2], raw_lines[1], raw_lines[5], raw_lines[4]
    );
    let shuf_path = tmp.path().join("shuffled.jsonl");
    std::fs::write(&shuf_path, shuffled).unwrap();
    let mut cfg_shuf = make_cfg(Arc::new(Mutex::new(Vec::new()))).with_replay_inputs(&shuf_path);
    cfg_shuf.boot_regs = Some(BootRegs {
        a0: 0,
        a1: RAM_BASE + 0x0002_0000,
    });
    let m_shuf = Machine::new(cfg_shuf);
    m_shuf.install(img).unwrap();
    m_shuf.resume().unwrap();
    for _ in 0..23 {
        let _ = m_shuf.step(false).unwrap();
    }
    assert_eq!(m_shuf.read_fromhost().unwrap(), rec_fromhost);
    assert_eq!(
        m_shuf.inspect().unwrap().uart.as_ref().unwrap().rx_fifo,
        rec_uart.as_ref().unwrap().rx_fifo
    );
}

#[test]
fn replay_header_mismatch_transport_and_debugger_apis_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let rec_path = tmp.path().join("hdr.jsonl");
    let img = raw_image(&[nop(), wfi()]);

    let blob_a = BootBlob {
        paddr: RAM_BASE + 0x0002_0000,
        bytes: vec![1, 2, 3, 4],
    };
    let blob_b = BootBlob {
        paddr: RAM_BASE + 0x0002_0000,
        bytes: vec![1, 2, 3, 5],
    };

    let base_cfg = |a2: Option<u64>| {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(2)
            .with_smp_slice_turns(NonZeroU64::new(64).unwrap())
            .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
            .with_boot_a2(a2);
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.boot_blobs.push(blob_a.clone());
        cfg.virtio_blk = Some(VirtioBlkConfig {
            backend: VirtioBlkBackend::Memory(vec![0u8; 512]),
            read_only: false,
        });
        cfg
    };

    // Record baseline with boot_a2 = Some(0x8002_0000).
    let m = Machine::new(base_cfg(Some(RAM_BASE + 0x0002_0000)).with_record_inputs(&rec_path));
    m.install(img.clone()).unwrap();
    // Programmatic debugger/DMI mutators on Machine fail closed during active record.
    assert!(matches!(
        m.set_haltreq_at(0, true),
        Err(MachineError::Replay(_))
    ));
    assert!(matches!(
        m.write_dcsr_at(0, 0),
        Err(MachineError::Replay(_))
    ));
    assert!(matches!(m.debug_resume_at(0), Err(MachineError::Replay(_))));

    // Also verify unindexed mutators fail closed during N=1 record mode.
    let rec_n1 = tmp.path().join("n1.jsonl");
    let m_n1 = Machine::new(MachineConfig::new(PlatformKind::Native).with_record_inputs(&rec_n1));
    m_n1.install(img.clone()).unwrap();
    assert!(matches!(
        m_n1.set_haltreq(true),
        Err(MachineError::Replay(_))
    ));
    assert!(matches!(m_n1.write_dcsr(0), Err(MachineError::Replay(_))));
    assert!(matches!(m_n1.debug_resume(), Err(MachineError::Replay(_))));

    // Simultaneous record + replay fails closed.
    let both = Machine::new(
        base_cfg(Some(RAM_BASE + 0x0002_0000))
            .with_record_inputs(&rec_n1)
            .with_replay_inputs(&rec_path),
    );
    assert!(matches!(
        both.install(img.clone()),
        Err(MachineError::Replay(_))
    ));

    // PlatformKind::Flat and Transport::Tlm (with and without DMI) fail closed.
    let flat = Machine::new(MachineConfig::new(PlatformKind::Flat).with_replay_inputs(&rec_path));
    assert!(matches!(
        flat.install(img.clone()),
        Err(MachineError::UnsupportedTransport)
    ));
    let mut tlm_no_dmi = MachineConfig::new(PlatformKind::Native).with_replay_inputs(&rec_path);
    tlm_no_dmi.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    assert!(matches!(
        Machine::new(tlm_no_dmi).install(img.clone()),
        Err(MachineError::UnsupportedTransport)
    ));
    let mut tlm_dmi = MachineConfig::new(PlatformKind::Native).with_replay_inputs(&rec_path);
    tlm_dmi.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    tlm_dmi.dmi = true;
    assert!(matches!(
        Machine::new(tlm_dmi).install(img.clone()),
        Err(MachineError::UnsupportedTransport)
    ));

    // 1. Identical firmware/blob bytes with differing boot_a2 MUST fail closed!
    let diff_a2 = base_cfg(Some(RAM_BASE + 0x0002_0004)).with_replay_inputs(&rec_path);
    assert!(matches!(
        Machine::new(diff_a2).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("boot_a2")
    ));

    // 2. Differing max_consecutive_idle_jumps.
    let diff_jumps = base_cfg(Some(RAM_BASE + 0x0002_0000))
        .with_max_consecutive_idle_jumps(NonZeroU64::new(2).unwrap())
        .with_replay_inputs(&rec_path);
    assert!(matches!(
        Machine::new(diff_jumps).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("max_consecutive_idle_jumps")
    ));

    // 3. Differing smp_slice_turns.
    let diff_slice = base_cfg(Some(RAM_BASE + 0x0002_0000))
        .with_smp_slice_turns(NonZeroU64::new(32).unwrap())
        .with_replay_inputs(&rec_path);
    assert!(matches!(
        Machine::new(diff_slice).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("smp_slice_turns")
    ));

    // 4. Differing num_harts.
    let diff_harts = base_cfg(Some(RAM_BASE + 0x0002_0000))
        .with_num_harts(4)
        .with_replay_inputs(&rec_path);
    assert!(matches!(
        Machine::new(diff_harts).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("num_harts")
    ));

    // 5. Differing virtio_blk initial disk snapshot.
    let mut diff_disk = base_cfg(Some(RAM_BASE + 0x0002_0000)).with_replay_inputs(&rec_path);
    diff_disk.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0xAA; 512]),
        read_only: false,
    });
    assert!(matches!(
        Machine::new(diff_disk).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("virtio_blk_initial_sha256")
    ));

    // 6. Differing boot blob bytes.
    let mut diff_blob = base_cfg(Some(RAM_BASE + 0x0002_0000)).with_replay_inputs(&rec_path);
    diff_blob.boot_blobs = vec![blob_b];
    assert!(matches!(
        Machine::new(diff_blob).install(img.clone()),
        Err(MachineError::Replay(msg)) if msg.contains("image_and_blob_manifest_sha256")
    ));

    // 7. Differing secondary_hart_reset_policy.
    let diff_policy = base_cfg(Some(RAM_BASE + 0x0002_0000))
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::SecondaryParkedAtReset)
        .with_replay_inputs(&rec_path);
    assert!(matches!(
        Machine::new(diff_policy).install(img),
        Err(MachineError::Replay(msg)) if msg.contains("secondary_hart_reset_policy")
    ));
}

struct WatchdogTestDev {
    deadline: Option<u64>,
    fired: Arc<AtomicBool>,
    fired_at: Arc<AtomicU64>,
}

impl MmioDevice for WatchdogTestDev {
    fn name(&self) -> &'static str {
        "test-watchdog"
    }
    fn size(&self) -> u64 {
        TEST_WATCHDOG_SIZE
    }
    fn reset(&mut self, kind: ResetKind) {
        if kind == ResetKind::Watchdog {
            self.deadline = None;
        }
    }
    fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }
    fn on_time(
        &mut self,
        now_tick: u64,
        ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        self.deadline = None;
        self.fired.store(true, Ordering::SeqCst);
        self.fired_at.store(now_tick, Ordering::SeqCst);
        ctx.publish_event(PlatformEvent::WatchdogReset);
        Ok(())
    }
    fn read(
        &mut self,
        _offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        Ok(PhysicalResponseBytes::from_slice(
            &0u64.to_le_bytes()[..width.bytes()],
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

struct NoopDev(&'static str, u64);
impl MmioDevice for NoopDev {
    fn name(&self) -> &'static str {
        self.0
    }
    fn size(&self) -> u64 {
        self.1
    }
    fn reset(&mut self, _kind: ResetKind) {}
    fn read(
        &mut self,
        _offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        Ok(PhysicalResponseBytes::from_slice(
            &0u64.to_le_bytes()[..width.bytes()],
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

fn watchdog_board(
    deadline: Option<u64>,
    fired: Arc<AtomicBool>,
    fired_at: Arc<AtomicU64>,
) -> BoardDescriptor {
    BoardDescriptor::custom("m7c-watchdog-board", 32)
        .with_device(BoardDeviceRegistration::new(
            "test-syscon",
            SYSTEM_BUS_SYSCON_BASE,
            SYSTEM_BUS_SYSCON_SIZE as u64,
            || {
                Ok(Box::new(NoopDev(
                    "test-syscon",
                    SYSTEM_BUS_SYSCON_SIZE as u64,
                )))
            },
        ))
        .with_device(BoardDeviceRegistration::new(
            "clint",
            SYSTEM_BUS_CLINT_BASE,
            SYSTEM_BUS_CLINT_SIZE as u64,
            || Ok(Box::new(NoopDev("clint", SYSTEM_BUS_CLINT_SIZE as u64))),
        ))
        .with_device(BoardDeviceRegistration::new(
            "plic",
            SYSTEM_BUS_PLIC_BASE,
            SYSTEM_BUS_PLIC_SIZE as u64,
            || Ok(Box::new(NoopDev("plic", SYSTEM_BUS_PLIC_SIZE as u64))),
        ))
        .with_device(BoardDeviceRegistration::new(
            "uart",
            SYSTEM_BUS_UART_BASE,
            SYSTEM_BUS_UART_WINDOW as u64,
            || Ok(Box::new(NoopDev("uart", SYSTEM_BUS_UART_WINDOW as u64))),
        ))
        .with_device(BoardDeviceRegistration::new(
            "test-watchdog",
            TEST_WATCHDOG_BASE,
            TEST_WATCHDOG_SIZE,
            move || {
                Ok(Box::new(WatchdogTestDev {
                    deadline,
                    fired: fired.clone(),
                    fired_at: fired_at.clone(),
                }))
            },
        ))
}

#[test]
fn n1_non_waking_replay_input_at_t100_does_not_spend_device_only_budget_before_watchdog_t1000() {
    let tmp = TempDir::new().unwrap();
    let rec_path = tmp.path().join("wdt_rec.jsonl");
    let rep_path = tmp.path().join("wdt_rep.jsonl");
    let img = raw_image(&[wfi(), 0x0000_006f]); // WFI; j .

    let fired_rec = Arc::new(AtomicBool::new(false));
    let fired_at_rec = Arc::new(AtomicU64::new(0));
    let mut cfg_rec = MachineConfig::new(PlatformKind::Native)
        .with_board(watchdog_board(Some(1000), fired_rec, fired_at_rec))
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
        .with_record_inputs(&rec_path);
    cfg_rec.ram_size_override = Some(RAM_SIZE);
    let m_rec = Machine::new(cfg_rec);
    m_rec.install(img.clone()).unwrap();
    drop(m_rec);

    // Append one non-waking replay input at virtual_time = 100 (`ExternalIrqLevel { source: 2, high: false }`).
    let mut text = std::fs::read_to_string(&rec_path).unwrap();
    let ev = serde_json::json!({
        "kind": "event",
        "event": ReplayEvent {
            virtual_time: 100,
            source_id: REPLAY_SOURCE_EXTERNAL_IRQ,
            admission_seq: 0,
            payload: ReplayPayload::ExternalIrqLevel { source: 2, high: false },
        }
    });
    text.push_str(&ev.to_string());
    text.push('\n');
    std::fs::write(&rep_path, text).unwrap();

    // Execute with max_consecutive_idle_jumps = 1:
    // - Jump 0 -> 100 is non-device-only (pre-admission replay source at t = 100).
    // - Jump 100 -> 1000 fires the watchdog cleanly at t = 1000!
    let fired = Arc::new(AtomicBool::new(false));
    let fired_at = Arc::new(AtomicU64::new(0));
    let mut cfg_rep = MachineConfig::new(PlatformKind::Native)
        .with_board(watchdog_board(Some(1000), fired.clone(), fired_at.clone()))
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
        .with_replay_inputs(&rep_path);
    cfg_rep.ram_size_override = Some(RAM_SIZE);
    let m_rep = Machine::new(cfg_rep);
    m_rep.install(img).unwrap();
    m_rep.resume().unwrap();

    // Step 1 executes WFI (completes turn 0 -> vtime = 1, WfiWaiting).
    let t0 = m_rep.step(false).unwrap();
    assert!(matches!(
        t0.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    drop(t0);

    // Calling settle_wait directly verifies the two-stage jump cleanly:
    // 1. First settle_wait jumps to t = 100 and admits the non-waking replay input.
    let s1 = m_rep.settle_wait().unwrap();
    assert_eq!(s1, ruscv_sim::machine::WaitSettlement::Jumped);
    assert_eq!(m_rep.virtual_time().unwrap(), 100);
    assert!(!fired.load(Ordering::SeqCst));

    // 2. Second settle_wait jumps to t = 1000 and fires WatchdogReset (budget was NOT spent at t = 100)!
    let s2 = m_rep.settle_wait().unwrap();
    assert_eq!(s2, ruscv_sim::machine::WaitSettlement::Jumped);
    assert_eq!(m_rep.virtual_time().unwrap(), 1000);
    assert!(
        fired.load(Ordering::SeqCst),
        "watchdog at t=1000 must fire cleanly after non-waking replay input at t=100"
    );
    assert_eq!(fired_at.load(Ordering::SeqCst), 1000);
    assert_eq!(
        m_rep.mtime().unwrap(),
        0,
        "WatchdogReset must reset mtime to 0"
    );
    // Also verify the full `load_and_run_image_with_config_and_stats` loop
    // (using `Machine::turn()` rather than manual `settle_wait`) fires the watchdog
    // cleanly at t = 1000 after the non-waking replay input at t = 100!
    let fired_loop = Arc::new(AtomicBool::new(false));
    let fired_at_loop = Arc::new(AtomicU64::new(0));
    let mut cfg_loop = MachineConfig::new(PlatformKind::Native)
        .with_board(watchdog_board(
            Some(1000),
            fired_loop.clone(),
            fired_at_loop.clone(),
        ))
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
        .with_replay_inputs(&rep_path);
    cfg_loop.ram_size_override = Some(RAM_SIZE);
    let _res = ruscv_sim::load_and_run_image_with_config_and_stats(
        raw_image(&[wfi(), 0x0000_006f]),
        cfg_loop,
        Some(4),
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(
        fired_loop.load(Ordering::SeqCst),
        "run loop watchdog at t=1000 must fire cleanly after non-waking replay input at t=100"
    );
    assert_eq!(fired_at_loop.load(Ordering::SeqCst), 1000);
}

#[test]
fn n1_non_waking_replay_input_at_t100_followed_by_finite_timer_t1000_wakes_cleanly() {
    let tmp = TempDir::new().unwrap();
    let rec_path = tmp.path().join("timer_rec.jsonl");
    let rep_path = tmp.path().join("timer_rep.jsonl");

    // Set mtimecmp[0] = 1000, enable MTIE (bit 7 in mie), then WFI; nop.
    // lui t0, 0x2004     (t0 = 0x0200_4000 = mtimecmp[0])
    // addi t1, x0, 1000  (t1 = 1000)
    // sd t1, 0(t0)
    // addi t2, x0, 128   (MTIE = 1 << 7)
    // csrs mie, t2
    // wfi
    // nop
    let insns = [
        0x0200_42b7,
        0x3e80_0313,
        0x0062_b023,
        0x0800_0393,
        0x3043_a073,
        wfi(),
        nop(),
    ];
    let img = raw_image(&insns);

    let mut cfg_rec = MachineConfig::new(PlatformKind::Native)
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
        .with_record_inputs(&rec_path);
    cfg_rec.ram_size_override = Some(RAM_SIZE);
    let m_rec = Machine::new(cfg_rec);
    m_rec.install(img.clone()).unwrap();
    drop(m_rec);

    let mut text = std::fs::read_to_string(&rec_path).unwrap();
    let ev = serde_json::json!({
        "kind": "event",
        "event": ReplayEvent {
            virtual_time: 100,
            source_id: REPLAY_SOURCE_UART_RX,
            admission_seq: 0,
            payload: ReplayPayload::UartRx(b'!'),
        }
    });
    text.push_str(&ev.to_string());
    text.push('\n');
    std::fs::write(&rep_path, text).unwrap();

    let mut cfg_rep = MachineConfig::new(PlatformKind::Native)
        .with_max_consecutive_idle_jumps(NonZeroU64::new(1).unwrap())
        .with_replay_inputs(&rep_path);
    cfg_rep.ram_size_override = Some(RAM_SIZE);
    let m_rep = Machine::new(cfg_rep);
    m_rep.install(img).unwrap();
    m_rep.resume().unwrap();

    for _ in 0..6 {
        let _ = m_rep.step(false).unwrap();
    }
    let s1 = m_rep.settle_wait().unwrap();
    assert_eq!(s1, ruscv_sim::machine::WaitSettlement::Jumped);
    assert_eq!(m_rep.virtual_time().unwrap(), 100);
    let s2 = m_rep.settle_wait().unwrap();
    assert_eq!(s2, ruscv_sim::machine::WaitSettlement::Jumped);
    assert_eq!(m_rep.mtime().unwrap(), 1000);
    let wake = m_rep.step(false).unwrap();
    assert!(matches!(
        wake.hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
}

#[test]
fn multi_hart_device_trees_compile_without_warnings() {
    if std::process::Command::new("dtc")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let tmp = TempDir::new().unwrap();
    for dts in [
        "docs/platforms/ruscv-virt-2cpu.dts",
        "docs/platforms/ruscv-virt-4cpu.dts",
    ] {
        let out = tmp.path().join("out.dtb");
        let output = std::process::Command::new("dtc")
            .args(["-I", "dts", "-O", "dtb", "-o"])
            .arg(&out)
            .arg(dts)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "dtc failed for {dts}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "dtc emitted warnings for {dts}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

// ---------------------------------------------------------------------------
// Round 1 review regression tests (P1-1, P1-2, P2-1, P2-5)
// ---------------------------------------------------------------------------

#[test]
fn p1_1_replay_rejects_rvv_subextension_and_vlen_mismatches_both_directions() {
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("exit.bin");
    write_syscon_exit_bin(&bin);

    let rec_plain = tmp.path().join("rvv_plain.jsonl");
    let rec_zvfhmin = tmp.path().join("rvv_zvfhmin.jsonl");

    // Record with --rvv (no zvfhmin, no zvbb, VLEN=128).
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--record-inputs"])
        .arg(&rec_plain)
        .arg(&bin)
        .assert()
        .success();

    // Replay --rvv -> --rvv --zvfhmin must fail closed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--zvfhmin", "--replay-inputs"])
        .arg(&rec_plain)
        .arg(&bin)
        .assert()
        .failure();

    // Replay --rvv -> --rvv --zvbb must fail closed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--zvbb", "--replay-inputs"])
        .arg(&rec_plain)
        .arg(&bin)
        .assert()
        .failure();

    // Replay --rvv -> --rvv --vlen 256 must fail closed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--vlen", "256", "--replay-inputs"])
        .arg(&rec_plain)
        .arg(&bin)
        .assert()
        .failure();

    // Record with --rvv --zvfhmin.
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--zvfhmin", "--record-inputs"])
        .arg(&rec_zvfhmin)
        .arg(&bin)
        .assert()
        .success();

    // Replay --rvv --zvfhmin -> --rvv must fail closed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--rvv", "--replay-inputs"])
        .arg(&rec_zvfhmin)
        .arg(&bin)
        .assert()
        .failure();
}

#[cfg(unix)]
#[test]
fn p1_2_record_inputs_refuses_to_truncate_disk_image_or_aliases_cli_and_library() {
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("exit.bin");
    write_syscon_exit_bin(&bin);

    let disk_path = tmp.path().join("disposable.img");
    let original: Vec<u8> = (0..4096usize)
        .map(|i| (i.wrapping_mul(37) ^ 0xA5) as u8)
        .collect();
    std::fs::write(&disk_path, &original).unwrap();

    let symlink_alias = tmp.path().join("disk_symlink.jsonl");
    std::os::unix::fs::symlink(&disk_path, &symlink_alias).unwrap();

    let hardlink_alias = tmp.path().join("disk_hardlink.jsonl");
    std::fs::hard_link(&disk_path, &hardlink_alias).unwrap();

    // CLI level: direct path, symlink alias, and hardlink alias all fail closed without truncating.
    for target in [&disk_path, &symlink_alias, &hardlink_alias] {
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--disk"])
            .arg(&disk_path)
            .args(["--disk-ro", "--record-inputs"])
            .arg(target)
            .arg(&bin)
            .assert()
            .failure();
        assert_eq!(
            std::fs::read(&disk_path).unwrap(),
            original,
            "CLI --record-inputs modified disk image when targeting {}",
            target.display()
        );
    }

    // CLI level: also refuse aliasing the primary ELF/raw image itself.
    let bin_bytes = std::fs::read(&bin).unwrap();
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--record-inputs"])
        .arg(&bin)
        .arg(&bin)
        .assert()
        .failure();
    assert_eq!(std::fs::read(&bin).unwrap(), bin_bytes);

    // Library level: Machine::install with file-backed VirtioBlk rejects direct, symlink, and hardlink aliases.
    for target in [&disk_path, &symlink_alias, &hardlink_alias] {
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_record_inputs(target);
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.virtio_blk = Some(VirtioBlkConfig {
            backend: VirtioBlkBackend::File(disk_path.clone()),
            read_only: true,
        });
        let m = Machine::new(cfg);
        let err = m.install(raw_image(&[wfi(), 0x0000_006f])).unwrap_err();
        assert!(
            matches!(err, MachineError::Replay(_)),
            "expected MachineError::Replay for {}, got {err:?}",
            target.display()
        );
        assert_eq!(
            std::fs::read(&disk_path).unwrap(),
            original,
            "library install modified disk image when targeting {}",
            target.display()
        );
    }
}

#[test]
fn p2_1_strict_replay_header_keys_and_admission_sequence_validation() {
    let tmp = TempDir::new().unwrap();
    let base_rec = tmp.path().join("base.jsonl");
    let img = raw_image(&[wfi(), 0x0000_006f]);

    let make_rec = || {
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_record_inputs(&base_rec);
        cfg.ram_size_override = Some(RAM_SIZE);
        let m = Machine::new(cfg);
        m.install(img.clone()).unwrap();
        drop(m);
    };
    make_rec();
    let base_header_line = std::fs::read_to_string(&base_rec)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let header_val: serde_json::Value = serde_json::from_str(&base_header_line).unwrap();
    let all_keys: Vec<String> = header_val["header"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(all_keys.len(), 17, "expected all 17 ReplayHeader keys");

    let try_replay = |name: &str, content: &str| -> Result<(), MachineError> {
        let p = tmp.path().join(name);
        std::fs::write(&p, content).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_replay_inputs(&p);
        cfg.ram_size_override = Some(RAM_SIZE);
        let m = Machine::new(cfg);
        m.install(img.clone())
    };

    // Removing ANY of the 17 required header keys (including Option fields) must fail closed.
    for key in &all_keys {
        let mut mutated = header_val.clone();
        mutated["header"].as_object_mut().unwrap().remove(key);
        let line = format!("{}\n", serde_json::to_string(&mutated).unwrap());
        let err = try_replay(&format!("missing_{key}.jsonl"), &line).unwrap_err();
        assert!(
            matches!(err, MachineError::Replay(_)),
            "missing header key '{key}' should fail closed, got {err:?}"
        );
    }

    let make_ev = |vtime: u64, seq: u64, byte: u8| {
        serde_json::json!({
            "kind": "event",
            "event": ReplayEvent {
                virtual_time: vtime,
                source_id: REPLAY_SOURCE_UART_RX,
                admission_seq: seq,
                payload: ReplayPayload::UartRx(byte),
            }
        })
        .to_string()
    };

    // Duplicate admission key (1, 1, 0) must fail closed.
    let dup = format!(
        "{base_header_line}\n{}\n{}\n",
        make_ev(1, 0, b'a'),
        make_ev(1, 0, b'b')
    );
    assert!(matches!(
        try_replay("dup_seq.jsonl", &dup),
        Err(MachineError::Replay(_))
    ));

    // Sequence gap (0, 2) must fail closed.
    let gap = format!(
        "{base_header_line}\n{}\n{}\n",
        make_ev(1, 0, b'a'),
        make_ev(2, 2, b'b')
    );
    assert!(matches!(
        try_replay("gap_seq.jsonl", &gap),
        Err(MachineError::Replay(_))
    ));

    // Non-monotonic timestamp across admission_seq (seq=0 t=200, seq=1 t=100) must fail closed.
    let non_mono = format!(
        "{base_header_line}\n{}\n{}\n",
        make_ev(200, 0, b'a'),
        make_ev(100, 1, b'b')
    );
    assert!(matches!(
        try_replay("non_mono.jsonl", &non_mono),
        Err(MachineError::Replay(_))
    ));

    // Valid shuffled lines (seq=1 t=200 before seq=0 t=100) must still load cleanly!
    let shuffled = format!(
        "{base_header_line}\n{}\n{}\n",
        make_ev(200, 1, b'b'),
        make_ev(100, 0, b'a')
    );
    assert!(
        try_replay("shuffled_valid.jsonl", &shuffled).is_ok(),
        "valid shuffled replay stream with contiguous admission_seq and monotonic virtual_time must load cleanly"
    );
}

// ---------------------------------------------------------------------------
// Round 2 review regression tests (P1-1, P2-2)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn round2_p1_1_record_inputs_rejects_nonexistent_intermediate_parent_aliases() {
    let tmp = TempDir::new().unwrap();
    let bin = tmp.path().join("boot.bin");
    let dtb = tmp.path().join("board.dtb");
    let initrd = tmp.path().join("initrd.cpio");
    let kernel = tmp.path().join("kernel.bin");
    let disk = tmp.path().join("disk.img");

    write_syscon_exit_bin(&bin);
    let bin_orig = std::fs::read(&bin).unwrap();
    let blob_orig: Vec<u8> = (0..4096usize)
        .map(|i| (i.wrapping_mul(29) ^ 0x5A) as u8)
        .collect();
    std::fs::write(&dtb, &blob_orig).unwrap();
    std::fs::write(&initrd, &blob_orig).unwrap();
    std::fs::write(&kernel, &blob_orig).unwrap();
    std::fs::write(&disk, &blob_orig).unwrap();

    let absent_dir = tmp.path().join("absent");
    assert!(!absent_dir.exists());

    // CLI level: nonexistent `absent/../disk` must fail closed without creating `absent/` or truncating `disk`.
    let disk_alias = absent_dir.join("..").join("disk.img");
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--disk"])
        .arg(&disk)
        .args(["--disk-ro", "--record-inputs"])
        .arg(&disk_alias)
        .arg(&bin)
        .assert()
        .failure();
    assert!(
        !absent_dir.exists(),
        "CLI created nonexistent intermediate dir on aliased --record-inputs"
    );
    assert_eq!(std::fs::read(&disk).unwrap(), blob_orig);

    // CLI level: also test `absent/../boot`, `absent/../dtb`, `absent/../initrd`, `absent/../kernel`.
    let cli_cases: [(&str, &std::path::Path, &[u8]); 4] = [
        ("boot", &bin, &bin_orig),
        ("dtb", &dtb, &blob_orig),
        ("initrd", &initrd, &blob_orig),
        ("kernel", &kernel, &blob_orig),
    ];
    for (kind, target, expected_bytes) in cli_cases {
        let alias = absent_dir.join("..").join(target.file_name().unwrap());
        let mut cmd = cargo_bin_cmd!("ruscv-sim");
        cmd.args(["run", "--raw", "--ram-size", "16M"]);
        match kind {
            "boot" => {}
            "dtb" => {
                cmd.args(["--dtb"]).arg(target);
            }
            "initrd" => {
                cmd.args(["--initrd"]).arg(target);
            }
            "kernel" => {
                cmd.args(["--kernel"]).arg(target);
            }
            _ => unreachable!(),
        }
        cmd.args(["--record-inputs"])
            .arg(&alias)
            .arg(&bin)
            .assert()
            .failure();
        assert!(
            !absent_dir.exists(),
            "CLI created absent/ for {kind} alias {}",
            alias.display()
        );
        assert_eq!(
            std::fs::read(target).unwrap(),
            expected_bytes,
            "CLI modified {kind} artifact via {}",
            alias.display()
        );
    }

    // Also test nested `absent/nested/../../disk.img`, `absent/../symlink_to_disk.jsonl`,
    // and `absent/../hard_to_disk.img` (hard link behind nonexistent intermediate dir).
    let symlink_disk = tmp.path().join("symlink_to_disk.jsonl");
    std::os::unix::fs::symlink(&disk, &symlink_disk).unwrap();
    let hardlink_disk = tmp.path().join("hard_to_disk.img");
    std::fs::hard_link(&disk, &hardlink_disk).unwrap();
    for alias in [
        absent_dir
            .join("nested")
            .join("..")
            .join("..")
            .join("disk.img"),
        absent_dir.join("..").join("symlink_to_disk.jsonl"),
        absent_dir.join("..").join("hard_to_disk.img"),
    ] {
        cargo_bin_cmd!("ruscv-sim")
            .args(["run", "--raw", "--disk"])
            .arg(&disk)
            .args(["--disk-ro", "--record-inputs"])
            .arg(&alias)
            .arg(&bin)
            .assert()
            .failure();
        assert!(
            !absent_dir.exists(),
            "CLI created absent/ for alias {}",
            alias.display()
        );
        assert_eq!(std::fs::read(&disk).unwrap(), blob_orig);
    }

    // Library level: Machine::install with file-backed VirtioBlk and `libabsent/../disk.img`
    // as well as `libabsent/../hard_to_disk.img`.
    let lib_absent = tmp.path().join("libabsent");
    for lib_alias in [
        lib_absent.join("..").join("disk.img"),
        lib_absent.join("..").join("hard_to_disk.img"),
    ] {
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_record_inputs(&lib_alias);
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.virtio_blk = Some(VirtioBlkConfig {
            backend: VirtioBlkBackend::File(disk.clone()),
            read_only: true,
        });
        let m = Machine::new(cfg);
        let err = m.install(raw_image(&[wfi(), 0x0000_006f])).unwrap_err();
        assert!(
            matches!(err, MachineError::Replay(_)),
            "expected MachineError::Replay for {}, got {err:?}",
            lib_alias.display()
        );
        assert!(
            !lib_absent.exists(),
            "library install created nonexistent intermediate dir on aliased record_inputs {}",
            lib_alias.display()
        );
        assert_eq!(
            std::fs::read(&disk).unwrap(),
            blob_orig,
            "library install modified disk image via nonexistent intermediate dir alias"
        );
    }
}

#[test]
fn round2_p2_2_replay_rejects_duplicate_json_keys_and_trailing_tokens() {
    let tmp = TempDir::new().unwrap();
    let base_rec = tmp.path().join("base.jsonl");
    let img = raw_image(&[wfi(), 0x0000_006f]);

    {
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_record_inputs(&base_rec);
        cfg.ram_size_override = Some(RAM_SIZE);
        let m = Machine::new(cfg);
        m.install(img.clone()).unwrap();
    }
    let base_header_line = std::fs::read_to_string(&base_rec)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();

    let try_replay = |name: &str, content: &str| -> Result<(), MachineError> {
        let p = tmp.path().join(name);
        std::fs::write(&p, content).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_replay_inputs(&p);
        cfg.ram_size_override = Some(RAM_SIZE);
        Machine::new(cfg).install(img.clone())
    };

    // 1. Header with conflicting duplicate key `"num_harts":4,"num_harts":1`.
    let dup_header = base_header_line.replace("\"num_harts\":1", "\"num_harts\":4,\"num_harts\":1");
    assert_ne!(dup_header, base_header_line);
    let err = try_replay("dup_header_num_harts.jsonl", &format!("{dup_header}\n")).unwrap_err();
    assert!(
        matches!(err, MachineError::Replay(ref msg) if msg.contains("duplicate JSON key")),
        "expected duplicate JSON key error for header, got {err:?}"
    );

    // 2. Event with conflicting duplicate key `"admission_seq":2,"admission_seq":0`.
    let dup_event = format!(
        "{base_header_line}\n{{\"kind\":\"event\",\"event\":{{\"virtual_time\":10,\"source_id\":1,\"admission_seq\":2,\"admission_seq\":0,\"payload\":{{\"UartRx\":65}}}}}}\n"
    );
    let err = try_replay("dup_event_seq.jsonl", &dup_event).unwrap_err();
    assert!(
        matches!(err, MachineError::Replay(ref msg) if msg.contains("duplicate JSON key")),
        "expected duplicate JSON key error for event, got {err:?}"
    );

    // 3. Nested duplicate key inside `payload` object.
    let dup_nested = format!(
        "{base_header_line}\n{{\"kind\":\"event\",\"event\":{{\"virtual_time\":10,\"source_id\":2,\"admission_seq\":0,\"payload\":{{\"ExternalIrqLevel\":{{\"source\":1,\"source\":2,\"high\":true}}}}}}}}\n"
    );
    let err = try_replay("dup_nested_payload.jsonl", &dup_nested).unwrap_err();
    assert!(
        matches!(err, MachineError::Replay(ref msg) if msg.contains("duplicate JSON key")),
        "expected duplicate JSON key error for nested payload, got {err:?}"
    );

    // 4. Trailing token after JSON object must fail closed.
    let trailing = format!("{base_header_line} {{}}\n");
    let err = try_replay("trailing_token.jsonl", &trailing).unwrap_err();
    assert!(
        matches!(err, MachineError::Replay(_)),
        "expected Replay error for trailing token, got {err:?}"
    );

    // 5. Valid shuffled events with unique keys still load cleanly.
    let shuffled = format!(
        "{base_header_line}\n{{\"kind\":\"event\",\"event\":{{\"virtual_time\":20,\"source_id\":1,\"admission_seq\":1,\"payload\":{{\"UartRx\":66}}}}}}\n{{\"kind\":\"event\",\"event\":{{\"virtual_time\":10,\"source_id\":1,\"admission_seq\":0,\"payload\":{{\"UartRx\":65}}}}}}\n"
    );
    assert!(try_replay("shuffled_unique_ok.jsonl", &shuffled).is_ok());
}

#[test]
fn p2_5_fw_dynamic_info_auto_placement_avoids_kernel_while_explicit_collision_fails() {
    let tmp = TempDir::new().unwrap();
    let fw_bin = tmp.path().join("fw.bin");
    let kernel_bin = tmp.path().join("kernel.bin");
    write_syscon_exit_bin(&fw_bin);
    std::fs::write(&kernel_bin, vec![0x13u8; 4096]).unwrap();

    // Exact reviewer repro: 4M RAM with kernel loaded at 0x803ff000 (top page of 4M RAM).
    // Auto-placed fw_dynamic_info must avoid the kernel and succeed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--ram-size", "4M", "--kernel"])
        .arg(&kernel_bin)
        .args(["--kernel-addr", "0x803ff000", "--fw-dynamic-info"])
        .arg(&fw_bin)
        .assert()
        .success();

    // Explicit colliding --boot-a2 0x803ff000 must still fail closed!
    cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--raw", "--ram-size", "4M", "--kernel"])
        .arg(&kernel_bin)
        .args([
            "--kernel-addr",
            "0x803ff000",
            "--fw-dynamic-info",
            "--boot-a2",
            "0x803ff000",
        ])
        .arg(&fw_bin)
        .assert()
        .failure();
}
