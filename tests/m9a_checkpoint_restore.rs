//! Milestone 9-A architectural checkpoint/restore component proofs (ADR-0007 §10).
//!
//! Public Rust API tests: snapshot/container round trips, classification,
//! §9 fail-closed rules, §7 corruption classes, idempotence, effective-config
//! and board predicate behavior, §4.1 request state machine, and drain
//! transparency.

#[allow(dead_code)]
mod common;

use common::public_elf as elf;
use ruscv_sim::blocking::{
    BlockingDeviceTarget, BlockingResponseStatus, BlockingTransaction, DeviceTargets, Transport,
    ZeroDelayRam,
};
use ruscv_sim::core::DebugCause;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::ext::{
    ContextStatusClass, ExtensionClass, ExtensionDescriptor, ExtensionId, ExtensionState,
    IsaExtension, TransactionBudget,
};
use ruscv_sim::machine::{
    BoardDescriptor, CheckpointProgress, CheckpointRequest, CheckpointRequestState,
    CheckpointTrigger, HartLifecycle, Lifecycle, Machine, MachineConfig, MachineError,
    PlatformKind, RestoreHosts, SecondaryHartResetPolicy,
};
use ruscv_sim::peripherals::virtio_blk::VIRTIO_MMIO_SIZE;
use ruscv_sim::physical::{
    PhysicalAccessKind, PhysicalBackendError, PhysicalResponseBytes, PhysicalWidth,
};
use ruscv_sim::platform::{
    BoardDeviceRegistration, BusAccessContext, MmioDevice, ResetKind, REF_SOC_RAM_BASE,
};
use ruscv_sim::snapshot::SnapshotError;
use std::any::Any;
use std::io::Cursor;
use std::sync::Arc;

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x10000;

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}
fn lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x37
}
fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((u & 0x1F) << 7) | 0x23
}
fn jal(rd: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}
fn simple_loop_elf() -> Vec<u8> {
    let code = [addi(1, 1, 1), jal(0, -4)];
    elf::elf_with_placement(&code, 0, BASE, None, RAM_SIZE)
}

fn simple_loop_image() -> Arc<LoadImage> {
    Arc::new(LoadImage::parse(&simple_loop_elf()).unwrap())
}

fn uart_ok_image() -> Arc<LoadImage> {
    let code = [
        lui(10, 0x1_0000), // UART base 0x1000_0000
        addi(11, 0, i32::from(b'O')),
        sb(11, 10, 0),
        addi(11, 0, i32::from(b'K')),
        sb(11, 10, 0),
        addi(11, 0, i32::from(b'\n')),
        sb(11, 10, 0),
        jal(0, -4),
    ];
    Arc::new(LoadImage::parse(&elf::elf_with_placement(&code, 0, BASE, None, RAM_SIZE)).unwrap())
}

fn native_config() -> MachineConfig {
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.tohost_override = Some(BASE + 0x1000);
    config
}

fn install_and_run<I: IntoIterator<Item = u64>>(
    config: MachineConfig,
    image: Arc<LoadImage>,
    steps: I,
) -> Machine {
    let machine = Machine::new(config);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    for _ in steps {
        let turn = machine.step(false).unwrap();
        drop(turn);
    }
    machine
}

fn drain(machine: &Machine) -> ruscv_sim::machine::DrainReport {
    machine.request_quiesce().unwrap();
    machine.try_drain().unwrap()
}

fn checkpoint_bytes(machine: &Machine) -> Vec<u8> {
    drain(machine);
    let mut out = Vec::new();
    machine.checkpoint(&mut out).unwrap();
    out
}

fn parse_header_value(bytes: &[u8]) -> (serde_json::Value, Vec<u8>) {
    let header_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let header: serde_json::Value = serde_json::from_slice(&bytes[16..16 + header_len]).unwrap();
    let payload = bytes[16 + header_len..bytes.len() - 32].to_vec();
    (header, payload)
}

/// Minimal FIPS 180-4 SHA-256 for test container reconstruction.
fn test_sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let (blocks, _) = msg.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn rebuild_container(header: &serde_json::Value, payload: &[u8]) -> Vec<u8> {
    let header_json = serde_json::to_vec(header).unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(b"RSCVCKP1");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(header_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&header_json);
    out.extend_from_slice(payload);
    let trailer = test_sha256(&out);
    out.extend_from_slice(&trailer);
    out
}

fn restore_error(bytes: &[u8]) -> String {
    match Machine::restore(Cursor::new(bytes.to_vec()), RestoreHosts::default()) {
        Ok(_) => panic!("restore unexpectedly succeeded"),
        Err(MachineError::Checkpoint(message)) => message,
        Err(other) => panic!("expected dedicated Checkpoint error, got {other:?}"),
    }
}

#[test]
fn component_roundtrip_idempotence_and_restored_generation() {
    let machine = install_and_run(native_config(), simple_loop_image(), 0..7);
    let checkpoint = checkpoint_bytes(&machine);
    let summary = {
        let mut out = Vec::new();
        let summary = machine.checkpoint(&mut out).unwrap();
        assert_eq!(summary.bytes_written, out.len());
        summary
    };
    assert_eq!(summary.deferral_steps, 0);

    let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
        .unwrap_or_else(|error| panic!("restore failed: {error}"));
    let status = restored.status().unwrap();
    assert_eq!(status.lifecycle, Lifecycle::DrainComplete);
    assert_eq!(status.generation, 1);
    assert_eq!(
        restored.hart_counters().unwrap(),
        machine.hart_counters().unwrap()
    );
    assert_eq!(restored.mtime().unwrap(), machine.mtime().unwrap());
    assert_eq!(
        restored.virtual_time().unwrap(),
        machine.virtual_time().unwrap()
    );
    assert_eq!(
        restored.architectural_digest().unwrap(),
        machine.architectural_digest().unwrap()
    );

    // Idempotence: canonical sections and effective config are identical;
    // only excluded header metadata may differ.
    let (h1, p1) = parse_header_value(&checkpoint);
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h2, p2) = parse_header_value(&again);
    assert!(p1 == p2);
    assert_eq!(h1["sections"], h2["sections"]);
    assert_eq!(h1["image"], h2["image"]);
    assert_eq!(h1["effective_config"], h2["effective_config"]);

    // Continuation equivalence for a few more turns.
    machine.resume().unwrap();
    restored.resume().unwrap();
    for _ in 0..5 {
        let a = machine.step(false).unwrap();
        let b = restored.step(false).unwrap();
        assert_eq!(
            format!("{:?}", a.hart().outcome),
            format!("{:?}", b.hart().outcome)
        );
        drop(a);
        drop(b);
    }
    assert!(
        checkpoint_bytes(&machine) == checkpoint_bytes(&restored),
        "continued checkpoint bytes must match"
    );
}

#[test]
fn non_default_effective_secondary_reset_policy_roundtrips_with_hart_lifecycle() {
    let mut config = native_config();
    config.num_harts = 2;
    config = config.with_board(BoardDescriptor::ruscv_virt());
    // Effective MachineConfig policy differs from the board's declared default.
    config.secondary_hart_reset_policy = SecondaryHartResetPolicy::SecondaryParkedAtReset;
    let machine = install_and_run(config, simple_loop_image(), 0..0);
    let counters = machine.hart_counters().unwrap();
    assert_eq!(counters[0].lifecycle, HartLifecycle::Running);
    assert_eq!(counters[1].lifecycle, HartLifecycle::Parked);
    let checkpoint = checkpoint_bytes(&machine);
    let (header, _) = parse_header_value(&checkpoint);
    assert_eq!(
        header["effective_config"]["secondary_hart_reset_policy"],
        "secondary_parked_at_reset"
    );
    assert_eq!(
        header["effective_config"]["board_secondary_hart_reset_policy"],
        "all_runnable_at_reset"
    );

    let restored =
        Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default()).unwrap();
    assert_eq!(restored.hart_counters().unwrap(), counters);
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h1, p1) = parse_header_value(&checkpoint);
    let (h2, p2) = parse_header_value(&again);
    assert!(p1 == p2, "restored checkpoint sections changed");
    assert_eq!(h1["effective_config"], h2["effective_config"]);
    restored.resume().unwrap();
    let round = restored.step_round(false).unwrap();
    assert_eq!(
        round
            .turns
            .iter()
            .map(|(hart, _)| *hart)
            .collect::<Vec<_>>(),
        vec![0],
        "parked secondary hart must remain parked after restore"
    );
    drop(round);
}

#[test]
fn board_parameter_setters_roundtrip_through_restore() {
    type BoardMutator = (&'static str, Box<dyn Fn(&mut BoardDescriptor, &mut u64)>);
    let cases: Vec<BoardMutator> = vec![
        (
            "reset_vector",
            Box::new(|board, base| {
                board.with_reset_vector_set(Some(*base + 4));
            }),
        ),
        (
            "fixed_ram_base",
            Box::new(|board, base| {
                *base = 0x9000_0000;
                board.with_fixed_ram_base_set(Some(*base));
            }),
        ),
        (
            "boot_rom",
            Box::new(|board, _| {
                board
                    .with_boot_rom_set(Arc::from(&b"rom bytes"[..]))
                    .unwrap();
            }),
        ),
        (
            "boot_flash",
            Box::new(|board, _| {
                board
                    .with_boot_flash_set(Arc::from(&b"flash bytes"[..]))
                    .unwrap();
            }),
        ),
        (
            "boot_straps",
            Box::new(|board, _| {
                board.with_boot_straps_set(0x0123_4567_89AB_CDEF);
            }),
        ),
        (
            "warm_reboot",
            Box::new(|board, _| {
                board.with_warm_reboot_set(true);
            }),
        ),
        (
            "board_secondary_policy",
            Box::new(|board, _| {
                *board = board.clone().with_secondary_hart_reset_policy(
                    SecondaryHartResetPolicy::SecondaryParkedAtReset,
                );
            }),
        ),
        (
            "same_id_virt",
            Box::new(|board, _| {
                board.with_id_set("ruscv-virt");
            }),
        ),
    ];
    for (label, mutate) in cases {
        let mut base = BASE;
        let mut board = BoardDescriptor::ruscv_virt();
        mutate(&mut board, &mut base);
        let image = Arc::new(
            LoadImage::parse(&elf::elf_with_placement(
                &[addi(1, 1, 1), jal(0, -4)],
                0,
                base,
                None,
                RAM_SIZE,
            ))
            .unwrap(),
        );
        let mut config = MachineConfig::new(PlatformKind::Native);
        config.board = board;
        if label == "board_secondary_policy" {
            config.num_harts = 2;
            config.secondary_hart_reset_policy = SecondaryHartResetPolicy::SecondaryParkedAtReset;
        }
        let machine = install_and_run(config, image, 0..0);
        let checkpoint = checkpoint_bytes(&machine);
        let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
            .unwrap_or_else(|error| panic!("{label}: restore failed: {error}"));
        let mut again = Vec::new();
        restored.checkpoint(&mut again).unwrap();
        let (h1, p1) = parse_header_value(&checkpoint);
        let (h2, p2) = parse_header_value(&again);
        assert!(p1 == p2, "{label}: sections changed after restore");
        assert_eq!(
            h1["effective_config"], h2["effective_config"],
            "{label}: effective config changed after restore"
        );
    }

    // ruscv-ref-soc board with BootRom, BootFlash, straps, and its fixed params.
    let boot_rom = Arc::from(&[0x13u8, 0x00, 0x00, 0x00][..]);
    let boot_flash = Arc::from(&[0xAAu8, 0xBB, 0xCC, 0xDD][..]);
    let board = BoardDescriptor::ruscv_ref_soc(boot_rom, Some(boot_flash), 0x55AA).unwrap();
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.board = board;
    config.secondary_hart_reset_policy = SecondaryHartResetPolicy::SecondaryParkedAtReset;
    let image = Arc::new(
        LoadImage::from_raw_binary(
            REF_SOC_RAM_BASE,
            REF_SOC_RAM_BASE,
            &[0x13, 0x00, 0x00, 0x00],
        )
        .unwrap(),
    );
    let machine = install_and_run(config, image, 0..0);
    let checkpoint = checkpoint_bytes(&machine);
    let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
        .unwrap_or_else(|error| panic!("ref-soc restore failed: {error}"));
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h1, p1) = parse_header_value(&checkpoint);
    let (h2, p2) = parse_header_value(&again);
    assert!(p1 == p2);
    assert_eq!(h1["effective_config"], h2["effective_config"]);
    assert_eq!(h1["effective_config"]["board_id"], "ruscv-ref-soc");
    assert_eq!(h1["effective_config"]["board_boot_straps"], 0x55AA);
}

trait BoardSetterExt {
    fn with_reset_vector_set(&mut self, v: Option<u64>);
    fn with_fixed_ram_base_set(&mut self, v: Option<u64>);
    fn with_boot_rom_set(&mut self, v: Arc<[u8]>) -> Result<(), String>;
    fn with_boot_flash_set(&mut self, v: Arc<[u8]>) -> Result<(), String>;
    fn with_boot_straps_set(&mut self, v: u64);
    fn with_warm_reboot_set(&mut self, v: bool);
    fn with_id_set(&mut self, v: &str);
}
impl BoardSetterExt for BoardDescriptor {
    fn with_reset_vector_set(&mut self, v: Option<u64>) {
        *self = self.clone().with_reset_vector(v);
    }
    fn with_fixed_ram_base_set(&mut self, v: Option<u64>) {
        *self = self.clone().with_fixed_ram_base(v);
    }
    fn with_boot_rom_set(&mut self, v: Arc<[u8]>) -> Result<(), String> {
        *self = self.clone().with_boot_rom(v)?;
        Ok(())
    }
    fn with_boot_flash_set(&mut self, v: Arc<[u8]>) -> Result<(), String> {
        *self = self.clone().with_boot_flash(v)?;
        Ok(())
    }
    fn with_boot_straps_set(&mut self, v: u64) {
        *self = self.clone().with_boot_straps(v);
    }
    fn with_warm_reboot_set(&mut self, v: bool) {
        *self = self.clone().with_warm_reboot_on_syscon_reset(v);
    }
    fn with_id_set(&mut self, v: &str) {
        *self = self.clone().with_id(v);
    }
}

#[derive(Debug)]
struct DefaultHookState;

impl ExtensionState for DefaultHookState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(Self)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Debug)]
struct CallerExtension {
    descriptor: ExtensionDescriptor,
}

impl CallerExtension {
    fn new() -> Self {
        Self {
            descriptor: ExtensionDescriptor {
                id: ExtensionId::new("caller_custom", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![],
                csrs: vec![],
                has_state: true,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: false,
                budget: TransactionBudget::ZERO,
            },
        }
    }
}

impl IsaExtension for CallerExtension {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.descriptor
    }
    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(DefaultHookState)
    }
}

struct DefaultHookDevice;

impl MmioDevice for DefaultHookDevice {
    fn name(&self) -> &'static str {
        "default-hook-device"
    }
    fn size(&self) -> u64 {
        4
    }
    fn reset(&mut self, _kind: ResetKind) {}
    fn read(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        Ok(PhysicalResponseBytes::from_slice(&[0; 4]))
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

fn assert_checkpoint_refused(config: MachineConfig, image: Arc<LoadImage>, needle: &str) {
    let machine = Machine::new(config);
    machine.install(image).unwrap();
    drain(&machine);
    let mut out = Vec::new();
    let error = machine.checkpoint(&mut out).unwrap_err();
    assert!(
        matches!(error, MachineError::Checkpoint(_)),
        "expected dedicated Checkpoint error, got {error:?}"
    );
    assert!(
        error.to_string().to_lowercase().contains(needle),
        "expected error containing {needle:?}, got: {error}"
    );
    assert!(
        out.is_empty(),
        "a refused checkpoint must write no partial output"
    );
}

#[test]
fn custom_board_and_caller_extension_refused() {
    // Custom board descriptor.
    let mut config = native_config();
    config.board = BoardDescriptor::custom("my-custom-soc", 32);
    assert_checkpoint_refused(config, simple_loop_image(), "exact built-in");

    // Built-in board plus with_device (both built-in flags cleared).
    let mut config = native_config();
    config.board = BoardDescriptor::ruscv_virt().with_device(BoardDeviceRegistration::new(
        "custom-dev",
        0x3000_0000,
        4,
        || Ok(Box::new(DefaultHookDevice)),
    ));
    assert_checkpoint_refused(config, simple_loop_image(), "exact built-in");

    // Built-in board plus with_id (registration-changing path).
    let mut config = native_config();
    config.board = BoardDescriptor::ruscv_virt().with_id("custom-id");
    assert_checkpoint_refused(config, simple_loop_image(), "exact built-in");

    // Caller-defined extension with the default ExtensionState hook.
    let mut config = native_config();
    config.extensions.push(Arc::new(CallerExtension::new()));
    let machine = Machine::new(config);
    machine.install(simple_loop_image()).unwrap();
    drain(&machine);
    let mut out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(out.is_empty());
    // The default hook itself reports "not checkpointable".
    let state = DefaultHookState;
    assert!(matches!(
        state.snapshot_state(),
        Err(SnapshotError::NotCheckpointable)
    ));
    let mut device = DefaultHookDevice;
    assert!(matches!(
        MmioDevice::snapshot_state(&device),
        Err(SnapshotError::NotCheckpointable)
    ));
    let _ = MmioDevice::restore_state(&mut device, 1, &[]);
}

struct HostDeviceTarget;

impl BlockingDeviceTarget for HostDeviceTarget {
    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        transaction.set_status(BlockingResponseStatus::Ok);
    }
    fn receive(&self, _byte: u8) {}
    fn transport_reset(&self) -> bool {
        true
    }
}

#[test]
fn tlm_dmi_quantum_and_host_device_targets_fail_closed() {
    // TLM transport.
    let mut config = native_config();
    config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    assert_checkpoint_refused(config, simple_loop_image(), "tlm");

    // TLM + DMI.
    let mut config = native_config();
    config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    config.dmi = true;
    assert_checkpoint_refused(config, simple_loop_image(), "dmi");

    // Non-zero quantum.
    let mut config = native_config();
    config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    config.quantum = 1;
    assert_checkpoint_refused(config, simple_loop_image(), "quantum");

    // External device target / DevicePath composition.
    let mut config = native_config();
    config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    config.devices = DeviceTargets::with_uart(Arc::new(HostDeviceTarget));
    assert_checkpoint_refused(config, simple_loop_image(), "device-target");
}

#[test]
fn active_record_replay_halted_and_debug_mode_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let record_path = dir.path().join("inputs.jsonl");
    let mut config = native_config();
    config.record_inputs = Some(record_path.clone());
    let image = simple_loop_image();
    let machine = Machine::new(config.clone());
    machine.install(image.clone()).unwrap();
    drain(&machine);
    let mut out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(out.is_empty());
    assert!(record_path.exists());

    let mut replay_config = native_config();
    replay_config.replay_inputs = Some(record_path);
    let machine = Machine::new(replay_config);
    machine.install(image.clone()).unwrap();
    drain(&machine);
    let mut out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(out.is_empty());

    // --halted / pending halt request.
    let machine = Machine::new(native_config());
    machine.install(image.clone()).unwrap();
    machine.set_haltreq(true).unwrap();
    drain(&machine);
    let mut out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(out.is_empty());

    // Hart actually entered Debug Mode.
    let machine = Machine::new(native_config());
    machine.install(image).unwrap();
    machine.set_haltreq(true).unwrap();
    machine.resume().unwrap();
    let turn = machine.step(false).unwrap();
    assert!(matches!(
        turn.hart().outcome,
        ruscv_sim::core::StepOutcome::DebugHalted {
            cause: DebugCause::HaltReq,
            ..
        }
    ));
    drop(turn);
    drain(&machine);
    let mut out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(out.is_empty());
}

#[test]
fn restore_fail_closed_for_every_corruption_class() {
    let machine = install_and_run(native_config(), simple_loop_image(), 0..4);
    let valid = checkpoint_bytes(&machine);
    let (header, payload) = parse_header_value(&valid);

    // Truncated container.
    let truncated = valid[..40].to_vec();
    assert!(restore_error(&truncated)
        .to_lowercase()
        .contains("truncated"));

    // Flipped section byte (with a valid container SHA-256 trailer, isolating
    // the per-section digest check).
    let mut flipped_payload = payload.clone();
    flipped_payload[0] ^= 0x5A;
    let flipped = rebuild_container(&header, &flipped_payload);
    let message = restore_error(&flipped);
    assert!(
        message.to_lowercase().contains("sha-256 mismatch"),
        "{message}"
    );

    // Wrong container trailer.
    let mut bad_trailer = valid.clone();
    let last = bad_trailer.len() - 1;
    bad_trailer[last] ^= 0xFF;
    assert!(restore_error(&bad_trailer)
        .to_lowercase()
        .contains("trailer"));

    // Unknown section tag.
    let mut unknown_header = header.clone();
    unknown_header["sections"][1]["tag"] = serde_json::Value::String("unknown.section".into());
    let unknown = rebuild_container(&unknown_header, &payload);
    assert!(restore_error(&unknown).contains("unknown checkpoint section"));

    // Missing required section (with the payload correspondingly shortened).
    let mut missing_header = header.clone();
    let first_len = missing_header["sections"][0]["length"].as_u64().unwrap() as usize;
    missing_header["sections"].as_array_mut().unwrap().remove(0);
    let missing_payload = payload[first_len..].to_vec();
    let missing = rebuild_container(&missing_header, &missing_payload);
    assert!(restore_error(&missing).contains("missing checkpoint section"));

    // Extra unknown section appended to an otherwise complete container.
    let extra_bytes = vec![0xA5u8; 16];
    let extra_sha: String = test_sha256(&extra_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut extra_section_header = header.clone();
    extra_section_header["sections"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "tag": "unknown.extra",
            "schema_version": 1,
            "length": extra_bytes.len() as u64,
            "sha256": extra_sha,
        }));
    let mut extra_section_payload = payload.clone();
    extra_section_payload.extend_from_slice(&extra_bytes);
    let extra_section = rebuild_container(&extra_section_header, &extra_section_payload);
    let message = restore_error(&extra_section);
    assert!(
        message.contains("unknown checkpoint section 'unknown.extra'"),
        "{message}"
    );

    // Reordered sections (both table entries and payloads swapped, all
    // digests valid) are non-canonical and must fail closed.
    let len0 = header["sections"][0]["length"].as_u64().unwrap() as usize;
    let len1 = header["sections"][1]["length"].as_u64().unwrap() as usize;
    let mut reordered_header = header.clone();
    reordered_header["sections"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    let mut reordered_payload = payload[len0..len0 + len1].to_vec();
    reordered_payload.extend_from_slice(&payload[..len0]);
    reordered_payload.extend_from_slice(&payload[len0 + len1..]);
    let reordered = rebuild_container(&reordered_header, &reordered_payload);
    let message = restore_error(&reordered);
    assert!(
        message.contains("non-canonical checkpoint section order"),
        "{message}"
    );

    // Invalid container magic.
    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 0x01;
    assert!(restore_error(&bad_magic).contains("magic"));

    // Unknown container version names both versions.
    let mut bad_version = valid.clone();
    bad_version[8..12].copy_from_slice(&99u32.to_le_bytes());
    let data_end = bad_version.len() - 32;
    let trailer = test_sha256(&bad_version[..data_end]);
    bad_version[data_end..].copy_from_slice(&trailer);
    let message = restore_error(&bad_version);
    assert!(message.contains("99") && message.contains("1"), "{message}");

    // Unknown section schema version names the section and both versions.
    let mut unknown_section_version = header.clone();
    unknown_section_version["sections"][0]["schema_version"] = serde_json::json!(99);
    let unknown_version = rebuild_container(&unknown_section_version, &payload);
    let message = restore_error(&unknown_version);
    assert!(
        message.contains("platform.ram") && message.contains("99") && message.contains("1"),
        "{message}"
    );

    // Configuration conflict: RAM size disagrees with the section.
    let mut conflict_header = header.clone();
    conflict_header["effective_config"]["ram_size"] = serde_json::json!(RAM_SIZE as u64 + 4096);
    let conflict = rebuild_container(&conflict_header, &payload);
    let message = restore_error(&conflict);
    assert!(message.to_lowercase().contains("conflict"), "{message}");

    // Configuration conflict: devices_none cannot be false.
    let mut devices_header = header.clone();
    devices_header["effective_config"]["devices_none"] = serde_json::json!(false);
    let devices_conflict = rebuild_container(&devices_header, &payload);
    let message = restore_error(&devices_conflict);
    assert!(
        message.to_lowercase().contains("device targets")
            || message.to_lowercase().contains("conflict"),
        "{message}"
    );

    // Header unknown JSON field is rejected.
    let mut extra_header = header.clone();
    extra_header["unexpected"] = serde_json::json!(1);
    let extra = rebuild_container(&extra_header, &payload);
    assert!(restore_error(&extra)
        .to_lowercase()
        .contains("malformed checkpoint header"));
}

fn uart_loop_elf() -> Vec<u8> {
    // x1 counter; x2 UART base; write byte x1 to UART each iteration.
    let code = [addi(1, 1, 1), lui(2, 0x10000), sb(1, 2, 0), jal(0, -12)];
    elf::elf_with_placement(&code, 0, BASE, None, RAM_SIZE)
}

#[test]
fn drain_transparency_at_every_boundary_and_checkpoint_equivalence() {
    let image = Arc::new(LoadImage::parse(&uart_loop_elf()).unwrap());
    let steps = 16;
    // Run A: no drain/resume cycles.
    let machine_a = Machine::new(native_config());
    machine_a.install(image.clone()).unwrap();
    machine_a.resume().unwrap();
    let mut events_a = Vec::new();
    for _ in 0..steps {
        let turn = machine_a.step(false).unwrap();
        events_a.extend(turn.events().iter().cloned());
        drop(turn);
    }
    let report = drain(&machine_a);
    events_a.extend(report.events.clone());
    let mut cp_a = Vec::new();
    machine_a.checkpoint(&mut cp_a).unwrap();

    // Run B: request_quiesce + try_drain + resume at every boundary, collecting
    // and delivering drained events identically.
    let machine_b = Machine::new(native_config());
    machine_b.install(image.clone()).unwrap();
    machine_b.resume().unwrap();
    let mut events_b = Vec::new();
    for _ in 0..steps {
        let turn = machine_b.step(false).unwrap();
        events_b.extend(turn.events().iter().cloned());
        drop(turn);
        machine_b.request_quiesce().unwrap();
        let report = machine_b.try_drain().unwrap();
        assert_eq!(report.lifecycle, Lifecycle::DrainComplete);
        events_b.extend(report.events.clone());
        machine_b.resume().unwrap();
    }
    // Checkpoint right after a drain-and-resume cycle.
    machine_b.request_quiesce().unwrap();
    let report = machine_b.try_drain().unwrap();
    events_b.extend(report.events.clone());
    let mut cp_b = Vec::new();
    machine_b.checkpoint(&mut cp_b).unwrap();
    assert_eq!(
        events_a, events_b,
        "drained events must be delivered unchanged"
    );
    assert!(
        cp_a == cp_b,
        "drain/resume at every boundary and checkpoint after it must be byte-identical"
    );
}

#[test]
fn pending_checkpoint_request_explicit_virtual_time_and_uart_triggers() {
    // Explicit request on an already-drained Machine.
    let machine = Machine::new(native_config());
    machine.install(simple_loop_image()).unwrap();
    drain(&machine);
    let mut request = CheckpointRequest::explicit();
    let mut out = Vec::new();
    match machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap()
    {
        CheckpointProgress::Taken { report, summary } => {
            assert_eq!(report.lifecycle, Lifecycle::DrainComplete);
            assert_eq!(summary.trigger, CheckpointTrigger::Explicit);
            assert_eq!(summary.deferral_steps, 0);
        }
        other => panic!("expected Taken, got {other:?}"),
    }
    assert_eq!(request.state(), CheckpointRequestState::Done);
    assert!(matches!(
        machine
            .process_checkpoint_request(&mut request, &mut out)
            .unwrap(),
        CheckpointProgress::Completed
    ));

    // Virtual-time trigger is evaluated only between turns and fires at the
    // first boundary at or past target.
    let machine = install_and_run(native_config(), simple_loop_image(), 0..2);
    assert!(machine.virtual_time().unwrap() < 4);
    let mut request = CheckpointRequest::at_virtual_time(4);
    let mut out = Vec::new();
    assert!(matches!(
        machine
            .process_checkpoint_request(&mut request, &mut out)
            .unwrap(),
        CheckpointProgress::NotFired
    ));
    let mut fired = false;
    for _ in 0..8 {
        let turn = machine.step(false).unwrap();
        let events = turn.events().to_vec();
        drop(turn);
        let vtime = machine.virtual_time().unwrap();
        request.observe_boundary(vtime, &events);
        if request.state() == CheckpointRequestState::Fired {
            assert!(vtime >= 4);
            fired = true;
            break;
        }
        assert!(vtime < 4);
    }
    assert!(fired, "virtual-time trigger never fired");
    match machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap()
    {
        CheckpointProgress::Taken { summary, .. } => {
            assert_eq!(
                summary.trigger,
                CheckpointTrigger::VirtualTime { target: 4 }
            );
            assert!(summary.virtual_time >= 4);
        }
        other => panic!("expected Taken, got {other:?}"),
    }

    // UART TX byte-pattern trigger matches committed guest output across
    // turn boundaries, not partial prefixes, and records trigger metadata.
    let machine = Machine::new(native_config());
    machine.install(uart_ok_image()).unwrap();
    machine.resume().unwrap();
    let mut request = CheckpointRequest::on_uart_tx(b"OK\n");
    let mut out = Vec::new();
    let mut fired = false;
    for _ in 0..16 {
        let turn = machine.step(false).unwrap();
        let events = turn.events().to_vec();
        drop(turn);
        let vtime = machine.virtual_time().unwrap();
        request.observe_boundary(vtime, &events);
        if request.state() == CheckpointRequestState::Fired {
            fired = true;
            break;
        }
    }
    assert!(fired, "UART trigger never fired on committed TX bytes");
    match machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap()
    {
        CheckpointProgress::Taken { summary, .. } => {
            assert_eq!(
                summary.trigger,
                CheckpointTrigger::UartPattern {
                    pattern: b"OK\n".to_vec()
                }
            );
            assert!(!out.is_empty());
        }
        other => panic!("expected Taken, got {other:?}"),
    }
}

#[test]
fn restore_rebinds_host_bindings_without_capturing_them() {
    let source_bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut config = native_config();
    let source = source_bytes.clone();
    config.uart_output = Some(Arc::new(move |byte| {
        source.lock().unwrap().push(byte);
    }));
    let machine = Machine::new(config);
    machine.install(uart_ok_image()).unwrap();
    let checkpoint = checkpoint_bytes(&machine);
    assert!(source_bytes.lock().unwrap().is_empty());

    let restored_bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let restored_sink = restored_bytes.clone();
    let restored = Machine::restore(
        Cursor::new(checkpoint),
        RestoreHosts {
            uart_output: Some(Arc::new(move |byte| {
                restored_sink.lock().unwrap().push(byte);
            })),
            htif_write: None,
            mmio_trace: None,
            warn_mmio: false,
        },
    )
    .unwrap();
    restored.resume().unwrap();
    for _ in 0..8 {
        let turn = restored.step(false).unwrap();
        drop(turn);
    }
    assert_eq!(&restored_bytes.lock().unwrap()[..], b"OK\n");
    assert!(
        source_bytes.lock().unwrap().is_empty(),
        "source host binding must not be captured by the checkpoint"
    );
}

#[test]
fn flat_platform_native_checkpoint_restore_is_supported() {
    let image = simple_loop_image();
    let mut config = MachineConfig::new(PlatformKind::Flat);
    config.ram_size_override = Some(RAM_SIZE);
    let machine = install_and_run(config.clone(), image.clone(), 0..5);
    let checkpoint = checkpoint_bytes(&machine);
    let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
        .unwrap_or_else(|error| panic!("Flat restore failed: {error}"));
    assert_eq!(
        restored.status().unwrap().lifecycle,
        Lifecycle::DrainComplete
    );
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h1, p1) = parse_header_value(&checkpoint);
    let (h2, p2) = parse_header_value(&again);
    assert!(p1 == p2);
    assert_eq!(h1["effective_config"], h2["effective_config"]);
    machine.resume().unwrap();
    restored.resume().unwrap();
    for _ in 0..4 {
        let a = machine.step(false).unwrap();
        let b = restored.step(false).unwrap();
        assert_eq!(
            format!("{:?}", a.hart().outcome),
            format!("{:?}", b.hart().outcome)
        );
        drop(a);
        drop(b);
    }
    assert!(checkpoint_bytes(&machine) == checkpoint_bytes(&restored));
}

#[test]
fn in_tree_extension_constructor_table_roundtrips_builtin_and_caller_records() {
    use ruscv_sim::IsaProfile;
    for (isa, rvv_override) in [
        (IsaProfile::Rva23U64, false),
        (IsaProfile::Rva23U64, true),
        (IsaProfile::Rva23S64, false),
    ] {
        let mut config = native_config();
        config.isa = isa;
        if rvv_override {
            config = config.with_rvv(256).unwrap();
        }
        let machine = install_and_run(config, simple_loop_image(), 0..0);
        let checkpoint = checkpoint_bytes(&machine);
        let (header, _) = parse_header_value(&checkpoint);
        let extensions = header["effective_config"]["extensions"].as_array().unwrap();
        assert!(extensions.len() >= 12);
        assert!(extensions
            .iter()
            .any(|ext| ext["name"] == "rvv" && ext["version"] == "1.0"));
        let rvv = extensions.iter().find(|ext| ext["name"] == "rvv").unwrap();
        let expected_vlen = if rvv_override { 256 } else { 128 };
        assert_eq!(header["effective_config"]["rvv_vlen"], expected_vlen);
        assert_eq!(
            rvv["capability_fingerprint"],
            format!("vlen={expected_vlen},zvbb=true,zvfhmin=true")
        );
        assert_eq!(
            rvv["origin"],
            if rvv_override { "caller" } else { "builtin" }
        );

        let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
            .unwrap_or_else(|error| panic!("{isa:?} restore failed: {error}"));
        let mut again = Vec::new();
        restored.checkpoint(&mut again).unwrap();
        let (h2, p2) = parse_header_value(&again);
        let (_, p1) = parse_header_value(&checkpoint);
        assert!(p1 == p2);
        assert_eq!(header["effective_config"], h2["effective_config"]);
    }
}

#[test]
fn restore_allocates_a_fresh_generation_not_recorded_as_state() {
    let machine = Machine::new(native_config());
    machine.install(simple_loop_image()).unwrap();
    machine.fresh_reset().unwrap();
    assert_eq!(machine.status().unwrap().generation, 2);
    let checkpoint = checkpoint_bytes(&machine);
    let (header, _) = parse_header_value(&checkpoint);
    assert_eq!(header["boundary"]["source_generation"], 2);
    let restored =
        Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default()).unwrap();
    assert_eq!(restored.status().unwrap().generation, 1);
    assert_ne!(
        restored.status().unwrap().generation,
        header["boundary"]["source_generation"]
    );
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h2, p2) = parse_header_value(&again);
    let (_, p1) = parse_header_value(&checkpoint);
    assert!(p1 == p2);
    assert_eq!(header["effective_config"], h2["effective_config"]);
    assert_eq!(h2["boundary"]["source_generation"], 1);
}

#[test]
fn checkpoint_restore_with_virtio_file_backend_needs_no_host_file() {
    let unique = format!(
        "ruscv-m9a-virtio-{}-{}.img",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let path = std::env::temp_dir().join(unique);
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _guard = TempFileGuard(path.clone());
    let mut disk = vec![0u8; 8192];
    disk[0] = 0x11;
    disk[4095] = 0x22;
    disk[4096] = 0x33;
    std::fs::write(&path, &disk).unwrap();
    let mut config = native_config();
    config.virtio_blk = Some(ruscv_sim::machine::VirtioBlkConfig {
        backend: ruscv_sim::machine::VirtioBlkBackend::File(path.clone()),
        read_only: false,
    });
    let machine = install_and_run(config, simple_loop_image(), 0..0);
    let checkpoint = checkpoint_bytes(&machine);
    std::fs::remove_file(&path).unwrap();
    assert!(!path.exists());
    let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
        .unwrap_or_else(|error| panic!("file-backend restore failed: {error}"));
    let (header, _) = parse_header_value(&checkpoint);
    assert_eq!(
        header["effective_config"]["virtio_blk"]["capacity_sectors"],
        16
    );
    assert_eq!(header["effective_config"]["virtio_blk"]["read_only"], false);
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (header2, payload2) = parse_header_value(&again);
    let (_, payload1) = parse_header_value(&checkpoint);
    assert!(payload1 == payload2);
    assert_eq!(header["effective_config"], header2["effective_config"]);
    let _ = VIRTIO_MMIO_SIZE;
}

#[test]
fn checkpoint_restore_with_virtio_disk_preserves_memory_backend_and_policy() {
    let mut config = native_config();
    let disk = vec![0x42u8; 4096];
    config.virtio_blk = Some(ruscv_sim::machine::VirtioBlkConfig {
        backend: ruscv_sim::machine::VirtioBlkBackend::Memory(disk.clone()),
        read_only: true,
    });
    let machine = install_and_run(config, simple_loop_image(), 0..0);
    let checkpoint = checkpoint_bytes(&machine);
    let restored = Machine::restore(Cursor::new(checkpoint.clone()), RestoreHosts::default())
        .unwrap_or_else(|error| panic!("virtio restore failed: {error}"));
    let mut again = Vec::new();
    restored.checkpoint(&mut again).unwrap();
    let (h1, p1) = parse_header_value(&checkpoint);
    let (h2, p2) = parse_header_value(&again);
    assert!(p1 == p2);
    assert_eq!(h1["effective_config"], h2["effective_config"]);
    assert_eq!(h1["effective_config"]["virtio_blk"]["capacity_sectors"], 8);
    assert_eq!(h1["effective_config"]["virtio_blk"]["read_only"], true);
    let _ = VIRTIO_MMIO_SIZE;
}
