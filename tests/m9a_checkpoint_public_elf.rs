//! Milestone 9-A public ELF checkpoint/restore proofs (ADR-0007 §10).
//!
//! Bare-metal ELFs on `ruscv-virt` (N=1 and N=4) and `ruscv-ref-soc` are run
//! uninterrupted and checkpointed at several eligible boundaries, restored and
//! continued, then compared per ADR-0007 §8.1.

#[allow(dead_code)]
mod common;

use common::public_elf as elf;
use ruscv_sim::core::StepOutcome;
use ruscv_sim::csr::mstatus;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::ext::rvv::CSR_VSTART;
use ruscv_sim::machine::{
    BoardDescriptor, HartCounters, Lifecycle, Machine, MachineConfig, MachineError, PlatformKind,
    RestoreHosts, VirtioBlkBackend, VirtioBlkConfig, WaitSettlement,
};
use ruscv_sim::peripherals::virtio_blk::{
    desc_flags, reg_offset as virtio_reg, req_type, status_bits, SECTOR_SIZE,
};
use ruscv_sim::platform::{crg_reg, reset_cause, PlatformEvent, REF_SOC_RAM_BASE};
use std::collections::HashMap;
use std::io::Cursor;
use std::num::NonZeroU64;
use std::sync::Arc;

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const TOHOST: u64 = BASE + 0x1000;
const SIGNATURE: u64 = BASE + 0x2000;
const UART_BASE: u64 = 0x1000_0000;
const SYSCON_BASE: u64 = 0x0010_0000;
const CLINT_BASE: u64 = 0x0200_0000;
const PLIC_BASE: u64 = 0x0c00_0000;
const PLIC_GATEWAY_BASE: u64 = 0x4000_0000;
const VIRTIO_BASE: u64 = 0x1000_1000;

// ---------------------------------------------------------------------------
// Instruction encoders and tiny assembler with label fixups
// ---------------------------------------------------------------------------

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}
fn or(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (6 << 12) | (rd << 7) | 0x33
}
fn lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x37
}
fn auipc(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x17
}
fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}
fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
}
fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
}
fn lhu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x03
}
fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (4 << 12) | (rd << 7) | 0x03
}
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1F) << 7) | 0x23
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
}
fn sh(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (1 << 12) | ((u & 0x1F) << 7) | 0x23
}
fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((u & 0x1F) << 7) | 0x23
}
fn beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    beq(rs1, rs2, imm) | (1 << 12)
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
fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x67
}
fn csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((u32::from(csr)) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}
fn csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((u32::from(csr)) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}
fn csrr(rd: u32, csr: u16) -> u32 {
    csrrs(rd, csr, 0)
}
fn csrw(csr: u16, rs1: u32) -> u32 {
    csrrw(0, csr, rs1)
}
fn csrs(csr: u16, rs1: u32) -> u32 {
    csrrs(0, csr, rs1)
}
fn wfi() -> u32 {
    0x1050_0073
}
fn mret() -> u32 {
    0x3020_0073
}
fn lr_d(rd: u32, rs1: u32) -> u32 {
    (0b00010 << 27) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
}
fn sc_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (0b00011 << 27) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x2F
}

const VSEW_E64: u32 = 3;
const VLMUL_M1: u32 = 0;
fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 7) << 3) | (vlmul & 7)
}
fn vsetivli(rd: u32, uimm: u32, vtypei: u32) -> u32 {
    (0b11 << 30)
        | ((vtypei & 0x3FF) << 20)
        | ((uimm & 0x1F) << 15)
        | (0b111 << 12)
        | (rd << 7)
        | 0x57
}
fn vle64(vd: u32, rs1: u32, vm: bool) -> u32 {
    ((vm as u32) << 25) | (rs1 << 15) | (7 << 12) | (vd << 7) | 0x07
}
fn vse64(vs3: u32, rs1: u32, vm: bool) -> u32 {
    ((vm as u32) << 25) | (rs1 << 15) | (7 << 12) | (vs3 << 7) | 0x27
}
fn vadd_vv(vd: u32, vs2: u32, vs1: u32, vm: bool) -> u32 {
    ((vm as u32) << 25) | (vs2 << 20) | (vs1 << 15) | (vd << 7) | 0x57
}

struct Asm {
    code: Vec<u32>,
    labels: HashMap<String, usize>,
    fixups: Vec<Fixup>,
}

enum Fixup {
    Branch {
        idx: usize,
        kind: BranchKind,
        rs1: u32,
        rs2: u32,
        label: String,
    },
    La {
        idx: usize,
        rd: u32,
        label: String,
    },
}

enum BranchKind {
    Beq,
    Bne,
}

impl Asm {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: HashMap::new(),
            fixups: Vec::new(),
        }
    }
    fn emit(&mut self, word: u32) -> usize {
        let idx = self.code.len();
        self.code.push(word);
        idx
    }
    fn label(&mut self, name: &str) {
        assert!(self
            .labels
            .insert(name.to_string(), self.code.len())
            .is_none());
    }
    fn li_u32_zero(&mut self, rd: u32, value: u32) {
        let upper = value.wrapping_add(0x800) >> 12;
        let lower = ((value & 0xFFF) as i32) << 20 >> 20;
        self.emit(lui(rd, upper & 0xF_FFFF));
        if lower != 0 {
            self.emit(addi(rd, rd, lower));
        }
        if value >= 0x8000_0000 {
            self.emit(slli(rd, rd, 32));
            self.emit(srli(rd, rd, 32));
        }
    }
    fn li(&mut self, rd: u32, val: u64) {
        assert_ne!(rd, 31, "x31 is reserved as the assembler scratch register");
        if val <= 0xFFF {
            self.emit(addi(rd, 0, val as i32));
            return;
        }
        if val >= u64::MAX - 0x7FF {
            self.emit(addi(rd, 0, val as i32));
            return;
        }
        let sval = val as i64;
        if sval >= i32::MIN as i64 && sval <= i32::MAX as i64 {
            let lo = (val as i32) as i64;
            let hi = ((lo + 0x800) >> 12) as u32 & 0xF_FFFF;
            let lo12 = (lo - (i64::from(hi) << 12)) as i32;
            self.emit(lui(rd, hi));
            if lo12 != 0 {
                self.emit(addi(rd, rd, lo12));
            }
            return;
        }
        if val <= u64::from(u32::MAX) {
            self.li_u32_zero(rd, val as u32);
            return;
        }
        let hi = (val >> 32) as u32;
        let lo = val as u32;
        self.li_u32_zero(rd, hi);
        self.emit(slli(rd, rd, 32));
        if lo != 0 {
            self.li_u32_zero(31, lo);
            self.emit(or(rd, rd, 31));
        }
    }
    fn la(&mut self, rd: u32, label: &str) {
        let idx = self.emit(auipc(rd, 0));
        self.emit(addi(rd, rd, 0));
        self.fixups.push(Fixup::La {
            idx,
            rd,
            label: label.to_string(),
        });
    }
    fn beq_label(&mut self, rs1: u32, rs2: u32, label: &str) {
        let idx = self.emit(0);
        self.fixups.push(Fixup::Branch {
            idx,
            kind: BranchKind::Beq,
            rs1,
            rs2,
            label: label.to_string(),
        });
    }
    fn bne_label(&mut self, rs1: u32, rs2: u32, label: &str) {
        let idx = self.emit(0);
        self.fixups.push(Fixup::Branch {
            idx,
            kind: BranchKind::Bne,
            rs1,
            rs2,
            label: label.to_string(),
        });
    }
    fn resolve(mut self) -> Vec<u32> {
        for fixup in &self.fixups {
            match fixup {
                Fixup::Branch {
                    idx,
                    kind,
                    rs1,
                    rs2,
                    label,
                } => {
                    let target = *self
                        .labels
                        .get(label)
                        .unwrap_or_else(|| panic!("undefined label {label}"));
                    let offset = ((target as isize - *idx as isize) * 4) as i32;
                    self.code[*idx] = match kind {
                        BranchKind::Beq => beq(*rs1, *rs2, offset),
                        BranchKind::Bne => bne(*rs1, *rs2, offset),
                    };
                }
                Fixup::La { idx, rd, label } => {
                    let target = *self
                        .labels
                        .get(label)
                        .unwrap_or_else(|| panic!("undefined label {label}"));
                    let pc = *idx as isize * 4;
                    let target_pc = target as isize * 4;
                    let delta = (target_pc - pc) as i32;
                    let hi = ((delta as i64 + 0x800) >> 12) as u32 & 0xF_FFFF;
                    let lo = (delta as i64 - (i64::from(hi) << 12)) as i32;
                    self.code[*idx] = auipc(*rd, hi);
                    self.code[*idx + 1] = addi(*rd, *rd, lo);
                }
            }
        }
        self.code
    }
}

fn emit_uart_byte(asm: &mut Asm, byte: u8) {
    asm.li(27, UART_BASE);
    asm.emit(addi(26, 0, i32::from(byte)));
    asm.emit(sb(26, 27, 0));
}

fn emit_marker(asm: &mut Asm, byte: u8) {
    emit_uart_byte(asm, byte);
}

fn emit_finish(asm: &mut Asm, marker: u64) {
    asm.li(28, TOHOST);
    asm.li(29, 0x1000 + marker);
    asm.emit(sd(29, 28, 0));
    asm.li(28, SIGNATURE);
    asm.li(29, marker);
    asm.emit(sd(29, 28, 0));
    asm.li(28, SYSCON_BASE);
    asm.li(29, 0x5555);
    asm.emit(sw(29, 28, 0));
    asm.emit(jal(0, 0));
}

fn elf_from_asm(asm: Asm, base: u64, tohost: Option<u64>, with_signature: bool) -> Vec<u8> {
    let code = asm.resolve();
    elf::elf_with_signature(
        &code,
        0,
        base,
        tohost,
        with_signature.then_some((SIGNATURE, 8)),
        RAM_SIZE,
    )
}

// ---------------------------------------------------------------------------
// Execution harness and §8.1 comparison
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunObservation {
    uart_tx: Vec<u8>,
    events: Vec<PlatformEvent>,
    exit_code: Option<u32>,
    tohost: Option<u64>,
    counters: Vec<HartCounters>,
    virtual_time: u64,
    mtime: u64,
    digest: String,
    signature: Option<Result<Vec<u8>, String>>,
}

fn ingest_events(
    events: &[PlatformEvent],
    uart: &mut Vec<u8>,
    exit_code: &mut Option<u32>,
) -> bool {
    let mut terminal = false;
    for event in events {
        match event {
            PlatformEvent::UartTransmit(byte) => uart.push(*byte),
            PlatformEvent::SysconPoweroff(code) => {
                *exit_code = Some(*code);
                terminal = true;
            }
            PlatformEvent::SysconReset => {
                *exit_code = Some(0);
                terminal = true;
            }
            PlatformEvent::HtifWrite(value) => {
                if let Some(code) = ruscv_sim::platform::try_extract_exit_code(*value) {
                    *exit_code = Some(code);
                    terminal = true;
                }
            }
            PlatformEvent::WatchdogReset | PlatformEvent::HartControl(_) => {}
        }
    }
    terminal
}

type BoundaryHook<'a> =
    dyn FnMut(&Machine, usize, &[(u32, StepOutcome)], &[PlatformEvent], &[u8]) -> bool + 'a;

fn finish_observation(
    machine: &Machine,
    uart: Vec<u8>,
    events: Vec<PlatformEvent>,
    exit_code: Option<u32>,
) -> Result<RunObservation, MachineError> {
    let mut uart = uart;
    let mut events = events;
    machine.request_quiesce()?;
    let report = machine.try_drain()?;
    let _ = ingest_events(&report.events, &mut uart, &mut { None });
    events.extend(report.events.clone());
    drop(report);
    let status = machine.status()?;
    if status.lifecycle != Lifecycle::DrainComplete {
        return Err(MachineError::Checkpoint(
            "machine did not enter DrainComplete at end of run".into(),
        ));
    }
    let inspection = machine.inspect()?;
    let tohost = inspection.tohost.value.ok();
    let signature = inspection.signature.clone();
    let counters = machine.hart_counters()?;
    let virtual_time = machine.virtual_time()?;
    let mtime = machine.mtime()?;
    let digest = machine.architectural_digest()?;
    Ok(RunObservation {
        uart_tx: uart,
        events,
        exit_code,
        tohost,
        counters,
        virtual_time,
        mtime,
        digest,
        signature,
    })
}

fn run_machine(
    config: MachineConfig,
    image: Arc<LoadImage>,
    max_boundaries: usize,
    mut hook: Box<BoundaryHook<'_>>,
) -> Result<(RunObservation, usize, usize), MachineError> {
    let mut machine = Machine::new(config);
    machine.install(image)?;
    machine.resume()?;
    let mut uart = Vec::new();
    let mut events = Vec::new();
    let mut exit_code = None;
    let mut terminal = false;
    let mut boundary = 0usize;
    let mut checkpoints = 0usize;
    let mut last_outcomes: Vec<(u32, StepOutcome)> = Vec::new();
    let mut last_events: Vec<PlatformEvent> = Vec::new();
    let mut pending_waiting = false;
    loop {
        if terminal {
            break;
        }
        if hook(&machine, boundary, &last_outcomes, &last_events, &uart) {
            machine.request_quiesce()?;
            let report = machine.try_drain()?;
            let report_terminal = ingest_events(&report.events, &mut uart, &mut exit_code);
            events.extend(report.events.clone());
            drop(report);
            if report_terminal {
                break;
            }
            let mut bytes = Vec::new();
            machine.checkpoint(&mut bytes)?;
            let restored = Machine::restore(Cursor::new(bytes), RestoreHosts::default())?;
            let status = restored.status()?;
            if status.lifecycle != Lifecycle::DrainComplete {
                return Err(MachineError::Checkpoint(
                    "restored Machine must be DrainComplete".into(),
                ));
            }
            restored.resume()?;
            machine = restored;
            checkpoints += 1;
        }
        if pending_waiting {
            pending_waiting = false;
            match machine.settle_wait()? {
                WaitSettlement::NoProgress => {
                    return Err(MachineError::Checkpoint(
                        "WFI wait reached NoProgress".into(),
                    ));
                }
                WaitSettlement::DebugHalted => {
                    return Err(MachineError::Checkpoint(
                        "WFI wait reached DebugHalted".into(),
                    ));
                }
                WaitSettlement::NotWaiting | WaitSettlement::Jumped | WaitSettlement::Deadline => {}
            }
        }
        let turn = machine.step(false)?;
        let turn_hart = turn.hart_id();
        let outcome = turn.hart().outcome.clone();
        let turn_events = turn.events().to_vec();
        drop(turn);
        last_outcomes = vec![(turn_hart, outcome.clone())];
        last_events = turn_events.clone();
        match &outcome {
            StepOutcome::SimulatorFailure(failure) => {
                return Err(MachineError::SimulatorFailure(failure.clone()));
            }
            StepOutcome::DebugHalted { cause, .. } => {
                return Err(MachineError::Checkpoint(format!(
                    "unexpected DebugHalted {cause:?}"
                )));
            }
            _ => {}
        }
        let step_terminal = ingest_events(&turn_events, &mut uart, &mut exit_code);
        events.extend(turn_events);
        if step_terminal {
            terminal = true;
        } else {
            pending_waiting = last_outcomes
                .iter()
                .any(|(_, outcome)| matches!(outcome, StepOutcome::Waiting));
        }
        boundary += 1;
        if boundary > max_boundaries {
            return Err(MachineError::Checkpoint(format!(
                "run exceeded {max_boundaries} boundaries"
            )));
        }
        if checkpoints > 64 {
            return Err(MachineError::Checkpoint(
                "test hook took too many checkpoints".into(),
            ));
        }
    }
    let observation = finish_observation(&machine, uart, events, exit_code)?;
    Ok((observation, boundary, checkpoints))
}

fn run_uninterrupted(
    config: MachineConfig,
    image: Arc<LoadImage>,
    max_boundaries: usize,
) -> Result<(RunObservation, usize), MachineError> {
    let (observation, boundary, _) = run_machine(
        config,
        image,
        max_boundaries,
        Box::new(|_, _, _, _, _| false),
    )?;
    Ok((observation, boundary))
}

fn assert_continuation_equal(
    label: &str,
    uninterrupted: &RunObservation,
    restored: &RunObservation,
) {
    assert_eq!(
        uninterrupted.uart_tx, restored.uart_tx,
        "{label}: UART TX bytes"
    );
    assert_eq!(
        uninterrupted.events, restored.events,
        "{label}: platform events"
    );
    assert_eq!(
        uninterrupted.exit_code, restored.exit_code,
        "{label}: exit code"
    );
    assert_eq!(uninterrupted.tohost, restored.tohost, "{label}: tohost");
    assert_eq!(
        uninterrupted.counters, restored.counters,
        "{label}: hart counters"
    );
    assert_eq!(
        uninterrupted.virtual_time, restored.virtual_time,
        "{label}: virtual_time"
    );
    assert_eq!(uninterrupted.mtime, restored.mtime, "{label}: mtime");
    assert_eq!(
        uninterrupted.digest, restored.digest,
        "{label}: final state digest"
    );
    assert_eq!(
        uninterrupted.signature, restored.signature,
        "{label}: signature"
    );
}

fn marker_hook(markers: &'static [u8]) -> Box<BoundaryHook<'static>> {
    let mut fired = vec![false; markers.len()];
    Box::new(move |_machine, _boundary, _outcomes, _events, uart| {
        let mut want = false;
        for (index, marker) in markers.iter().enumerate() {
            if !fired[index] && uart.contains(marker) {
                fired[index] = true;
                want = true;
            }
        }
        want
    })
}

// ---------------------------------------------------------------------------
// N=1 virt: WFI across B, timer interrupt across B
// ---------------------------------------------------------------------------

fn wfi_timer_asm() -> Asm {
    let mut asm = Asm::new();
    emit_marker(&mut asm, b'B');
    asm.la(5, "handler");
    asm.emit(csrw(0x305, 5)); // mtvec
    asm.li(5, 1 << 7); // MTIE
    asm.emit(csrw(0x304, 5)); // mie
    asm.li(5, 1 << 3); // MIE
    asm.emit(csrs(0x300, 5)); // mstatus
                              // mtimecmp = mtime + 20
    asm.li(5, CLINT_BASE + 0xBFF8);
    asm.emit(ld(6, 5, 0));
    asm.emit(addi(6, 6, 20));
    asm.li(5, CLINT_BASE + 0x4000);
    asm.emit(sd(6, 5, 0));
    asm.emit(wfi());
    emit_marker(&mut asm, b'E');
    emit_finish(&mut asm, 0x11);
    asm.label("handler");
    asm.li(5, u64::MAX);
    asm.li(6, CLINT_BASE + 0x4000);
    asm.emit(sd(5, 6, 0));
    emit_marker(&mut asm, b'T');
    asm.emit(mret());
    asm
}

#[test]
fn public_elf_virt_n1_wfi_and_timer_interrupts_across_checkpoints() {
    let image = Arc::new(
        LoadImage::parse(&elf_from_asm(wfi_timer_asm(), BASE, Some(TOHOST), true)).unwrap(),
    );
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.ram_size_override = Some(RAM_SIZE);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 1000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(uninterrupted.uart_tx.contains(&b'T'));
    assert!(uninterrupted
        .events
        .iter()
        .any(|event| matches!(event, PlatformEvent::UartTransmit(b'T'))));

    // Checkpoint after marker B (before WFI), while the Hart is WFI-waiting,
    // inside the timer trap handler after marker T, and after resuming (E).
    let mut marker_state = [false; 3];
    let mut waited = false;
    let hook = Box::new(
        move |_machine: &Machine,
              _boundary: usize,
              outcomes: &[(u32, StepOutcome)],
              _events: &[PlatformEvent],
              uart: &[u8]| {
            let mut want = false;
            for (index, marker) in b"BTE".iter().enumerate() {
                if !marker_state[index] && uart.contains(marker) {
                    marker_state[index] = true;
                    want = true;
                }
            }
            if !waited
                && outcomes
                    .iter()
                    .any(|(_, outcome)| matches!(outcome, StepOutcome::Waiting))
            {
                waited = true;
                want = true;
            }
            want
        },
    );
    let (restored, _, checkpoints) = run_machine(config, image, 1000, hook).unwrap();
    assert!(
        checkpoints >= 4,
        "expected checkpoints at B/Waiting/T/E, got {checkpoints}"
    );
    assert_continuation_equal("virt-n1-wfi-timer", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// N=1 virt: pending PLIC claim across B
// ---------------------------------------------------------------------------

fn plic_claim_asm() -> Asm {
    let mut asm = Asm::new();
    asm.li(10, PLIC_BASE);
    // priority[1] = 5
    asm.li(11, 5);
    asm.emit(sw(11, 10, 4));
    // enable[ctx0] |= 1 << 1
    asm.li(5, PLIC_BASE + 0x2000);
    asm.li(11, 1 << 1);
    asm.emit(sw(11, 5, 0));
    // threshold[ctx0] = 0
    asm.li(5, PLIC_BASE + 0x20_0000);
    asm.emit(sw(0, 5, 0));
    // Use the PLIC gateway word to assert source 1.
    asm.li(5, PLIC_GATEWAY_BASE);
    asm.li(11, 1);
    asm.emit(sw(11, 5, 0));
    emit_marker(&mut asm, b'Q');
    // Claim context 0.
    asm.li(5, PLIC_BASE + 0x20_0004);
    asm.emit(lw(20, 5, 0));
    emit_marker(&mut asm, b'C');
    asm.emit(addi(26, 20, 0x30));
    asm.li(27, UART_BASE);
    asm.emit(sb(26, 27, 0));
    // Complete source 1.
    asm.emit(sw(20, 5, 0));
    emit_marker(&mut asm, b'D');
    emit_finish(&mut asm, 0x12);
    asm
}

#[test]
fn public_elf_virt_n1_pending_plic_claim_across_checkpoints() {
    let image = Arc::new(
        LoadImage::parse(&elf_from_asm(plic_claim_asm(), BASE, Some(TOHOST), true)).unwrap(),
    );
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.ram_size_override = Some(RAM_SIZE);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 1000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"QC1D"),
        "{:?}",
        uninterrupted.uart_tx
    );

    let hook = marker_hook(b"QCD");
    let (restored, _, checkpoints) = run_machine(config, image, 1000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("virt-n1-plic", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// N=1 virt: live LR reservation, own-hart SC across B
// ---------------------------------------------------------------------------

fn lr_sc_asm() -> Asm {
    let mut asm = Asm::new();
    asm.li(10, BASE + 0x3000);
    asm.li(11, 0x1234);
    asm.emit(sd(11, 10, 0));
    asm.emit(lr_d(2, 10));
    emit_marker(&mut asm, b'L');
    asm.li(3, 7);
    asm.emit(sc_d(4, 3, 10));
    emit_marker(&mut asm, b'R');
    asm.emit(addi(26, 4, 0x30));
    asm.li(27, UART_BASE);
    asm.emit(sb(26, 27, 0));
    // Verify the store-conditional wrote 7.
    asm.emit(ld(6, 10, 0));
    asm.li(7, 7);
    asm.bne_label(6, 7, "fail");
    emit_marker(&mut asm, b'K');
    emit_finish(&mut asm, 0x13);
    asm.label("fail");
    emit_finish(&mut asm, 0x7F);
    asm
}

#[test]
fn public_elf_virt_n1_live_lr_reservation_own_sc_across_checkpoints() {
    let image =
        Arc::new(LoadImage::parse(&elf_from_asm(lr_sc_asm(), BASE, Some(TOHOST), true)).unwrap());
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.ram_size_override = Some(RAM_SIZE);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 1000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"LR0K"),
        "{:?}",
        uninterrupted.uart_tx
    );

    let hook = marker_hook(b"LRK");
    let (restored, _, checkpoints) = run_machine(config, image, 1000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("virt-n1-lr-own-sc", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// N=1 virt: RVV with non-zero vstart across B
// ---------------------------------------------------------------------------

fn rvv_vstart_asm() -> Asm {
    let mut asm = Asm::new();
    // Enable mstatus.VS = Initial.
    asm.emit(csrr(5, 0x300));
    asm.li(6, mstatus::VS_INITIAL);
    asm.emit(or(5, 5, 6));
    asm.emit(csrw(0x300, 5));
    // Seed vector elements 1..4 and 10..40.
    asm.li(10, BASE + 0x3000);
    asm.li(11, BASE + 0x3100);
    asm.li(12, BASE + 0x3200);
    for (index, value) in [1u64, 2].into_iter().enumerate() {
        asm.li(5, value);
        asm.emit(sd(5, 10, (index * 8) as i32));
    }
    for (index, value) in [10u64, 20].into_iter().enumerate() {
        asm.li(5, value);
        asm.emit(sd(5, 11, (index * 8) as i32));
    }
    // vsetivli x0, 2, e64, m1, ta, ma (VLEN=128 -> VLMAX=2; vtypei = SEW=64 -> 3<<3)
    asm.emit(vsetivli(0, 2, vtype_bits(false, false, VSEW_E64, VLMUL_M1)));
    asm.emit(vle64(1, 10, true));
    asm.emit(vle64(2, 11, true));
    asm.li(5, 1);
    asm.emit(csrw(CSR_VSTART, 5));
    emit_marker(&mut asm, b'A');
    asm.emit(vadd_vv(3, 1, 2, true));
    emit_marker(&mut asm, b'B');
    asm.emit(vse64(3, 12, true));
    // Verify element 1 (22) was computed while element 0 (< vstart) stayed zero.
    asm.emit(ld(6, 12, 0));
    asm.bne_label(6, 0, "fail");
    asm.emit(ld(6, 12, 8));
    asm.li(7, 22);
    asm.bne_label(6, 7, "fail");
    asm.emit(csrr(6, CSR_VSTART));
    asm.bne_label(6, 0, "fail");
    emit_marker(&mut asm, b'K');
    emit_finish(&mut asm, 0x14);
    asm.label("fail");
    emit_finish(&mut asm, 0x7F);
    asm
}

#[test]
fn public_elf_virt_n1_rvv_nonzero_vstart_across_checkpoints() {
    let image = Arc::new(
        LoadImage::parse(&elf_from_asm(rvv_vstart_asm(), BASE, Some(TOHOST), true)).unwrap(),
    );
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.ram_size_override = Some(RAM_SIZE);
    config = config.with_rvv(128).unwrap();
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 1000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"ABK"),
        "{:?}",
        uninterrupted.uart_tx
    );

    let hook = marker_hook(b"ABK");
    let (restored, _, checkpoints) = run_machine(config, image, 1000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("virt-n1-rvv-vstart", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// N=1 virt: V = 1 guest execution under H across B
// ---------------------------------------------------------------------------

fn v1_h_asm() -> Asm {
    let mut asm = Asm::new();
    // mstatus = reachable-machine | MPP=Supervisor | MPV=1
    asm.emit(csrr(5, 0x300));
    asm.li(6, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    asm.emit(or(5, 5, 6));
    asm.emit(csrw(0x300, 5));
    asm.la(5, "vs_entry");
    asm.emit(csrw(0x341, 5)); // mepc
    asm.emit(mret());
    asm.label("vs_entry");
    emit_marker(&mut asm, b'H');
    asm.li(5, 0x1234);
    asm.emit(csrw(0x140, 5)); // sscratch in VS/VU mode
    asm.emit(csrr(6, 0x140));
    asm.li(7, 0x1234);
    asm.bne_label(6, 7, "fail");
    asm.li(8, BASE + 0x3000);
    asm.emit(sd(5, 8, 0));
    emit_marker(&mut asm, b'V');
    emit_marker(&mut asm, b'U');
    emit_finish(&mut asm, 0x15);
    asm.label("fail");
    emit_finish(&mut asm, 0x7F);
    asm
}

#[test]
fn public_elf_virt_n1_v1_under_h_across_checkpoints() {
    let image =
        Arc::new(LoadImage::parse(&elf_from_asm(v1_h_asm(), BASE, Some(TOHOST), true)).unwrap());
    let mut config = MachineConfig::new(PlatformKind::Native).with_hypervisor(true);
    config.ram_size_override = Some(RAM_SIZE);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 1000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"HVU"),
        "{:?}",
        uninterrupted.uart_tx
    );

    let hook = marker_hook(b"HVU");
    let (restored, _, checkpoints) = run_machine(config, image, 1000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("virt-n1-v1-h", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// VirtIO request after the checkpoint (including a pre-checkpoint disk write)
// ---------------------------------------------------------------------------

const VDESC: u64 = BASE + 0x3000;
const VAVAIL: u64 = BASE + 0x4000;
const VUSED: u64 = BASE + 0x5000;
const VHDR: u64 = BASE + 0x6000;
const VBUF: u64 = BASE + 0x7000;
const VSTATUS: u64 = BASE + 0x8000;
const VSRC: u64 = BASE + 0x9000;

fn emit_virtio_init(asm: &mut Asm) {
    asm.li(10, VIRTIO_BASE);
    asm.emit(sw(0, 10, virtio_reg::STATUS as i32));
    asm.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER) as i32,
    ));
    asm.emit(sw(11, 10, virtio_reg::STATUS as i32));
    asm.emit(addi(11, 0, 1));
    asm.emit(sw(11, 10, virtio_reg::DRIVER_FEATURES_SEL as i32));
    asm.emit(sw(11, 10, virtio_reg::DRIVER_FEATURES as i32));
    asm.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK) as i32,
    ));
    asm.emit(sw(11, 10, virtio_reg::STATUS as i32));
    asm.emit(sw(0, 10, virtio_reg::QUEUE_SEL as i32));
    asm.emit(addi(11, 0, 16));
    asm.emit(sw(11, 10, virtio_reg::QUEUE_NUM as i32));
    asm.li(11, VDESC);
    asm.emit(sw(11, 10, virtio_reg::QUEUE_DESC_LOW as i32));
    asm.emit(sw(0, 10, virtio_reg::QUEUE_DESC_HIGH as i32));
    asm.li(11, VAVAIL);
    asm.emit(sw(11, 10, virtio_reg::QUEUE_DRIVER_LOW as i32));
    asm.emit(sw(0, 10, virtio_reg::QUEUE_DRIVER_HIGH as i32));
    asm.li(11, VUSED);
    asm.emit(sw(11, 10, virtio_reg::QUEUE_DEVICE_LOW as i32));
    asm.emit(sw(0, 10, virtio_reg::QUEUE_DEVICE_HIGH as i32));
    asm.emit(addi(11, 0, 1));
    asm.emit(sw(11, 10, virtio_reg::QUEUE_READY as i32));
    asm.emit(addi(
        11,
        0,
        (status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK) as i32,
    ));
    asm.emit(sw(11, 10, virtio_reg::STATUS as i32));
}

fn emit_write_desc(asm: &mut Asm, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
    asm.li(12, VDESC + u64::from(idx) * 16);
    asm.li(13, addr);
    asm.emit(sd(13, 12, 0));
    asm.li(13, u64::from(len));
    asm.emit(sw(13, 12, 8));
    asm.emit(addi(13, 0, i32::from(flags)));
    asm.emit(sh(13, 12, 12));
    asm.emit(addi(13, 0, i32::from(next)));
    asm.emit(sh(13, 12, 14));
}

fn virtio_program_asm() -> Asm {
    let mut asm = Asm::new();
    // Fill source buffer with a deterministic pattern.
    asm.li(5, VSRC);
    asm.li(6, 0x1122_3344_5566_7788);
    asm.emit(sd(6, 5, 0));
    asm.li(6, 0xAABB_CCDD_EEFF_0011);
    asm.emit(sd(6, 5, 8));
    asm.li(6, 0x5A5A);
    asm.emit(sh(6, 5, 16));
    emit_marker(&mut asm, b'V');

    emit_virtio_init(&mut asm);

    // Request 1 (OUT sector 0 from VSRC), set up but not yet notified.
    asm.li(5, VHDR);
    asm.li(6, u64::from(req_type::OUT));
    asm.emit(sw(6, 5, 0));
    asm.emit(sw(0, 5, 4));
    asm.emit(sd(0, 5, 8));
    emit_write_desc(&mut asm, 0, VHDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(&mut asm, 1, VSRC, SECTOR_SIZE as u32, desc_flags::NEXT, 2);
    emit_write_desc(&mut asm, 2, VSTATUS, 1, desc_flags::WRITE, 0);
    asm.li(5, VAVAIL);
    asm.emit(sh(0, 5, 0)); // avail flags
    asm.emit(sh(0, 5, 4)); // avail ring[0] = head 0
    asm.emit(addi(6, 0, 1));
    asm.emit(sh(6, 5, 2)); // avail idx = 1
    emit_marker(&mut asm, b'I');

    // QueueNotify triggers the request synchronously.
    asm.li(10, VIRTIO_BASE);
    asm.emit(sw(0, 10, virtio_reg::QUEUE_NOTIFY as i32));
    asm.label("poll1");
    asm.li(5, VUSED);
    asm.emit(lhu(6, 5, 2));
    asm.beq_label(6, 0, "poll1");
    emit_marker(&mut asm, b'D');

    // Request 2 (IN sector 0 into VBUF) is issued after the checkpoint.
    asm.li(5, VHDR);
    asm.emit(sw(0, 5, 0)); // req_type::IN
    asm.emit(sw(0, 5, 4));
    asm.emit(sd(0, 5, 8)); // sector 0
    emit_write_desc(&mut asm, 0, VHDR, 16, desc_flags::NEXT, 1);
    emit_write_desc(
        &mut asm,
        1,
        VBUF,
        SECTOR_SIZE as u32,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    emit_write_desc(&mut asm, 2, VSTATUS, 1, desc_flags::WRITE, 0);
    asm.li(5, VAVAIL);
    asm.emit(sh(0, 5, 0));
    asm.emit(sh(0, 5, 6)); // avail ring[1] = head 0
    asm.emit(addi(6, 0, 2));
    asm.emit(sh(6, 5, 2)); // avail idx = 2
    asm.li(10, VIRTIO_BASE);
    asm.emit(sw(0, 10, virtio_reg::QUEUE_NOTIFY as i32));
    asm.label("poll2");
    asm.li(5, VUSED);
    asm.emit(lhu(6, 5, 2));
    asm.li(7, 2);
    asm.bne_label(6, 7, "poll2");

    // Validate completion status and the disk data delivered by the IN request.
    asm.li(5, VSTATUS);
    asm.emit(lbu(6, 5, 0));
    asm.bne_label(6, 0, "fail");
    asm.li(5, VBUF);
    asm.emit(ld(6, 5, 0));
    asm.li(7, 0x1122_3344_5566_7788);
    asm.bne_label(6, 7, "fail");
    asm.emit(ld(6, 5, 8));
    asm.li(7, 0xAABB_CCDD_EEFF_0011);
    asm.bne_label(6, 7, "fail");
    asm.emit(lhu(6, 5, 16));
    asm.li(7, 0x5A5A);
    asm.bne_label(6, 7, "fail");
    emit_marker(&mut asm, b'R');
    emit_finish(&mut asm, 0x21);
    asm.label("fail");
    emit_marker(&mut asm, b'X');
    emit_finish(&mut asm, 0x7F);
    asm
}

#[test]
fn public_elf_virt_n1_virtio_request_after_checkpoint() {
    let image = Arc::new(
        LoadImage::parse(&elf_from_asm(
            virtio_program_asm(),
            BASE,
            Some(TOHOST),
            true,
        ))
        .unwrap(),
    );
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.ram_size_override = Some(RAM_SIZE);
    config.virtio_blk = Some(VirtioBlkConfig {
        backend: VirtioBlkBackend::Memory(vec![0u8; 4 * SECTOR_SIZE]),
        read_only: false,
    });
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 2000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"VIDR"),
        "unexpected UART: {:?}",
        uninterrupted.uart_tx
    );

    let hook = marker_hook(b"VIDR");
    let (restored, _, checkpoints) = run_machine(config, image, 2000, hook).unwrap();
    assert!(checkpoints >= 4, "expected checkpoints at V/I/D/R");
    assert_continuation_equal("virt-n1-virtio", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// N=4 virt: LR remote invalidation across B, plus a WFI-waiting hart
// ---------------------------------------------------------------------------

fn smp_lr_asm() -> Asm {
    let shared = BASE + 0x9000;
    let mut asm = Asm::new();
    asm.emit(csrr(5, 0xF14)); // mhartid
    asm.bne_label(5, 0, "not0");
    // Hart 0: take a reservation, announce readiness, wait for hart 1 to write.
    asm.li(10, shared);
    asm.emit(lr_d(2, 10));
    asm.li(11, 1);
    asm.emit(sd(11, 10, 8));
    emit_marker(&mut asm, b'A');
    asm.label("wait2");
    asm.emit(ld(12, 10, 8));
    asm.li(13, 2);
    asm.bne_label(12, 13, "wait2");
    asm.li(3, 0x55);
    asm.emit(sc_d(4, 3, 10));
    emit_marker(&mut asm, b'C');
    asm.emit(addi(26, 4, 0x30));
    asm.li(27, UART_BASE);
    asm.emit(sb(26, 27, 0));
    emit_finish(&mut asm, 0x31);

    asm.label("not0");
    asm.li(6, 1);
    asm.bne_label(5, 6, "not1");
    // Hart 1: wait for flag 1, then store to hart 0's reserved span.
    asm.li(10, shared);
    asm.label("wait1");
    asm.emit(ld(12, 10, 8));
    asm.li(13, 1);
    asm.bne_label(12, 13, "wait1");
    asm.li(14, 0xAA);
    asm.emit(sd(14, 10, 0));
    asm.li(11, 2);
    asm.emit(sd(11, 10, 8));
    emit_marker(&mut asm, b'B');
    asm.label("loop_h1");
    asm.emit(jal(0, 0));

    asm.label("not1");
    asm.li(6, 2);
    asm.bne_label(5, 6, "not2");
    // Hart 2: wait in WFI across the checkpoints.
    asm.emit(wfi());
    asm.label("loop_h2");
    asm.emit(jal(0, 0));

    asm.label("not2");
    // Hart 3: idle loop.
    asm.label("loop_h3");
    asm.emit(jal(0, 0));
    asm
}

fn smp_config(num_harts: u32) -> MachineConfig {
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.num_harts = num_harts;
    config.smp_slice_turns = NonZeroU64::new(1).unwrap();
    config.ram_size_override = Some(RAM_SIZE);
    config
}

#[test]
fn public_elf_virt_n4_lr_remote_invalidation_and_wfi_hart_across_checkpoints() {
    let image =
        Arc::new(LoadImage::parse(&elf_from_asm(smp_lr_asm(), BASE, Some(TOHOST), true)).unwrap());
    let config = smp_config(4);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), image.clone(), 4000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"ABC1"),
        "unexpected UART: {:?}",
        uninterrupted.uart_tx
    );
    assert_eq!(uninterrupted.counters.len(), 4);

    let hook = marker_hook(b"ABC");
    let (restored, _, checkpoints) = run_machine(config, image, 4000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("virt-n4-lr-remote", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// ruscv-ref-soc: BootRom/BootFlash/straps, armed watchdog across B
// ---------------------------------------------------------------------------

fn boot_rom_jump_bytes(entry: u64) -> Vec<u8> {
    let mut asm = Asm::new();
    asm.li(5, entry);
    asm.emit(jalr(0, 5, 0));
    asm.resolve()
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect()
}

fn ref_soc_watchdog_asm() -> Asm {
    let mut asm = Asm::new();
    asm.li(10, SYSCON_BASE); // CrgSyscon base 0x0010_0000
    asm.emit(lw(11, 10, crg_reg::RESET_CAUSE as i32));
    asm.emit(addi(12, 0, reset_cause::WDT_RESET as i32));
    asm.bne_label(11, 12, "setup");
    // Watchdog-reset boot path.
    emit_marker(&mut asm, b'X');
    emit_finish(&mut asm, 0x41);
    asm.label("setup");
    // Arm the watchdog, then announce readiness while it is still armed.
    asm.emit(addi(13, 0, 400));
    asm.emit(sw(13, 10, crg_reg::WDT_LOAD as i32));
    asm.emit(addi(13, 0, crg_reg::WDT_CTRL_ENABLE as i32));
    asm.emit(sw(13, 10, crg_reg::WDT_CTRL as i32));
    emit_marker(&mut asm, b'W');
    asm.label("spin");
    asm.emit(jal(0, 0));
    asm
}

#[test]
fn public_elf_ref_soc_armed_watchdog_across_checkpoints() {
    let dram_image = Arc::new(
        LoadImage::parse(&elf_from_asm(
            ref_soc_watchdog_asm(),
            REF_SOC_RAM_BASE,
            Some(TOHOST),
            true,
        ))
        .unwrap(),
    );
    let board = BoardDescriptor::ruscv_ref_soc(
        Arc::from(boot_rom_jump_bytes(REF_SOC_RAM_BASE)),
        Some(Arc::from(&b"RVSFLASH-flash-payload"[..])),
        0x1234_5678_9ABC_DEF0,
    )
    .unwrap();
    let mut config = MachineConfig::new(PlatformKind::Native).with_board(board);
    config.ram_size_override = Some(RAM_SIZE);
    let (uninterrupted, _) = run_uninterrupted(config.clone(), dram_image.clone(), 3000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(
        uninterrupted.uart_tx.starts_with(b"WX"),
        "{:?}",
        uninterrupted.uart_tx
    );
    assert!(uninterrupted
        .events
        .iter()
        .any(|event| matches!(event, PlatformEvent::WatchdogReset)));

    // Checkpoint while armed (W), again mid-spin before expiry, and after the
    // watchdog reset (X).
    let mut saw_w = None;
    let mut saw_x = false;
    let mut mid_done = false;
    let hook = Box::new(
        move |_machine: &Machine,
              boundary: usize,
              _outcomes: &[(u32, StepOutcome)],
              _events: &[PlatformEvent],
              uart: &[u8]| {
            if saw_w.is_none() && uart.contains(&b'W') {
                saw_w = Some(boundary);
                return true;
            }
            if let Some(w) = saw_w {
                if !mid_done && boundary >= w + 80 {
                    mid_done = true;
                    return true;
                }
            }
            if !saw_x && uart.contains(&b'X') {
                saw_x = true;
                return true;
            }
            false
        },
    );
    let (restored, _, checkpoints) = run_machine(config, dram_image, 3000, hook).unwrap();
    assert!(checkpoints >= 3);
    assert_continuation_equal("ref-soc-watchdog", &uninterrupted, &restored);
}

// ---------------------------------------------------------------------------
// Sweep: checkpoint at every eligible boundary of one short SMP program
// ---------------------------------------------------------------------------

fn short_smp_asm() -> Asm {
    let mut asm = Asm::new();
    asm.emit(csrr(5, 0xF14));
    asm.bne_label(5, 0, "hart1");
    emit_marker(&mut asm, b'A');
    asm.emit(addi(6, 0, 2));
    asm.label("loop0");
    asm.emit(addi(6, 6, -1));
    asm.bne_label(6, 0, "loop0");
    emit_marker(&mut asm, b'Z');
    emit_finish(&mut asm, 0x51);
    asm.label("hart1");
    asm.li(6, 1);
    asm.bne_label(5, 6, "hart2");
    emit_marker(&mut asm, b'B');
    asm.label("loop1");
    asm.emit(jal(0, 0));
    asm.label("hart2");
    asm.li(6, 2);
    asm.bne_label(5, 6, "hart3");
    emit_marker(&mut asm, b'C');
    asm.label("loop2");
    asm.emit(jal(0, 0));
    asm.label("hart3");
    emit_marker(&mut asm, b'D');
    asm.label("loop3");
    asm.emit(jal(0, 0));
    asm
}

#[test]
fn public_elf_virt_n4_sweep_every_eligible_boundary() {
    let image = Arc::new(
        LoadImage::parse(&elf_from_asm(short_smp_asm(), BASE, Some(TOHOST), true)).unwrap(),
    );
    let config = smp_config(4);
    let (uninterrupted, steps) = run_uninterrupted(config.clone(), image.clone(), 2000).unwrap();
    assert_eq!(uninterrupted.exit_code, Some(0));
    assert!(steps > 4, "sweep program should have several boundaries");
    for boundary in 0..steps {
        let hook = Box::new(
            move |_machine: &Machine,
                  boundary_index: usize,
                  _outcomes: &[(u32, StepOutcome)],
                  _events: &[PlatformEvent],
                  _uart: &[u8]| { boundary_index == boundary },
        );
        let (restored, _, checkpoints) =
            run_machine(config.clone(), image.clone(), steps + 10, hook).unwrap();
        assert_eq!(
            checkpoints, 1,
            "boundary {boundary} should checkpoint exactly once"
        );
        assert_continuation_equal(
            &format!("virt-n4-sweep-boundary-{boundary}"),
            &uninterrupted,
            &restored,
        );
    }
}
