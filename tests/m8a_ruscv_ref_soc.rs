//! Milestone 8-A acceptance tests for pure-Rust `ruscv-ref-soc` hardware blocks.
//!
//! Covers all 10 M8-A acceptance criteria in `docs/dev-plan.md`:
//! 1. Public CLI cold ROM-only boot (no ELF_FILE) & conflicting DRAM preload entry point
//! 2. Fail-closed CLI and API validation (missing bootrom, oversized ROM/flash, out-of-DRAM, TLM/Flat)
//! 3. `BootRom` fetch/read + write/atomic faults, `BootFlash` reads + fetch/write/atomic faults
//! 4. `CrgSyscon` clock/straps, secondary hart Start/Stop edges, watchdog in WFI and fast_batch
//! 5. Last-cause-wins `reset_cause` (POR/SW/WDT/NDM + W1C) and distinct `ResetKind` time semantics
//! 6. In-run `SysconReset` warm reboot (N=1, SMP, debugger SBA) + coincident precedence
//! 7. `RefDmaAccel` pre-validated DMA, COPY/XOR/CRC32, LR & DirtyPageLog invalidation, PLIC IRQ 16
//! 8. Structured `--trace-mmio` and `--warn-mmio` across `BootRom`/`CrgSyscon`/`BootFlash`/`RefDmaAccel`
//! 9. Replay header bindings (`entry_pc`, `ram_base`, filename-independent `board_rom_flash_straps_sha256`) & alias guard
//! 10. Non-regression check for `ruscv-virt` (`N=1` and SMP)

use ruscv_sim::core::StepOutcome;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_stats;
use ruscv_sim::machine::{
    check_record_path_no_alias, Machine, MachineConfig, MachineError, PlatformKind, ReplayHeader,
    SecondaryHartResetPolicy,
};
use ruscv_sim::physical::{PhysicalBackendError, PhysicalResponseBytes, PhysicalWidth};
use ruscv_sim::platform::{
    crg_reg, ieee_crc32, ref_dma_reg, reset_cause, BoardDescriptor, BoardDeviceRegistration,
    BusAccessContext, FileMmioTraceSink, MmioDevice, MmioTraceFilter, PlatformEvent, ResetKind,
    REF_SOC_BOOT_FLASH_BASE, REF_SOC_BOOT_FLASH_SIZE, REF_SOC_BOOT_ROM_BASE, REF_SOC_BOOT_ROM_SIZE,
    REF_SOC_CRG_SYSCON_BASE, REF_SOC_DMA_BASE, REF_SOC_PLIC_BASE, REF_SOC_PLIC_DMA_SOURCE,
    REF_SOC_RAM_BASE, REF_SOC_UART_BASE,
};
use ruscv_sim::{IsaProfile, Transport, ZeroDelayRam};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Minimal RV64I/A/Zicsr instruction encoders
// ---------------------------------------------------------------------------

const fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}
const fn addiw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x1B
}
const fn lui(rd: u32, imm20: u32) -> u32 {
    ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x37
}
const fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}
const fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
}
const fn or(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (6 << 12) | (rd << 7) | 0x33
}
const fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
}
const fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
}
const fn lb(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x03
}
const fn sb(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | ((u & 0x1F) << 7) | 0x23
}
const fn sw(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1F) << 7) | 0x23
}
const fn sd(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
}
const fn lr_w(rd: u32, rs1: u32) -> u32 {
    (0b00010 << 27) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
}
const fn sc_w(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b00011 << 27) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
}
const fn amoswap_w(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b00001 << 27) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x2F
}
const fn beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0x1FFF;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
const fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0x1FFF;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (1 << 12)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
const fn jal(rd: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0x1F_FFFF;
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
const fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}
const fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}
const fn wfi() -> u32 {
    0x1050_0073
}
const fn mret() -> u32 {
    0x3020_0073
}

fn encode_words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn load_u32_imm(out: &mut Vec<u32>, rd: u32, val: u32) {
    let lo = (val & 0xFFF) as i32;
    let hi = if lo >= 0x800 {
        val.wrapping_add(0x1000) >> 12
    } else {
        val >> 12
    };
    let lo_s = if lo >= 0x800 { lo - 0x1000 } else { lo };
    if hi != 0 {
        out.push(lui(rd, hi));
        if lo_s != 0 {
            out.push(addiw(rd, rd, lo_s));
        }
        if (val & 0x8000_0000) != 0 {
            // Zero-extend 32-bit address into 64-bit register on RV64.
            out.push(slli(rd, rd, 32));
            out.push(srli(rd, rd, 32));
        }
    } else {
        out.push(addi(rd, 0, lo_s));
    }
}

fn emit_poweroff(out: &mut Vec<u32>, code: u32) {
    load_u32_imm(out, 28, REF_SOC_CRG_SYSCON_BASE as u32);
    if code == 0 {
        load_u32_imm(out, 29, 0x5555);
    } else {
        load_u32_imm(out, 29, (code << 16) | 0x3333);
    }
    out.push(sw(28, 29, crg_reg::SYSCON_POWEROFF as i32));
    out.push(jal(0, 0));
}

fn build_elf(base: u64, entry: u64, code: &[u8]) -> Vec<u8> {
    let mut ehdr = Vec::with_capacity(64);
    ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
    ehdr.extend_from_slice(&[0u8; 9]);
    ehdr.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    ehdr.extend_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    ehdr.extend_from_slice(&1u32.to_le_bytes());
    ehdr.extend_from_slice(&entry.to_le_bytes());
    ehdr.extend_from_slice(&64u64.to_le_bytes());
    ehdr.extend_from_slice(&0u64.to_le_bytes());
    ehdr.extend_from_slice(&0u32.to_le_bytes());
    ehdr.extend_from_slice(&64u16.to_le_bytes());
    ehdr.extend_from_slice(&56u16.to_le_bytes());
    ehdr.extend_from_slice(&1u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());
    ehdr.extend_from_slice(&0u16.to_le_bytes());

    let mut phdr = Vec::with_capacity(56);
    phdr.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    phdr.extend_from_slice(&7u32.to_le_bytes()); // PF_R|W|X
    phdr.extend_from_slice(&0x1000u64.to_le_bytes());
    phdr.extend_from_slice(&base.to_le_bytes());
    phdr.extend_from_slice(&base.to_le_bytes());
    phdr.extend_from_slice(&(code.len() as u64).to_le_bytes());
    phdr.extend_from_slice(&((code.len().max(0x1000)) as u64).to_le_bytes());
    phdr.extend_from_slice(&0x1000u64.to_le_bytes());

    let mut elf = Vec::with_capacity(0x1000 + code.len());
    elf.extend_from_slice(&ehdr);
    elf.extend_from_slice(&phdr);
    elf.resize(0x1000, 0);
    elf.extend_from_slice(code);
    elf
}

fn read_replay_header(path: &Path) -> ReplayHeader {
    let text = std::fs::read_to_string(path).expect("read replay file");
    let first = text.lines().next().expect("header line");
    let val: serde_json::Value = serde_json::from_str(first).expect("valid header json");
    serde_json::from_value(val["header"].clone()).expect("ReplayHeader")
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_ruscv-sim")
}

struct RbbDmiClient {
    stream: std::net::TcpStream,
    state: ruscv_sim::TapState,
}

impl RbbDmiClient {
    fn connect(port: u16) -> Self {
        let mut last_err = None;
        for _ in 0..50 {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => {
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
                    return client;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
        panic!("failed to connect RBB on port {port}: {last_err:?}");
    }

    fn exchange(&mut self, byte: u8) -> bool {
        use std::io::{Read, Write};
        self.stream.write_all(&[byte]).unwrap();
        let mut reply = [0u8; 1];
        self.stream.read_exact(&mut reply).unwrap();
        reply[0] == b'1'
    }

    fn stream_write(&mut self, byte: u8) {
        use std::io::Write;
        self.stream.write_all(&[byte]).unwrap();
    }

    fn clock(&mut self, tms: bool, tdi: bool, read_tdo: bool) -> bool {
        let base = b'0' | u8::from(tdi) | (u8::from(tms) << 1);
        self.stream_write(base);
        let tdo = if read_tdo { self.exchange(b'R') } else { false };
        self.stream_write(base | 4);
        self.state = Self::next_state(self.state, tms);
        tdo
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
        let _ = self.shift(0x11, 5);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, value, 2), 41);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let status = self.shift(Self::dmi_req(addr, 0, 0), 41);
        assert_eq!(status & 3, 0, "DMI write {addr:#x} failed: {status:#x}");
    }

    fn dmi_read(&mut self, addr: u8) -> u32 {
        self.goto(ruscv_sim::TapState::ShiftIr);
        let _ = self.shift(0x11, 5);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, 0, 1), 41);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let resp = self.shift(Self::dmi_req(addr, 0, 0), 41);
        assert_eq!(resp & 3, 0, "DMI read {addr:#x} failed: {resp:#x}");
        ((resp >> 2) & 0xFFFF_FFFF) as u32
    }

    fn sba_read32(&mut self, addr: u64) -> u32 {
        self.dmi_write(0x38, (2 << 17) | (1 << 20)); // sbaccess=word, sbreadonaddr
        self.dmi_write(0x3a, (addr >> 32) as u32);
        self.dmi_write(0x39, addr as u32);
        self.dmi_read(0x3c)
    }

    fn dmi_write_no_poll(&mut self, addr: u8, value: u32) {
        self.goto(ruscv_sim::TapState::ShiftIr);
        let _ = self.shift(0x11, 5);
        self.goto(ruscv_sim::TapState::ShiftDr);
        let _ = self.shift(Self::dmi_req(addr, value, 2), 41);
    }

    fn sba_write32(&mut self, addr: u64, val: u32) {
        self.dmi_write(0x38, 2 << 17); // sbaccess=word
        self.dmi_write(0x3a, (addr >> 32) as u32);
        self.dmi_write(0x39, addr as u32);
        self.dmi_write(0x3c, val);
    }

    fn sba_write32_no_poll(&mut self, addr: u64, val: u32) {
        self.dmi_write(0x38, 2 << 17); // sbaccess=word
        self.dmi_write(0x3a, (addr >> 32) as u32);
        self.dmi_write(0x39, addr as u32);
        self.dmi_write_no_poll(0x3c, val);
    }

    fn quit(&mut self) {
        self.stream_write(b'Q');
    }
}

/// An RBB server config that binds an ephemeral port itself (port 0) and
/// publishes the bound port, plus the slot to read it from.
///
/// Picking a "free" port by binding and dropping a probe listener races with
/// every other test in this process: between the drop and the simulator's own
/// bind another server can take the port, so the simulator fails to bind and
/// the client talks to the wrong server. Letting the simulator bind port 0
/// leaves no such window.
fn ephemeral_rbb() -> (
    ruscv_sim::RemoteBitbangConfig,
    Arc<std::sync::atomic::AtomicU16>,
) {
    let bound = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let mut config = ruscv_sim::RemoteBitbangConfig::listen(0).halted(true);
    config.bound_port = Some(Arc::clone(&bound));
    (config, bound)
}

/// Waits until the simulator has bound its RBB listener and returns the port.
fn wait_bound_port(bound: &std::sync::atomic::AtomicU16) -> u16 {
    let start = std::time::Instant::now();
    loop {
        let port = bound.load(std::sync::atomic::Ordering::Acquire);
        if port != 0 {
            return port;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "RBB server did not bind a port"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

// ---------------------------------------------------------------------------
// 1. Public CLI cold ROM-only boot & conflicting DRAM preload entry point
// ---------------------------------------------------------------------------

#[test]
fn cli_rom_only_cold_boot_and_conflicting_preload_entry() {
    let tmp = tempfile::tempdir_in("target").unwrap();
    // ROM reads CrgSyscon.CLK_PLL_STATUS, BOOT_STRAPS, BootFlash word 0, writes UART 'R', powers off with code 0.
    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    rom.push(lw(11, 10, crg_reg::CLK_PLL_STATUS as i32));
    rom.push(addi(12, 0, 3));
    let br_pll = rom.len();
    rom.push(0);
    rom.push(ld(13, 10, crg_reg::BOOT_STRAPS_LO as i32));
    rom.push(addi(14, 0, 0x5A));
    let br_strap = rom.len();
    rom.push(0);
    load_u32_imm(&mut rom, 15, REF_SOC_BOOT_FLASH_BASE as u32);
    rom.push(lw(16, 15, 0));
    load_u32_imm(&mut rom, 17, 0xCAFE_BABE);
    // Zero-extend `lw` result before comparing against zero-extended imm.
    rom.push(slli(16, 16, 32));
    rom.push(srli(16, 16, 32));
    let br_flash = rom.len();
    rom.push(0);
    load_u32_imm(&mut rom, 18, REF_SOC_UART_BASE as u32);
    rom.push(addi(19, 0, b'R' as i32));
    rom.push(sb(18, 19, 0));
    emit_poweroff(&mut rom, 0);
    let fail_idx = rom.len();
    emit_poweroff(&mut rom, 9);
    rom[br_pll] = bne(11, 12, ((fail_idx - br_pll) * 4) as i32);
    rom[br_strap] = bne(13, 14, ((fail_idx - br_strap) * 4) as i32);
    rom[br_flash] = bne(16, 17, ((fail_idx - br_flash) * 4) as i32);

    let rom_path = tmp.path().join("rom.bin");
    let flash_path = tmp.path().join("flash.bin");
    let replay_path = tmp.path().join("replay.jsonl");
    std::fs::write(&rom_path, encode_words(&rom)).unwrap();
    std::fs::write(&flash_path, 0xCAFE_BABEu32.to_le_bytes()).unwrap();

    // Cold ROM-only boot (NO positional ELF_FILE).
    let out = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_path.to_str().unwrap(),
            "--boot-flash",
            flash_path.to_str().unwrap(),
            "--boot-straps",
            "0x5a",
            "--ram-size",
            "1M",
            "--record-inputs",
            replay_path.to_str().unwrap(),
            "--max-cycles",
            "2000",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "ROM-only boot failed: stdout={stdout} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("R"), "expected UART 'R' in stdout={stdout}");
    assert!(stdout.contains("Status:     SUCCESS"), "{stdout}");

    let hdr = read_replay_header(&replay_path);
    assert_eq!(hdr.entry_pc, REF_SOC_BOOT_ROM_BASE);
    assert_eq!(hdr.ram_base, REF_SOC_RAM_BASE);
    assert_eq!(hdr.board_id, "ruscv-ref-soc");
    assert_eq!(hdr.secondary_hart_reset_policy, "SecondaryParkedAtReset");

    // Now supply a conflicting DRAM ELF whose entry_point is 0x8000_0400 (which
    // would poweroff with code 77 if Hart 0 ever jumped to it). Hart 0 MUST
    // still reset to 0x0001_0000 and poweroff with code 0!
    let mut bad_dram = Vec::new();
    emit_poweroff(&mut bad_dram, 77);
    let elf_bytes = build_elf(
        REF_SOC_RAM_BASE + 0x400,
        REF_SOC_RAM_BASE + 0x400,
        &encode_words(&bad_dram),
    );
    let elf_path = tmp.path().join("conflict.elf");
    let replay2 = tmp.path().join("replay2.jsonl");
    std::fs::write(&elf_path, &elf_bytes).unwrap();
    let out2 = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_path.to_str().unwrap(),
            "--boot-flash",
            flash_path.to_str().unwrap(),
            "--boot-straps",
            "0x5a",
            "--ram-size",
            "1M",
            "--record-inputs",
            replay2.to_str().unwrap(),
            "--max-cycles",
            "2000",
            elf_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "conflicting ELF boot failed: {stdout2}"
    );
    let hdr2 = read_replay_header(&replay2);
    assert_eq!(hdr2.entry_pc, REF_SOC_BOOT_ROM_BASE);
    assert_eq!(hdr2.ram_base, REF_SOC_RAM_BASE);
}

// ---------------------------------------------------------------------------
// 2. Fail-closed CLI and API rejections
// ---------------------------------------------------------------------------

#[test]
fn fail_closed_validation_rejects_invalid_ref_soc_configs() {
    let tmp = tempfile::tempdir_in("target").unwrap();
    let small_rom = tmp.path().join("small.rom");
    let big_rom = tmp.path().join("big.rom");
    let big_flash = tmp.path().join("big.flash");
    let dummy_elf = tmp.path().join("dummy.elf");
    std::fs::write(&small_rom, [0x13u8, 0, 0, 0]).unwrap();
    std::fs::write(&big_rom, vec![0u8; REF_SOC_BOOT_ROM_SIZE + 1]).unwrap();
    // Use sparse write via set_len for 32 MiB + 1.
    {
        let f = std::fs::File::create(&big_flash).unwrap();
        f.set_len((REF_SOC_BOOT_FLASH_SIZE + 1) as u64).unwrap();
    }
    let elf_bytes = build_elf(
        REF_SOC_RAM_BASE,
        REF_SOC_RAM_BASE,
        &encode_words(&[jal(0, 0)]),
    );
    std::fs::write(&dummy_elf, &elf_bytes).unwrap();

    // Missing --bootrom on ruscv-ref-soc
    let o = Command::new(bin_path())
        .args(["run", "--board", "ruscv-ref-soc"])
        .output()
        .unwrap();
    assert!(!o.status.success());

    // BootRom > 64 KiB
    let o = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            big_rom.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());

    // BootFlash > 32 MiB
    let o = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            small_rom.to_str().unwrap(),
            "--boot-flash",
            big_flash.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());

    // --bootrom / --boot-flash / --boot-straps rejected on ruscv-virt
    for extra in [
        vec!["--bootrom", small_rom.to_str().unwrap()],
        vec!["--boot-flash", small_rom.to_str().unwrap()],
        vec!["--boot-straps", "1"],
    ] {
        let mut cmd = Command::new(bin_path());
        cmd.arg("run").arg(&dummy_elf);
        cmd.args(extra);
        assert!(!cmd.output().unwrap().status.success());
    }

    // --transport tlm rejected on ruscv-ref-soc
    let o = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            small_rom.to_str().unwrap(),
            "--transport",
            "tlm",
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());

    // Out-of-DRAM preload rejected
    let oob_elf = tmp.path().join("oob.elf");
    std::fs::write(
        &oob_elf,
        build_elf(0x7000_0000, 0x7000_0000, &encode_words(&[jal(0, 0)])),
    )
    .unwrap();
    let o = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            small_rom.to_str().unwrap(),
            "--ram-size",
            "1M",
            oob_elf.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!o.status.success());

    // API: BoardDescriptor::ruscv_ref_soc oversized ROM/flash fail closed
    assert!(BoardDescriptor::ruscv_ref_soc(
        Arc::from(vec![0u8; REF_SOC_BOOT_ROM_SIZE + 1]),
        None,
        0
    )
    .is_err());
    assert!(BoardDescriptor::ruscv_ref_soc(
        Arc::from([0u8; 4]),
        Some(Arc::from(vec![0u8; REF_SOC_BOOT_FLASH_SIZE + 1])),
        0
    )
    .is_err());

    // API: Transport::Tlm and PlatformKind::Flat return MachineError::UnsupportedTransport
    let board =
        BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&[jal(0, 0)])), None, 0).unwrap();
    let img = Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE));

    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native).with_board(board.clone());
    tlm_cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    tlm_cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(tlm_cfg);
    assert!(matches!(
        m.install(img.clone()),
        Err(MachineError::UnsupportedTransport)
    ));

    let mut flat_cfg = MachineConfig::new(PlatformKind::Flat).with_board(board);
    flat_cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(flat_cfg);
    assert!(matches!(
        m.install(img),
        Err(MachineError::UnsupportedTransport)
    ));
}

// ---------------------------------------------------------------------------
// 3. BootRom & BootFlash fault classification
// ---------------------------------------------------------------------------

#[test]
fn boot_rom_and_flash_fault_classification() {
    // Trap handler at 0x8000_0100: record mcause in t3 (x28), mepc+4 in mepc, mret.
    // Test sequence in BootRom:
    //  1. sw to BootRom -> StoreAccessFault (7)
    //  2. lr.w from BootRom -> LoadAccessFault (5)
    //  3. sc.w to BootRom -> StoreAccessFault (7)
    //  4. amoswap.w to BootRom -> StoreAccessFault (7)
    //  5. lw from BootFlash -> succeeds (0x1234_5678)
    //  6. sw to BootFlash -> StoreAccessFault (7)
    //  7. lr.w from BootFlash -> LoadAccessFault (5)
    //  8. sc.w to BootFlash -> StoreAccessFault (7)
    //  9. amoswap.w to BootFlash -> StoreAccessFault (7)
    // 10. jump to BootFlash -> InstructionAccessFault (1) (trap handler redirects to pass!)
    let mut rom = Vec::new();
    // Install mtvec = 0x8000_0100
    load_u32_imm(&mut rom, 10, (REF_SOC_RAM_BASE + 0x100) as u32);
    rom.push(csrrw(0, 0x305, 10)); // mtvec
                                   // Trap counter in s0 (x8), fault bitmask/log buffer at 0x8000_0200 in s1 (x9)
    rom.push(addi(8, 0, 0));
    load_u32_imm(&mut rom, 9, (REF_SOC_RAM_BASE + 0x200) as u32);

    // BootRom addr in a0 (x10), BootFlash addr in a1 (x11)
    load_u32_imm(&mut rom, 10, REF_SOC_BOOT_ROM_BASE as u32);
    load_u32_imm(&mut rom, 11, REF_SOC_BOOT_FLASH_BASE as u32);

    rom.push(sw(10, 0, 0x80)); // 0: BootRom write -> mcause 7
    rom.push(lr_w(12, 10)); // 1: BootRom LR -> mcause 5
    rom.push(sc_w(12, 10, 0)); // 2: BootRom SC -> mcause 7
    rom.push(amoswap_w(12, 10, 0)); // 3: BootRom AMO -> mcause 7
    rom.push(lw(13, 11, 0)); // ok: BootFlash data read
    load_u32_imm(&mut rom, 14, 0x1234_5678);
    rom.push(bne(13, 14, 24)); // skip to fail if wrong
    rom.push(sw(11, 0, 0)); // 4: BootFlash write -> mcause 7
    rom.push(lr_w(12, 11)); // 5: BootFlash LR -> mcause 5
    rom.push(sc_w(12, 11, 0)); // 6: BootFlash SC -> mcause 7
    rom.push(amoswap_w(12, 11, 0)); // 7: BootFlash AMO -> mcause 7
                                    // Fetch from BootFlash -> InstructionAccessFault (1)
    rom.push(jalr(0, 11, 0));
    // Pad fail target (we jump over via trap handler)
    let pass_off = 0x8000_0300u32;
    let _ = pass_off;

    // Rebuild trap handler cleanly in DRAM at 0x8000_0100:
    // Save mcause to 0x8000_0200 + 4*s0; s0++; if mcause == 1, jump to 0x8000_0300; else mepc += 4; mret.
    let mut trap = vec![
        csrrs(28, 0x342, 0), // t3 = mcause
        slli(29, 8, 2),      // t4 = s0 * 4
        or(29, 29, 9),       // works because s1 is 0x8000_0200 aligned!
        sw(29, 28, 0),
        addi(8, 8, 1),
        addi(30, 0, 1),
    ];
    let br_inst_fault = trap.len();
    trap.push(0);
    trap.push(csrrs(31, 0x341, 0)); // mepc
    trap.push(addi(31, 31, 4));
    trap.push(csrrw(0, 0x341, 31));
    trap.push(mret());
    let inst_fault_idx = trap.len();
    trap[br_inst_fault] = beq(28, 30, ((inst_fault_idx - br_inst_fault) * 4) as i32);
    emit_poweroff(&mut trap, 0);

    // Fix BootRom branch to poweroff(9) on BootFlash read mismatch.
    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, (REF_SOC_RAM_BASE + 0x100) as u32);
    rom.push(csrrw(0, 0x305, 10));
    rom.push(addi(8, 0, 0));
    load_u32_imm(&mut rom, 9, (REF_SOC_RAM_BASE + 0x200) as u32);
    load_u32_imm(&mut rom, 10, REF_SOC_BOOT_ROM_BASE as u32);
    load_u32_imm(&mut rom, 11, REF_SOC_BOOT_FLASH_BASE as u32);
    rom.push(sw(10, 0, 0x80)); // mcause 7
    rom.push(lr_w(12, 10)); // mcause 5
    rom.push(sc_w(12, 10, 0)); // mcause 7
    rom.push(amoswap_w(12, 10, 0)); // mcause 7
    rom.push(lw(13, 11, 0));
    load_u32_imm(&mut rom, 14, 0x1234_5678);
    let br_bad = rom.len();
    rom.push(0);
    rom.push(sw(11, 0, 0)); // mcause 7
    rom.push(lr_w(12, 11)); // mcause 5
    rom.push(sc_w(12, 11, 0)); // mcause 7
    rom.push(amoswap_w(12, 11, 0)); // mcause 7
    rom.push(jalr(0, 11, 0)); // mcause 1 -> trap handler powers off 0
    let bad_idx = rom.len();
    rom[br_bad] = bne(13, 14, ((bad_idx - br_bad) * 4) as i32);
    emit_poweroff(&mut rom, 9);

    let board = BoardDescriptor::ruscv_ref_soc(
        Arc::from(encode_words(&rom)),
        Some(Arc::from(0x1234_5678u32.to_le_bytes())),
        0,
    )
    .unwrap();
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    cfg.boot_blobs.push(ruscv_sim::BootBlob {
        paddr: REF_SOC_RAM_BASE + 0x100,
        bytes: encode_words(&trap),
    });

    let m = Machine::new(cfg);
    m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
        .unwrap();
    m.resume().unwrap();
    let mut powered_off = None;
    for _ in 0..200 {
        let t = m.step(false).unwrap();
        if let Some(ev) = t
            .events()
            .iter()
            .find(|e| matches!(e, PlatformEvent::SysconPoweroff(_)))
        {
            powered_off = Some(ev.clone());
            break;
        }
    }
    assert_eq!(powered_off, Some(PlatformEvent::SysconPoweroff(0)));
    let mem = m.memory().unwrap();
    let mem = mem.lock().unwrap();
    let expected = [7u32, 5, 7, 7, 7, 5, 7, 7, 1];
    for (i, &exp) in expected.iter().enumerate() {
        let got = mem.read_word(0x200 + (i as u64) * 4).unwrap();
        assert_eq!(got, exp, "trap[{i}] mcause mismatch");
    }
}

// ---------------------------------------------------------------------------
// 4 & 5. CrgSyscon watchdog (WFI + fast_batch), hart start/stop, reset_cause & ResetKind
// ---------------------------------------------------------------------------

#[test]
fn crg_syscon_watchdog_in_wfi_and_fast_batch_and_reset_kinds() {
    // Part A: Watchdog fires during WFI settle_wait, setting WDT_RESET and preserving virtual_time.
    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    // Read reset_cause; if == WDT_RESET (3), store virtual sentinel in DRAM 0x8000_0000 and poweroff(0).
    rom.push(lw(11, 10, crg_reg::RESET_CAUSE as i32));
    rom.push(addi(12, 0, reset_cause::WDT_RESET as i32));
    let br_wdt = rom.len();
    rom.push(0);
    // Must be POR (1) on cold boot.
    rom.push(addi(13, 0, reset_cause::POR as i32));
    let br_bad = rom.len();
    rom.push(0);
    // Arm watchdog for 50 ticks and execute WFI.
    rom.push(addi(14, 0, 50));
    rom.push(sw(10, 14, crg_reg::WDT_LOAD as i32));
    rom.push(addi(15, 0, crg_reg::WDT_CTRL_ENABLE as i32));
    rom.push(sw(10, 15, crg_reg::WDT_CTRL as i32));
    rom.push(wfi());
    rom.push(jal(0, 0));
    let wdt_idx = rom.len();
    rom[br_wdt] = beq(11, 12, ((wdt_idx - br_wdt) * 4) as i32);
    // W1C clear reset_cause and confirm it reads 0.
    rom.push(sw(10, 11, crg_reg::RESET_CAUSE as i32));
    rom.push(lw(16, 10, crg_reg::RESET_CAUSE as i32));
    let br_w1c_bad = rom.len();
    rom.push(0);
    emit_poweroff(&mut rom, 0);
    let bad_idx = rom.len();
    rom[br_bad] = bne(11, 13, ((bad_idx - br_bad) * 4) as i32);
    rom[br_w1c_bad] = bne(16, 0, ((bad_idx - br_w1c_bad) * 4) as i32);
    emit_poweroff(&mut rom, 5);

    let board = BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&rom)), None, 0).unwrap();
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(cfg.clone());
    m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
        .unwrap();
    m.resume().unwrap();

    let mut saw_wdt = false;
    let mut exited = None;
    for _ in 0..100 {
        let t = m.step(false).unwrap();
        if matches!(t.hart().outcome, StepOutcome::Waiting) {
            drop(t);
            assert_eq!(
                m.settle_wait().unwrap(),
                ruscv_sim::machine::WaitSettlement::Jumped
            );
            assert_eq!(
                m.mtime().unwrap(),
                0,
                "watchdog settle_wait must reset mtime to 0"
            );
            assert!(
                m.virtual_time().unwrap() >= 50,
                "watchdog settle_wait must preserve monotonic virtual_time"
            );
            continue;
        }
        if t.events().contains(&PlatformEvent::WatchdogReset) {
            saw_wdt = true;
            assert!(
                m.virtual_time().unwrap() >= 50,
                "watchdog must preserve monotonic virtual_time"
            );
        }
        if let Some(ev) = t
            .events()
            .iter()
            .find(|e| matches!(e, PlatformEvent::SysconPoweroff(_)))
        {
            exited = Some(ev.clone());
            break;
        }
    }
    assert!(saw_wdt);
    assert_eq!(exited, Some(PlatformEvent::SysconPoweroff(0)));

    // Part B: Watchdog fires during an active run_fast_batch loop in DRAM!
    let mut dram_loop = Vec::new();
    load_u32_imm(&mut dram_loop, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    dram_loop.push(addi(14, 0, 200));
    dram_loop.push(sw(10, 14, crg_reg::WDT_LOAD as i32));
    dram_loop.push(addi(15, 0, crg_reg::WDT_CTRL_ENABLE as i32));
    dram_loop.push(sw(10, 15, crg_reg::WDT_CTRL as i32));
    dram_loop.push(jal(0, 0)); // tight fast-batch loop in DRAM

    let mut rom_b = Vec::new();
    load_u32_imm(&mut rom_b, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    rom_b.push(lw(11, 10, crg_reg::RESET_CAUSE as i32));
    rom_b.push(addi(12, 0, reset_cause::WDT_RESET as i32));
    let br_b_wdt = rom_b.len();
    rom_b.push(0);
    // Jump into DRAM loop
    load_u32_imm(&mut rom_b, 13, REF_SOC_RAM_BASE as u32);
    rom_b.push(jalr(0, 13, 0));
    let b_wdt_idx = rom_b.len();
    rom_b[br_b_wdt] = beq(11, 12, ((b_wdt_idx - br_b_wdt) * 4) as i32);
    emit_poweroff(&mut rom_b, 0);

    let board_b = BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&rom_b)), None, 0).unwrap();
    let mut cfg_b = MachineConfig::new(PlatformKind::Native).with_board(board_b);
    cfg_b.ram_size_override = Some(0x10000);
    let img_b = Arc::new(
        LoadImage::from_raw_binary(
            REF_SOC_RAM_BASE,
            REF_SOC_RAM_BASE,
            &encode_words(&dram_loop),
        )
        .unwrap(),
    );
    let res_b = load_and_run_image_with_config_and_stats(
        img_b,
        cfg_b,
        Some(1000),
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        res_b.exit_code, 0,
        "fast-batch watchdog run failed: {res_b:?}"
    );
    assert!(res_b.error.is_none());

    // Part C: Ndm reset carries NDM_RESET (4) across remote_bitbang DMI session
    // while keeping dmactive=1 and haltreq latched.
    let board_c =
        BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&[jal(0, 0)])), None, 0).unwrap();
    let mut cfg_c = MachineConfig::new(PlatformKind::Native).with_board(board_c);
    cfg_c.ram_size_override = Some(0x10000);
    let (port_c_rbb, port_c_bound) = ephemeral_rbb();
    let handle_c = std::thread::spawn(move || {
        load_and_run_image_with_config_and_stats(
            Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)),
            cfg_c,
            Some(5000),
            None,
            None,
            false,
            Some(port_c_rbb),
            None,
            None,
        )
    });
    let mut cli_c = RbbDmiClient::connect(wait_bound_port(&port_c_bound));
    cli_c.dmi_write(0x10, 0x8000_0001); // dmactive=1, haltreq=1
    assert_eq!(
        cli_c.sba_read32(REF_SOC_CRG_SYSCON_BASE + crg_reg::RESET_CAUSE),
        reset_cause::POR
    );
    // Rising edge ndmreset=1 triggers fresh_reset_with_kind(ResetKind::Ndm); keep haltreq=1.
    cli_c.dmi_write(0x10, 0x8000_0003);
    // Deassert ndmreset=0 while keeping dmactive=1, haltreq=1.
    cli_c.dmi_write(0x10, 0x8000_0001);
    assert_eq!(
        cli_c.sba_read32(REF_SOC_CRG_SYSCON_BASE + crg_reg::RESET_CAUSE),
        reset_cause::NDM_RESET,
        "NDM reset must latch NDM_RESET=4 across fresh_reset_with_kind(Ndm)"
    );
    // DM session state preserved: dmactive stays 1 and haltreq stays latched.
    assert_eq!(cli_c.dmi_read(0x10) & 1, 1);
    cli_c.quit();
    let _ = handle_c.join().unwrap();
}

// ---------------------------------------------------------------------------
// 6. In-run SysconReset warm reboot (N=1, SMP, debugger SBA) & coincident precedence
// ---------------------------------------------------------------------------

#[test]
fn syscon_reset_warm_reboot_n1_smp_sba_and_coincident_precedence() {
    // ROM checks RESET_CAUSE:
    //   POR (1) -> write SYSCON_REBOOT (0x7777) -> in-run warm Software reset!
    //   SW_RESET (2) -> poweroff(42)!
    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    rom.push(lw(11, 10, crg_reg::RESET_CAUSE as i32));
    rom.push(addi(12, 0, reset_cause::SW_RESET as i32));
    let br_sw = rom.len();
    rom.push(0);
    // POR -> trigger SYSCON_REBOOT
    load_u32_imm(&mut rom, 13, 0x7777);
    rom.push(sw(10, 13, crg_reg::SYSCON_REBOOT as i32));
    rom.push(jal(0, 0));
    let sw_idx = rom.len();
    rom[br_sw] = beq(11, 12, ((sw_idx - br_sw) * 4) as i32);
    emit_poweroff(&mut rom, 42);

    // N = 1
    let board1 = BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&rom)), None, 0).unwrap();
    let mut cfg1 = MachineConfig::new(PlatformKind::Native).with_board(board1);
    cfg1.ram_size_override = Some(0x10000);
    let res1 = load_and_run_image_with_config_and_stats(
        Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)),
        cfg1,
        Some(500),
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        res1.exit_code, 42,
        "N=1 warm reboot must continue to poweroff(42)"
    );
    assert!(res1.error.is_none());

    // SMP (N = 2): Hart 0 starts Hart 1, Hart 1 sets flag in DRAM, Hart 0 sees flag and triggers SYSCON_REBOOT;
    // after warm reboot Hart 1 is parked again and RESET_CAUSE == SW_RESET -> poweroff(42).
    let mut rom_smp = Vec::new();
    rom_smp.push(csrrs(1, 0xF14, 0)); // mhartid
    let br_h1 = rom_smp.len();
    rom_smp.push(0);
    // Hart 0:
    load_u32_imm(&mut rom_smp, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    rom_smp.push(lw(11, 10, crg_reg::RESET_CAUSE as i32));
    rom_smp.push(addi(12, 0, reset_cause::SW_RESET as i32));
    let br_sw_smp = rom_smp.len();
    rom_smp.push(0);
    // Start hart 1 at 0x0001_0000 (secondary path writes DRAM flag)
    load_u32_imm(&mut rom_smp, 13, REF_SOC_BOOT_ROM_BASE as u32);
    rom_smp.push(sd(
        10,
        13,
        (crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE) as i32,
    ));
    rom_smp.push(addi(14, 0, crg_reg::HART_CTRL_START as i32));
    rom_smp.push(sw(
        10,
        14,
        (crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE + crg_reg::HART_CTRL_OFF) as i32,
    ));
    // Wait for DRAM[0] == 1
    load_u32_imm(&mut rom_smp, 15, REF_SOC_RAM_BASE as u32);
    let wait_idx = rom_smp.len();
    rom_smp.push(lw(16, 15, 0));
    let br_wait = rom_smp.len();
    rom_smp.push(beq(
        16,
        0,
        ((wait_idx as isize - br_wait as isize) * 4) as i32,
    ));
    // Trigger warm reboot
    load_u32_imm(&mut rom_smp, 17, 0x7777);
    rom_smp.push(sw(10, 17, crg_reg::SYSCON_REBOOT as i32));
    rom_smp.push(jal(0, 0));
    // SW_RESET branch: check hart 1 is parked (HART_CTRL[1] == 0) then poweroff(42)
    let sw_smp_idx = rom_smp.len();
    rom_smp[br_sw_smp] = beq(11, 12, ((sw_smp_idx - br_sw_smp) * 4) as i32);
    rom_smp.push(lw(
        18,
        10,
        (crg_reg::HART_WINDOW_BASE + crg_reg::HART_WINDOW_STRIDE + crg_reg::HART_CTRL_OFF) as i32,
    ));
    let br_park_bad = rom_smp.len();
    rom_smp.push(0);
    emit_poweroff(&mut rom_smp, 42);
    let park_bad_idx = rom_smp.len();
    rom_smp[br_park_bad] = bne(18, 0, ((park_bad_idx - br_park_bad) * 4) as i32);
    emit_poweroff(&mut rom_smp, 7);
    // Hart 1 branch: write 1 to DRAM[0] and park loop
    let h1_idx = rom_smp.len();
    rom_smp[br_h1] = bne(1, 0, ((h1_idx - br_h1) * 4) as i32);
    load_u32_imm(&mut rom_smp, 20, REF_SOC_RAM_BASE as u32);
    rom_smp.push(addi(21, 0, 1));
    rom_smp.push(sw(20, 21, 0));
    rom_smp.push(wfi());
    rom_smp.push(jal(0, -4));

    let board_smp =
        BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&rom_smp)), None, 0).unwrap();
    let mut cfg_smp = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_board(board_smp);
    cfg_smp.ram_size_override = Some(0x10000);
    assert_eq!(
        cfg_smp.secondary_hart_reset_policy,
        SecondaryHartResetPolicy::SecondaryParkedAtReset
    );
    let res_smp = load_and_run_image_with_config_and_stats(
        Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)),
        cfg_smp,
        Some(1000),
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(res_smp.exit_code, 42, "SMP warm reboot failed: {res_smp:?}");

    // Debugger SBA write to SYSCON_REBOOT on ruscv-ref-soc performs in-run warm
    // reset (SW_RESET) instead of exiting, then SBA poweroff(33) sets final exit code 33!
    let board_sba =
        BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&[jal(0, 0)])), None, 0).unwrap();
    let mut cfg_sba = MachineConfig::new(PlatformKind::Native).with_board(board_sba);
    cfg_sba.ram_size_override = Some(0x10000);
    let (port_sba_rbb, port_sba_bound) = ephemeral_rbb();
    let handle_sba = std::thread::spawn(move || {
        load_and_run_image_with_config_and_stats(
            Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)),
            cfg_sba,
            Some(5000),
            None,
            None,
            false,
            Some(port_sba_rbb),
            None,
            None,
        )
        .unwrap()
    });
    let mut cli_sba = RbbDmiClient::connect(wait_bound_port(&port_sba_bound));
    cli_sba.dmi_write(0x10, 0x8000_0001); // dmactive=1, haltreq=1
    cli_sba.sba_write32(REF_SOC_CRG_SYSCON_BASE + crg_reg::SYSCON_REBOOT, 0x7777);
    assert_eq!(
        cli_sba.sba_read32(REF_SOC_CRG_SYSCON_BASE + crg_reg::RESET_CAUSE),
        reset_cause::SW_RESET,
        "SBA SYSCON_REBOOT must warm-reset to SW_RESET=2 instead of exiting"
    );
    cli_sba.sba_write32_no_poll(
        REF_SOC_CRG_SYSCON_BASE + crg_reg::SYSCON_POWEROFF,
        (33 << 16) | 0x3333,
    );
    let res_sba = handle_sba.join().unwrap();
    assert_eq!(
        res_sba.exit_code, 33,
        "SBA poweroff after warm reboot must exit 33: {res_sba:?}"
    );
    assert!(res_sba.error.is_none());

    // Coincident event precedence on warm_reboot_on_syscon_reset == true:
    // SysconPoweroff > SysconReset > WatchdogReset.
    struct CoincidentTimer(Vec<PlatformEvent>, Option<u64>);
    impl MmioDevice for CoincidentTimer {
        fn name(&self) -> &'static str {
            "coincident-timer"
        }
        fn size(&self) -> u64 {
            0x100
        }
        fn reset(&mut self, kind: ResetKind) {
            if kind != ResetKind::Por {
                self.1 = None;
            }
        }
        fn next_deadline(&self) -> Option<u64> {
            self.1
        }
        fn on_time(
            &mut self,
            _now_tick: u64,
            ctx: &mut BusAccessContext<'_>,
        ) -> Result<(), PhysicalBackendError> {
            self.1 = None;
            for ev in self.0.drain(..) {
                ctx.publish_event(ev);
            }
            Ok(())
        }
        fn read(
            &mut self,
            _o: u64,
            _w: PhysicalWidth,
            _a: ruscv_sim::physical::PhysicalAccessKind,
            _c: &mut BusAccessContext<'_>,
        ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
            Ok(PhysicalResponseBytes::from_slice(&[0; 4]))
        }
        fn write(
            &mut self,
            _o: u64,
            _w: PhysicalWidth,
            _p: &[u8],
            _c: &mut BusAccessContext<'_>,
        ) -> Result<(), PhysicalBackendError> {
            Ok(())
        }
    }

    // (a) Poweroff + SysconReset + WatchdogReset -> Poweroff(17) wins without resetting mtime!
    let board_p1 = BoardDescriptor::custom("coinc-p1", 32)
        .with_warm_reboot_on_syscon_reset(true)
        .with_device(BoardDeviceRegistration::new(
            "coincident-timer",
            0x1002_0000,
            0x100,
            || {
                Ok(Box::new(CoincidentTimer(
                    vec![
                        PlatformEvent::WatchdogReset,
                        PlatformEvent::SysconReset,
                        PlatformEvent::SysconPoweroff(17),
                    ],
                    Some(10),
                )))
            },
        ));
    let mut cfg_p1 = MachineConfig::new(PlatformKind::Native).with_board(board_p1);
    cfg_p1.ram_size_override = Some(0x10000);
    let m_p1 = Machine::new(cfg_p1);
    m_p1.install(Arc::new(
        LoadImage::from_raw_binary(
            REF_SOC_RAM_BASE,
            REF_SOC_RAM_BASE,
            &encode_words(&[wfi(), jal(0, -4)]),
        )
        .unwrap(),
    ))
    .unwrap();
    m_p1.resume().unwrap();
    let _ = m_p1.step(false).unwrap();
    assert_eq!(
        m_p1.settle_wait().unwrap(),
        ruscv_sim::machine::WaitSettlement::Jumped
    );
    assert_eq!(
        m_p1.mtime().unwrap(),
        10,
        "Poweroff must dominate resets (no mtime reset)"
    );
    let t = m_p1.step(false).unwrap();
    assert!(t.events().contains(&PlatformEvent::SysconPoweroff(17)));

    // (b) SysconReset + WatchdogReset -> Software reset wins (recorded via ResetKind observed in device)!
    let seen_kind = Arc::new(std::sync::Mutex::new(None));
    let seen_cb = seen_kind.clone();
    struct ResetObserver(
        Vec<PlatformEvent>,
        Option<u64>,
        Arc<std::sync::Mutex<Option<ResetKind>>>,
    );
    impl MmioDevice for ResetObserver {
        fn name(&self) -> &'static str {
            "reset-observer"
        }
        fn size(&self) -> u64 {
            0x100
        }
        fn reset(&mut self, kind: ResetKind) {
            if kind != ResetKind::Por {
                *self.2.lock().unwrap() = Some(kind);
                self.1 = None;
            }
        }
        fn next_deadline(&self) -> Option<u64> {
            self.1
        }
        fn on_time(
            &mut self,
            _now_tick: u64,
            ctx: &mut BusAccessContext<'_>,
        ) -> Result<(), PhysicalBackendError> {
            self.1 = None;
            for ev in self.0.drain(..) {
                ctx.publish_event(ev);
            }
            Ok(())
        }
        fn read(
            &mut self,
            _o: u64,
            _w: PhysicalWidth,
            _a: ruscv_sim::physical::PhysicalAccessKind,
            _c: &mut BusAccessContext<'_>,
        ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
            Ok(PhysicalResponseBytes::from_slice(&[0; 4]))
        }
        fn write(
            &mut self,
            _o: u64,
            _w: PhysicalWidth,
            _p: &[u8],
            _c: &mut BusAccessContext<'_>,
        ) -> Result<(), PhysicalBackendError> {
            Ok(())
        }
    }
    let board_p2 = BoardDescriptor::custom("coinc-p2", 32)
        .with_warm_reboot_on_syscon_reset(true)
        .with_device(BoardDeviceRegistration::new(
            "reset-observer",
            0x1002_0000,
            0x100,
            move || {
                Ok(Box::new(ResetObserver(
                    vec![PlatformEvent::WatchdogReset, PlatformEvent::SysconReset],
                    Some(10),
                    seen_cb.clone(),
                )))
            },
        ));
    let mut cfg_p2 = MachineConfig::new(PlatformKind::Native).with_board(board_p2);
    cfg_p2.ram_size_override = Some(0x10000);
    let m_p2 = Machine::new(cfg_p2);
    m_p2.install(Arc::new(
        LoadImage::from_raw_binary(
            REF_SOC_RAM_BASE,
            REF_SOC_RAM_BASE,
            &encode_words(&[wfi(), jal(0, -4)]),
        )
        .unwrap(),
    ))
    .unwrap();
    m_p2.resume().unwrap();
    let _ = m_p2.step(false).unwrap();
    assert_eq!(
        m_p2.settle_wait().unwrap(),
        ruscv_sim::machine::WaitSettlement::Jumped
    );
    assert_eq!(*seen_kind.lock().unwrap(), Some(ResetKind::Software));
    assert_eq!(m_p2.mtime().unwrap(), 0);
    assert_eq!(m_p2.virtual_time().unwrap(), 10);
}

// ---------------------------------------------------------------------------
// 7. RefDmaAccel pre-validated DMA, XOR/CRC32, LR & DirtyPageLog invalidation, PLIC IRQ 16
// ---------------------------------------------------------------------------

#[test]
fn ref_dma_accel_validation_xor_crc32_lr_invalidation_and_plic_irq16() {
    let src_data = b"Hello RefDmaAccel 123456789!";
    let xor_key = 0xA55A_33CCu32;
    let key_bytes = xor_key.to_le_bytes();
    let expected_xor: Vec<u8> = src_data
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key_bytes[i & 3])
        .collect();
    let expected_crc = ieee_crc32(&expected_xor);

    let src_pa = REF_SOC_RAM_BASE + 0x1000;
    let dst_pa = REF_SOC_RAM_BASE + 0x2000;

    // Guest program in BootRom:
    // 1. Check DEV_ID == 0x5256_444D
    // 2. Trap handler catches out-of-bounds DMA START (LEN=16, DST=0x9000_0000) -> verify STATUS==0, XFER_COUNT==0
    // 3. Program valid XOR_KEY + IRQ_EN transfer, take LR.W on DST_PA, fire DMA, verify SC.W fails (rd != 0)!
    // 4. Enable PLIC source 16 (prio=1, enable bit 16 on ctx 0), claim IRQ 16, W1C STATUS.DONE, complete 16, confirm claim==0
    // 5. Verify CRC32 & XFER_COUNT == 1 -> poweroff(0).
    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, (REF_SOC_RAM_BASE + 0x400) as u32);
    rom.push(csrrw(0, 0x305, 10)); // mtvec
    rom.push(addi(8, 0, 0)); // fault counter
    load_u32_imm(&mut rom, 9, REF_SOC_DMA_BASE as u32);
    // Check DEV_ID
    rom.push(lw(11, 9, ref_dma_reg::DEV_ID as i32));
    load_u32_imm(&mut rom, 12, ref_dma_reg::DEV_ID_MAGIC);
    let br_fail1 = rom.len();
    rom.push(0);
    // Invalid DMA: DST outside RAM
    load_u32_imm(&mut rom, 13, src_pa as u32);
    rom.push(sd(9, 13, ref_dma_reg::SRC_ADDR as i32));
    load_u32_imm(&mut rom, 14, 0x9000_0000);
    rom.push(sd(9, 14, ref_dma_reg::DST_ADDR as i32));
    rom.push(addi(15, 0, 16));
    rom.push(sw(9, 15, ref_dma_reg::LEN as i32));
    rom.push(addi(16, 0, ref_dma_reg::CTRL_START as i32));
    rom.push(sw(9, 16, ref_dma_reg::CTRL as i32)); // MUST fault with zero side effects
                                                   // Verify fault occurred and STATUS == 0 and XFER_COUNT == 0
    rom.push(addi(17, 0, 1));
    let br_fail2 = rom.len();
    rom.push(0);
    rom.push(lw(18, 9, ref_dma_reg::STATUS as i32));
    let br_fail3 = rom.len();
    rom.push(0);
    rom.push(lw(19, 9, ref_dma_reg::XFER_COUNT as i32));
    let br_fail4 = rom.len();
    rom.push(0);
    // Valid XOR_KEY + IRQ_EN transfer with LR.W on DST_PA
    load_u32_imm(&mut rom, 14, dst_pa as u32);
    rom.push(sd(9, 14, ref_dma_reg::DST_ADDR as i32));
    load_u32_imm(&mut rom, 15, src_data.len() as u32);
    rom.push(sw(9, 15, ref_dma_reg::LEN as i32));
    load_u32_imm(&mut rom, 16, xor_key);
    rom.push(sw(9, 16, ref_dma_reg::XOR_KEY as i32));
    rom.push(lr_w(20, 14)); // LR.W on dst_pa
    let ctrl_cmd = ref_dma_reg::CTRL_START
        | (ref_dma_reg::OP_XOR_KEY << ref_dma_reg::CTRL_OP_SHIFT)
        | ref_dma_reg::CTRL_IRQ_EN;
    rom.push(addi(21, 0, ctrl_cmd as i32));
    rom.push(sw(9, 21, ref_dma_reg::CTRL as i32)); // DMA writes dst_pa -> invalidates LR!
    rom.push(sc_w(22, 14, 0)); // SC.W MUST fail (rd != 0)
    let br_fail5 = rom.len();
    rom.push(0);
    // Check CRC32 & XFER_COUNT == 1
    rom.push(lw(23, 9, ref_dma_reg::CRC32 as i32));
    rom.push(slli(23, 23, 32));
    rom.push(srli(23, 23, 32));
    load_u32_imm(&mut rom, 24, expected_crc);
    let br_fail6 = rom.len();
    rom.push(0);
    rom.push(lw(25, 9, ref_dma_reg::XFER_COUNT as i32));
    rom.push(addi(26, 0, 1));
    let br_fail7 = rom.len();
    rom.push(0);
    // PLIC setup & claim/clear/complete IRQ 16 on context 0 (M-mode)
    load_u32_imm(&mut rom, 27, REF_SOC_PLIC_BASE as u32);
    rom.push(addi(26, 0, 1));
    rom.push(sw(27, 26, (REF_SOC_PLIC_DMA_SOURCE * 4) as i32)); // prio[16] = 1
    load_u32_imm(&mut rom, 26, 1 << REF_SOC_PLIC_DMA_SOURCE);
    load_u32_imm(&mut rom, 28, (REF_SOC_PLIC_BASE + 0x2000) as u32);
    rom.push(sw(28, 26, 0)); // enable[ctx0][0] |= 1<<16
    load_u32_imm(&mut rom, 28, (REF_SOC_PLIC_BASE + 0x20_0000) as u32);
    rom.push(sw(28, 0, 0)); // threshold[ctx0] = 0
    rom.push(lw(29, 28, 4)); // claim[ctx0] -> must be 16
    rom.push(addi(30, 0, REF_SOC_PLIC_DMA_SOURCE as i32));
    let br_fail8 = rom.len();
    rom.push(0);
    // Clear level IRQ via W1C STATUS.DONE
    rom.push(addi(31, 0, ref_dma_reg::STATUS_DONE as i32));
    rom.push(sw(9, 31, ref_dma_reg::STATUS as i32));
    // Complete IRQ 16
    rom.push(sw(28, 29, 4));
    // Confirm claim == 0 (no spurious re-trigger)
    rom.push(lw(29, 28, 4));
    let br_fail9 = rom.len();
    rom.push(0);
    emit_poweroff(&mut rom, 0);
    let fail_idx = rom.len();
    emit_poweroff(&mut rom, 11);
    rom[br_fail1] = bne(11, 12, ((fail_idx - br_fail1) * 4) as i32);
    rom[br_fail2] = bne(8, 17, ((fail_idx - br_fail2) * 4) as i32);
    rom[br_fail3] = bne(18, 0, ((fail_idx - br_fail3) * 4) as i32);
    rom[br_fail4] = bne(19, 0, ((fail_idx - br_fail4) * 4) as i32);
    rom[br_fail5] = beq(22, 0, ((fail_idx - br_fail5) * 4) as i32);
    rom[br_fail6] = bne(23, 24, ((fail_idx - br_fail6) * 4) as i32);
    rom[br_fail7] = bne(25, 26, ((fail_idx - br_fail7) * 4) as i32);
    rom[br_fail8] = bne(29, 30, ((fail_idx - br_fail8) * 4) as i32);
    rom[br_fail9] = bne(29, 0, ((fail_idx - br_fail9) * 4) as i32);

    // Simple trap handler: s0++, mepc += 4, mret
    let trap = [
        addi(8, 8, 1),
        csrrs(31, 0x341, 0),
        addi(31, 31, 4),
        csrrw(0, 0x341, 31),
        mret(),
    ];

    let board = BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&rom)), None, 0).unwrap();
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2) // also exercises DirtyPageLog!
        .with_board(board);
    cfg.ram_size_override = Some(0x10000);
    cfg.boot_blobs.push(ruscv_sim::BootBlob {
        paddr: REF_SOC_RAM_BASE + 0x400,
        bytes: encode_words(&trap),
    });
    cfg.boot_blobs.push(ruscv_sim::BootBlob {
        paddr: src_pa,
        bytes: src_data.to_vec(),
    });

    let m = Machine::new(cfg);
    m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
        .unwrap();
    m.resume().unwrap();
    let gen_before = m.ram_write_generation().unwrap().unwrap();
    let mut exited = None;
    for _ in 0..200 {
        let t = m.step(false).unwrap();
        if let Some(ev) = t
            .events()
            .iter()
            .find(|e| matches!(e, PlatformEvent::SysconPoweroff(_)))
        {
            exited = Some(ev.clone());
            break;
        }
    }
    assert_eq!(exited, Some(PlatformEvent::SysconPoweroff(0)));
    let gen_after = m.ram_write_generation().unwrap().unwrap();
    assert!(
        gen_after > gen_before,
        "DMA write must bump RAM write_generation"
    );

    let mem = m.memory().unwrap();
    let mem = mem.lock().unwrap();
    for (i, &exp) in expected_xor.iter().enumerate() {
        assert_eq!(
            mem.read_byte((dst_pa - REF_SOC_RAM_BASE) + i as u64)
                .unwrap(),
            exp
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Structured --trace-mmio and --warn-mmio diagnostics
// ---------------------------------------------------------------------------

#[test]
fn trace_mmio_and_warn_mmio_cover_all_ref_soc_blocks() {
    let tmp = tempfile::tempdir_in("target").unwrap();
    let trace_path = tmp.path().join("mmio.jsonl");
    let rom_path = tmp.path().join("rom.bin");
    let flash_path = tmp.path().join("flash.bin");

    let mut rom = Vec::new();
    load_u32_imm(&mut rom, 10, REF_SOC_CRG_SYSCON_BASE as u32);
    rom.push(lw(11, 10, crg_reg::CLK_PLL_STATUS as i32));
    load_u32_imm(&mut rom, 12, REF_SOC_DMA_BASE as u32);
    rom.push(lw(13, 12, ref_dma_reg::DEV_ID as i32));
    load_u32_imm(&mut rom, 14, REF_SOC_BOOT_FLASH_BASE as u32);
    rom.push(lb(15, 14, 0));
    // Trigger a StoreAccessFault on BootRom (write) caught by trap handler at 0x8000_0100.
    load_u32_imm(&mut rom, 16, (REF_SOC_RAM_BASE + 0x100) as u32);
    rom.push(csrrw(0, 0x305, 16));
    load_u32_imm(&mut rom, 17, REF_SOC_BOOT_ROM_BASE as u32);
    rom.push(sw(17, 0, 0));
    emit_poweroff(&mut rom, 0);

    let trap = [
        csrrs(31, 0x341, 0),
        addi(31, 31, 4),
        csrrw(0, 0x341, 31),
        mret(),
    ];
    let elf_bytes = build_elf(
        REF_SOC_RAM_BASE + 0x100,
        REF_SOC_RAM_BASE + 0x100,
        &encode_words(&trap),
    );
    let elf_path = tmp.path().join("trap.elf");
    std::fs::write(&rom_path, encode_words(&rom)).unwrap();
    std::fs::write(&flash_path, [0x42u8; 4]).unwrap();
    std::fs::write(&elf_path, elf_bytes).unwrap();

    let out = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_path.to_str().unwrap(),
            "--boot-flash",
            flash_path.to_str().unwrap(),
            "--ram-size",
            "1M",
            "--trace-mmio",
            trace_path.to_str().unwrap(),
            "--warn-mmio",
            "--max-cycles",
            "500",
            elf_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[WARN][mmio]") && stderr.contains("PermissionDenied"),
        "expected --warn-mmio PermissionDenied warning, got: {stderr}"
    );
    let trace = std::fs::read_to_string(&trace_path).unwrap();
    for dev in ["boot-rom", "crg-syscon", "ref-dma-accel", "boot-flash"] {
        assert!(
            trace.contains(dev),
            "missing device '{dev}' in trace:\n{trace}"
        );
    }
    // Sanity-check FileMmioTraceSink API directly too.
    let sink =
        FileMmioTraceSink::create(&tmp.path().join("sink.jsonl"), MmioTraceFilter::All).unwrap();
    sink.finish().unwrap();
}

// ---------------------------------------------------------------------------
// 9. Replay digest mutations (ROM, flash, straps), filename independence, alias guard
// ---------------------------------------------------------------------------

#[test]
fn replay_header_binds_rom_flash_straps_independently_of_filenames_and_guards_aliases() {
    let tmp = tempfile::tempdir_in("target").unwrap();
    let mut rom_a = Vec::new();
    emit_poweroff(&mut rom_a, 0);
    let rom_bytes_a = encode_words(&rom_a);
    let mut rom_bytes_b = rom_bytes_a.clone();
    rom_bytes_b.extend_from_slice(&0x0000_0013u32.to_le_bytes()); // nop appended

    let flash_a = b"FLASH-PAYLOAD-A".to_vec();
    let flash_b = b"FLASH-PAYLOAD-B".to_vec();

    let rom_a_path = tmp.path().join("alpha_rom.bin");
    let rom_a_copy_path = tmp.path().join("beta_rom_renamed.bin");
    let rom_b_path = tmp.path().join("gamma_rom.bin");
    let flash_a_path = tmp.path().join("alpha_flash.bin");
    let flash_a_copy_path = tmp.path().join("beta_flash_renamed.bin");
    let flash_b_path = tmp.path().join("gamma_flash.bin");

    std::fs::write(&rom_a_path, &rom_bytes_a).unwrap();
    std::fs::write(&rom_a_copy_path, &rom_bytes_a).unwrap();
    std::fs::write(&rom_b_path, &rom_bytes_b).unwrap();
    std::fs::write(&flash_a_path, &flash_a).unwrap();
    std::fs::write(&flash_a_copy_path, &flash_a).unwrap();
    std::fs::write(&flash_b_path, &flash_b).unwrap();

    let rec_a = tmp.path().join("rec_a.jsonl");
    let rec_renamed = tmp.path().join("rec_renamed.jsonl");

    let run_cli = |rom: &Path, flash: &Path, straps: &str, mode_flag: &str, rec: &Path| {
        Command::new(bin_path())
            .args([
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom.to_str().unwrap(),
                "--boot-flash",
                flash.to_str().unwrap(),
                "--boot-straps",
                straps,
                "--ram-size",
                "1M",
                mode_flag,
                rec.to_str().unwrap(),
            ])
            .output()
            .unwrap()
    };

    // Record baseline.
    let o = run_cli(
        &rom_a_path,
        &flash_a_path,
        "0x11",
        "--record-inputs",
        &rec_a,
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    // Positive: identical bytes under different filenames produce identical digest & replay succeeds!
    let o = run_cli(
        &rom_a_copy_path,
        &flash_a_copy_path,
        "0x11",
        "--record-inputs",
        &rec_renamed,
    );
    assert!(o.status.success());
    let h_a = read_replay_header(&rec_a);
    let h_renamed = read_replay_header(&rec_renamed);
    assert_eq!(
        h_a.board_rom_flash_straps_sha256,
        h_renamed.board_rom_flash_straps_sha256
    );
    let o = run_cli(
        &rom_a_copy_path,
        &flash_a_copy_path,
        "0x11",
        "--replay-inputs",
        &rec_a,
    );
    assert!(o.status.success());

    // Negative 1: mutate BootRom alone.
    let o = run_cli(
        &rom_b_path,
        &flash_a_path,
        "0x11",
        "--replay-inputs",
        &rec_a,
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("board_rom_flash_straps_sha256"));

    // Negative 2: mutate BootFlash alone.
    let o = run_cli(
        &rom_a_path,
        &flash_b_path,
        "0x11",
        "--replay-inputs",
        &rec_a,
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("board_rom_flash_straps_sha256"));

    // Negative 3: mutate boot_straps alone.
    let o = run_cli(
        &rom_a_path,
        &flash_a_path,
        "0x12",
        "--replay-inputs",
        &rec_a,
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("board_rom_flash_straps_sha256"));

    // Alias guard: --record-inputs must refuse to overwrite --bootrom or --boot-flash
    // (including via nonexistent intermediate dir `absent/../rom.bin`).
    let alias_rom = tmp.path().join("absent").join("..").join("alpha_rom.bin");
    let alias_flash = tmp.path().join("absent").join("..").join("alpha_flash.bin");
    assert!(check_record_path_no_alias(&alias_rom, &[&rom_a_path]).is_err());
    assert!(check_record_path_no_alias(&alias_flash, &[&flash_a_path]).is_err());
    let o = run_cli(
        &rom_a_path,
        &flash_a_path,
        "0x11",
        "--record-inputs",
        &alias_rom,
    );
    assert!(!o.status.success());
    let o = run_cli(
        &rom_a_path,
        &flash_a_path,
        "0x11",
        "--record-inputs",
        &alias_flash,
    );
    assert!(!o.status.success());
    assert_eq!(std::fs::read(&rom_a_path).unwrap(), rom_bytes_a);
    assert_eq!(std::fs::read(&flash_a_path).unwrap(), flash_a);
}

// ---------------------------------------------------------------------------
// 10. Non-regression sanity on ruscv-virt (N=1 and SMP)
// ---------------------------------------------------------------------------

#[test]
fn ruscv_virt_n1_and_smp_remain_unchanged() {
    let mut prog = Vec::new();
    load_u32_imm(&mut prog, 10, 0x0010_0000);
    load_u32_imm(&mut prog, 11, 0x7777);
    prog.push(sw(10, 11, 0)); // SysconReset on ruscv-virt must still exit 0!
    prog.push(jal(0, 0));
    let img = Arc::new(
        LoadImage::from_raw_binary(REF_SOC_RAM_BASE, REF_SOC_RAM_BASE, &encode_words(&prog))
            .unwrap(),
    );
    for cpus in [1u32, 2u32] {
        let mut cfg = MachineConfig::new(PlatformKind::Native).with_num_harts(cpus);
        cfg.isa = IsaProfile::Rva23S64;
        cfg.ram_size_override = Some(0x10000);
        assert!(!cfg.board.warm_reboot_on_syscon_reset());
        let res = load_and_run_image_with_config_and_stats(
            img.clone(),
            cfg,
            Some(50),
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            res.exit_code, 0,
            "ruscv-virt cpus={cpus} SysconReset must exit 0"
        );
        assert!(res.error.is_none());
    }
}

// ---------------------------------------------------------------------------
// Round 1 PR #335 review regression tests (P1-1, P1-2, P2-1..P2-4)
// ---------------------------------------------------------------------------

#[test]
fn p1_1_smp_warm_reboot_charges_originating_tick_before_reset_bias() {
    // Part A: 4-instruction ROM writing 0x7777 to SYSCON_REBOOT across 1, 2, 4 harts.
    // Every hart count must charge the 4th instruction's tick before capturing
    // the warm-reset virtual_time bias: virtual_time == 4, mtime == 0, pc == 0x0001_0000.
    let rom_4 = encode_words(&[
        lui(10, 0x00100),    // 0x0001_0000: a0 = CRG_SYSCON_BASE (0x0010_0000)
        lui(11, 0x7),        // 0x0001_0004: a1 = 0x7000
        addi(11, 11, 0x777), // 0x0001_0008: a1 = 0x7777
        sw(10, 11, crg_reg::SYSCON_REBOOT as i32), // 0x0001_000c: trigger SW reboot
    ]);
    assert_eq!(rom_4.len(), 16);

    for cpus in [1u32, 2, 4] {
        let board = BoardDescriptor::ruscv_ref_soc(Arc::from(rom_4.clone()), None, 0).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(cpus)
            .with_board(board);
        cfg.ram_size_override = Some(0x10000);
        let m = Machine::new(cfg);
        m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
            .unwrap();
        m.resume().unwrap();
        for _ in 0..4 {
            let _ = m.step(false).unwrap();
        }
        assert_eq!(
            m.virtual_time().unwrap(),
            4,
            "cpus={cpus}: originating reboot turn tick must be charged before warm-reset bias"
        );
        assert_eq!(m.mtime().unwrap(), 0, "cpus={cpus}: mtime must reset to 0");
        assert_eq!(
            m.inspect().unwrap().hart.pc,
            REF_SOC_BOOT_ROM_BASE,
            "cpus={cpus}: pc must reset to BootRom base"
        );
    }

    // Part B: 8-instruction ROM arming watchdog deadline at virtual_time == 8
    // and issuing SYSCON_REBOOT on instruction 8 (deadline collision).
    // During instruction 5 (WDT_CTRL write), ctx.virtual_time() == 4, so
    // WDT_LOAD = 4 sets wdt_deadline = 8.
    let rom_8_tie = encode_words(&[
        lui(10, 0x00100),                          // 1: a0 = CRG_SYSCON_BASE
        addi(11, 0, 4),                            // 2: a1 = 4
        sw(10, 11, crg_reg::WDT_LOAD as i32),      // 3: WDT_LOAD = 4
        addi(11, 0, 1),                            // 4: a1 = WDT_CTRL_ENABLE
        sw(10, 11, crg_reg::WDT_CTRL as i32),      // 5: arm watchdog (vtime=4 -> deadline=8)
        lui(12, 0x7),                              // 6: a2 = 0x7000
        addi(12, 12, 0x777),                       // 7: a2 = 0x7777
        sw(10, 12, crg_reg::SYSCON_REBOOT as i32), // 8: SW reboot at vtime=7->8
    ]);
    assert_eq!(rom_8_tie.len(), 32);

    for cpus in [1u32, 2] {
        let board = BoardDescriptor::ruscv_ref_soc(Arc::from(rom_8_tie.clone()), None, 0).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(cpus)
            .with_board(board);
        cfg.ram_size_override = Some(0x10000);
        let m = Machine::new(cfg);
        m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
            .unwrap();
        m.resume().unwrap();
        for _ in 0..8 {
            let _ = m.step(false).unwrap();
        }
        assert_eq!(
            m.virtual_time().unwrap(),
            8,
            "cpus={cpus}: watchdog-deadline tie reboot must retain virtual_time == 8"
        );
        assert_eq!(m.mtime().unwrap(), 0, "cpus={cpus}: mtime must reset to 0");
        assert_eq!(
            m.inspect().unwrap().hart.pc,
            REF_SOC_BOOT_ROM_BASE,
            "cpus={cpus}: pc must reset to BootRom base"
        );
    }

    // Part C: Watchdog boundary on_time(8) firing after 8 completed instructions
    // preserves virtual_time == 8 without losing or double-counting a tick.
    let rom_8_wdt = encode_words(&[
        lui(10, 0x00100),                     // 1
        addi(11, 0, 4),                       // 2
        sw(10, 11, crg_reg::WDT_LOAD as i32), // 3
        addi(11, 0, 1),                       // 4
        sw(10, 11, crg_reg::WDT_CTRL as i32), // 5: deadline = 4 + 4 = 8
        addi(0, 0, 0),                        // 6: nop
        addi(0, 0, 0),                        // 7: nop
        addi(0, 0, 0),                        // 8: nop -> vtime = 8
        jal(0, 0),                            // 9: boundary admits on_time(8) before fetch
    ]);
    for cpus in [1u32, 2] {
        let board = BoardDescriptor::ruscv_ref_soc(Arc::from(rom_8_wdt.clone()), None, 0).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(cpus)
            .with_board(board);
        cfg.ram_size_override = Some(0x10000);
        let m = Machine::new(cfg);
        m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)))
            .unwrap();
        m.resume().unwrap();
        for _ in 0..8 {
            let _ = m.step(false).unwrap();
        }
        assert_eq!(m.virtual_time().unwrap(), 8);
        assert_eq!(m.mtime().unwrap(), 8);
        // Next turn admits on_time(8) WatchdogReset, resets to BootRom at vtime=8,
        // and then executes instruction 1 (advancing vtime 8 -> 9, mtime 0 -> 1).
        let _ = m.step(false).unwrap();
        assert_eq!(m.virtual_time().unwrap(), 9, "cpus={cpus}");
        assert_eq!(m.mtime().unwrap(), 1, "cpus={cpus}");
        assert_eq!(
            m.inspect().unwrap().hart.pc,
            REF_SOC_BOOT_ROM_BASE + 4,
            "cpus={cpus}"
        );
    }
}

#[test]
fn p1_2_debugger_sba_and_progbuf_hart_control_lifecycle() {
    const DMI_DATA0: u8 = 0x04;
    const DMI_DATA1: u8 = 0x05;
    const DMI_DMCONTROL: u8 = 0x10;
    const DMI_DMSTATUS: u8 = 0x11;
    const DMI_ABSTRACTCS: u8 = 0x16;
    const DMI_COMMAND: u8 = 0x17;
    const DMI_PROGBUF0: u8 = 0x20;
    const DMI_PROGBUF1: u8 = 0x21;
    const HART1_CTRL_ADDR: u64 = REF_SOC_CRG_SYSCON_BASE + 0x118;
    const DMSTATUS_ANYHALTED: u32 = 1 << 8;
    const DMSTATUS_ALLHALTED: u32 = 1 << 9;
    const DMSTATUS_ANYUNAVAIL: u32 = 1 << 12;
    const DMSTATUS_ALLUNAVAIL: u32 = 1 << 13;

    // Helper: spawn a 2-hart ruscv-ref-soc running `jal x0, 0` under RBB.
    let spawn_ref_soc = || {
        let board =
            BoardDescriptor::ruscv_ref_soc(Arc::from(encode_words(&[jal(0, 0)])), None, 0).unwrap();
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_num_harts(2)
            .with_board(board);
        cfg.ram_size_override = Some(0x10000);
        let (port_rbb, port_bound) = ephemeral_rbb();
        let handle = std::thread::spawn(move || {
            load_and_run_image_with_config_and_stats(
                Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE)),
                cfg,
                Some(10_000),
                None,
                None,
                false,
                Some(port_rbb),
                None,
                None,
            )
            .unwrap()
        });
        (handle, RbbDmiClient::connect(wait_bound_port(&port_bound)))
    };

    // Subtest A: SBA START and STOP on Hart 1 via CRG.HART_CTRL[1].
    let (handle_sba, mut cli) = spawn_ref_soc();
    cli.dmi_write(DMI_DMCONTROL, 0x8001_0001); // dmactive=1, hartsel=1, haltreq=1
    let status_before = cli.dmi_read(DMI_DMSTATUS);
    assert_ne!(
        status_before & (DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL),
        0,
        "Hart 1 must initially be unavailable: dmstatus={status_before:#x}"
    );
    cli.sba_write32(HART1_CTRL_ADDR, crg_reg::HART_CTRL_START);
    assert_eq!(cli.sba_read32(HART1_CTRL_ADDR), 1);
    let status_started = cli.dmi_read(DMI_DMSTATUS);
    assert_eq!(
        status_started & (DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL),
        0,
        "SBA START must transition Hart 1 out of unavailable: dmstatus={status_started:#x}"
    );
    assert_eq!(
        status_started & (DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED),
        DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED,
        "SBA START with latched haltreq must report Hart 1 halted: dmstatus={status_started:#x}"
    );
    cli.sba_write32(HART1_CTRL_ADDR, crg_reg::HART_CTRL_STOP);
    assert_eq!(cli.sba_read32(HART1_CTRL_ADDR), 0);
    let status_stopped = cli.dmi_read(DMI_DMSTATUS);
    assert_eq!(
        status_stopped & (DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL),
        DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL,
        "SBA STOP must return Hart 1 to unavailable: dmstatus={status_stopped:#x}"
    );
    assert_eq!(
        status_stopped & (DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED),
        0,
        "SBA STOP must clear halted state for unavailable Hart 1: dmstatus={status_stopped:#x}"
    );
    cli.sba_write32_no_poll(
        REF_SOC_CRG_SYSCON_BASE + crg_reg::SYSCON_POWEROFF,
        (7 << 16) | 0x3333,
    );
    let res_sba = handle_sba.join().unwrap();
    assert_eq!(res_sba.exit_code, 7, "SBA subtest failed: {res_sba:?}");

    // Subtest B: Program-buffer START and STOP on Hart 1 executed from Hart 0.
    let (handle_pb, mut cli) = spawn_ref_soc();
    // Latch haltreq on Hart 1 and confirm unavailable.
    cli.dmi_write(DMI_DMCONTROL, 0x8001_0001); // dmactive=1, hartsel=1, haltreq=1
    let status_before = cli.dmi_read(DMI_DMSTATUS);
    assert_ne!(status_before & DMSTATUS_ALLUNAVAIL, 0);
    // Select Hart 0 (halted at boot) to run program buffer.
    cli.dmi_write(DMI_DMCONTROL, 0x8000_0001); // dmactive=1, hartsel=0, haltreq=1
    assert_ne!(cli.dmi_read(DMI_DMSTATUS) & DMSTATUS_ALLHALTED, 0);

    // Helper: write 64-bit value to GPR on Hart 0 via Access Register command.
    let write_gpr = |cli: &mut RbbDmiClient, reg: u32, val: u64| {
        cli.dmi_write(DMI_DATA0, val as u32);
        cli.dmi_write(DMI_DATA1, (val >> 32) as u32);
        // cmdtype=0, aarsize=3 (64-bit), transfer=1, write=1, regno=0x1000+reg
        let cmd = (3u32 << 20) | (1 << 17) | (1 << 16) | (0x1000 + reg);
        cli.dmi_write(DMI_COMMAND, cmd);
        let acs = cli.dmi_read(DMI_ABSTRACTCS);
        assert_eq!((acs >> 8) & 0x7, 0, "abstractcs cmderr={acs:#x}");
    };
    let exec_progbuf_sw = |cli: &mut RbbDmiClient, val: u32| {
        write_gpr(cli, 5, HART1_CTRL_ADDR); // t0 = HART_CTRL[1]
        write_gpr(cli, 6, u64::from(val)); // t1 = command
        cli.dmi_write(DMI_PROGBUF0, sw(5, 6, 0));
        cli.dmi_write(DMI_PROGBUF1, 0x0010_0073); // ebreak
                                                  // cmdtype=0, aarsize=3 (64-bit), postexec=1, transfer=0
        cli.dmi_write(DMI_COMMAND, (3u32 << 20) | (1 << 18));
        let acs = cli.dmi_read(DMI_ABSTRACTCS);
        assert_eq!((acs >> 8) & 0x7, 0, "progbuf abstractcs cmderr={acs:#x}");
    };

    // Execute START via program buffer.
    exec_progbuf_sw(&mut cli, crg_reg::HART_CTRL_START);
    assert_eq!(cli.sba_read32(HART1_CTRL_ADDR), 1);
    cli.dmi_write(DMI_DMCONTROL, 0x8001_0001); // select Hart 1 with haltreq=1
    let status_started = cli.dmi_read(DMI_DMSTATUS);
    assert_eq!(
        status_started & (DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL),
        0,
        "progbuf START must transition Hart 1 out of unavailable: dmstatus={status_started:#x}"
    );
    assert_eq!(
        status_started & (DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED),
        DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED,
        "progbuf START with latched haltreq must report Hart 1 halted: dmstatus={status_started:#x}"
    );

    // Switch back to Hart 0 and execute STOP via program buffer.
    cli.dmi_write(DMI_DMCONTROL, 0x8000_0001); // select Hart 0
    exec_progbuf_sw(&mut cli, crg_reg::HART_CTRL_STOP);
    assert_eq!(cli.sba_read32(HART1_CTRL_ADDR), 0);
    cli.dmi_write(DMI_DMCONTROL, 0x8001_0001); // select Hart 1
    let status_stopped = cli.dmi_read(DMI_DMSTATUS);
    assert_eq!(
        status_stopped & (DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL),
        DMSTATUS_ALLUNAVAIL | DMSTATUS_ANYUNAVAIL,
        "progbuf STOP must return Hart 1 to unavailable: dmstatus={status_stopped:#x}"
    );
    assert_eq!(
        status_stopped & (DMSTATUS_ALLHALTED | DMSTATUS_ANYHALTED),
        0,
        "progbuf STOP must clear halted state for unavailable Hart 1: dmstatus={status_stopped:#x}"
    );

    cli.sba_write32_no_poll(
        REF_SOC_CRG_SYSCON_BASE + crg_reg::SYSCON_POWEROFF,
        (9 << 16) | 0x3333,
    );
    let res_pb = handle_pb.join().unwrap();
    assert_eq!(res_pb.exit_code, 9, "progbuf subtest failed: {res_pb:?}");
}

#[test]
fn p2_1_ref_soc_rejects_all_runnable_reset_policy_override() {
    let rom: Arc<[u8]> = Arc::from(encode_words(&[jal(0, 0)]));
    let ref_soc = BoardDescriptor::ruscv_ref_soc(rom.clone(), None, 0).unwrap();

    // Override on MachineConfig after with_board(ref_soc).
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_board(ref_soc)
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::AllRunnableAtReset);
    cfg.ram_size_override = Some(0x10000);
    let m = Machine::new(cfg);
    assert!(matches!(
        m.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE))),
        Err(MachineError::Placement(_))
    ));

    // Override directly on BoardDescriptor before with_board.
    let bad_board = BoardDescriptor::ruscv_ref_soc(rom, None, 0)
        .unwrap()
        .with_secondary_hart_reset_policy(SecondaryHartResetPolicy::AllRunnableAtReset);
    let mut cfg2 = MachineConfig::new(PlatformKind::Native)
        .with_num_harts(2)
        .with_board(bad_board);
    cfg2.ram_size_override = Some(0x10000);
    let m2 = Machine::new(cfg2);
    assert!(matches!(
        m2.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE))),
        Err(MachineError::Placement(_))
    ));
}

#[test]
fn p2_2_ref_soc_rejects_reset_vector_and_ram_base_overrides() {
    let rom: Arc<[u8]> = Arc::from(encode_words(&[jal(0, 0)]));

    let bad_rv = BoardDescriptor::ruscv_ref_soc(rom.clone(), None, 0)
        .unwrap()
        .with_reset_vector(Some(0x8100_0000));
    let mut cfg_rv = MachineConfig::new(PlatformKind::Native).with_board(bad_rv);
    cfg_rv.ram_size_override = Some(0x10000);
    let m_rv = Machine::new(cfg_rv);
    assert!(matches!(
        m_rv.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE))),
        Err(MachineError::Placement(_))
    ));

    let bad_ram = BoardDescriptor::ruscv_ref_soc(rom.clone(), None, 0)
        .unwrap()
        .with_fixed_ram_base(Some(0x8100_0000));
    let mut cfg_ram = MachineConfig::new(PlatformKind::Native).with_board(bad_ram);
    cfg_ram.ram_size_override = Some(0x10000);
    let m_ram = Machine::new(cfg_ram);
    assert!(matches!(
        m_ram.install(Arc::new(LoadImage::empty_at(0x8100_0000))),
        Err(MachineError::Placement(_))
    ));

    let bad_wr = BoardDescriptor::ruscv_ref_soc(rom, None, 0)
        .unwrap()
        .with_warm_reboot_on_syscon_reset(false);
    let mut cfg_wr = MachineConfig::new(PlatformKind::Native).with_board(bad_wr);
    cfg_wr.ram_size_override = Some(0x10000);
    let m_wr = Machine::new(cfg_wr);
    assert!(matches!(
        m_wr.install(Arc::new(LoadImage::empty_at(REF_SOC_RAM_BASE))),
        Err(MachineError::Placement(_))
    ));
}

#[test]
fn p2_3_ruscv_virt_replay_board_hash_backward_compatible() {
    const LEGACY_RUSCV_VIRT_HASH: &str =
        "a58d9ac5803962091c6b88e6937679275f32eba0677514e64f4a55c8742dc89d";
    let tmp = tempfile::Builder::new()
        .prefix("m8a-p23-")
        .tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp"))
        .unwrap();
    let rec_path = tmp.path().join("legacy_virt.jsonl");

    let mut prog = Vec::new();
    emit_poweroff(&mut prog, 0);
    let img = Arc::new(
        LoadImage::from_raw_binary(REF_SOC_RAM_BASE, REF_SOC_RAM_BASE, &encode_words(&prog))
            .unwrap(),
    );

    let mut rec_cfg = MachineConfig::new(PlatformKind::Native);
    rec_cfg.isa = IsaProfile::Rva23S64;
    rec_cfg.ram_size_override = Some(0x10000);
    rec_cfg.record_inputs = Some(rec_path.clone());
    let rec = Machine::new(rec_cfg);
    rec.install(img.clone()).unwrap();
    rec.resume().unwrap();
    let _ = rec.step(false).unwrap();
    drop(rec);

    let hdr = read_replay_header(&rec_path);
    assert_eq!(hdr.board_id, "ruscv-virt");
    assert_eq!(
        hdr.board_rom_flash_straps_sha256, LEGACY_RUSCV_VIRT_HASH,
        "default ruscv-virt board_rom_flash_straps_sha256 must match M7-C v1"
    );

    // Replay the exact pinned v1 header back through Machine::install().
    let mut rep_cfg = MachineConfig::new(PlatformKind::Native);
    rep_cfg.isa = IsaProfile::Rva23S64;
    rep_cfg.ram_size_override = Some(0x10000);
    rep_cfg.replay_inputs = Some(rec_path);
    let rep = Machine::new(rep_cfg);
    rep.install(img).unwrap();
    rep.resume().unwrap();
    let _ = rep.step(false).unwrap();
}

#[test]
fn p2_4_trace_mmio_alias_guard_refuses_to_truncate_inputs() {
    let tmp = tempfile::Builder::new()
        .prefix("m8a-p24-")
        .tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp"))
        .unwrap();
    let mut rom = Vec::new();
    emit_poweroff(&mut rom, 0);
    let rom_bytes = encode_words(&rom);
    let flash_bytes = b"BOOTFLASH-KEEP-INTACT".to_vec();
    let elf_bytes = build_elf(REF_SOC_RAM_BASE, REF_SOC_RAM_BASE, &rom_bytes);

    let rom_path = tmp.path().join("rom.bin");
    let flash_path = tmp.path().join("flash.bin");
    let elf_path = tmp.path().join("guest.elf");
    std::fs::write(&rom_path, &rom_bytes).unwrap();
    std::fs::write(&flash_path, &flash_bytes).unwrap();
    std::fs::write(&elf_path, &elf_bytes).unwrap();

    let absent_dir = tmp.path().join("absent");
    let absent_rom = absent_dir.join("..").join("rom.bin");
    #[cfg(unix)]
    let sym_rom = tmp.path().join("sym_rom.bin");
    #[cfg(unix)]
    let hard_rom = tmp.path().join("hard_rom.bin");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&rom_path, &sym_rom).unwrap();
        std::fs::hard_link(&rom_path, &hard_rom).unwrap();
    }

    let assert_refused = |args: &[&str], err_substr: &str| {
        let out = Command::new(bin_path())
            .args(args)
            .output()
            .expect("spawn ruscv-sim");
        assert!(
            !out.status.success(),
            "expected refusal for {args:?}, got success"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(err_substr),
            "expected '{err_substr}' in stderr for {args:?}, got: {stderr}"
        );
    };

    let rom_s = rom_path.to_str().unwrap();
    let flash_s = flash_path.to_str().unwrap();
    let elf_s = elf_path.to_str().unwrap();
    let absent_rom_s = absent_rom.to_str().unwrap();

    // Direct --bootrom alias
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--trace-mmio",
            rom_s,
        ],
        "--trace-mmio",
    );
    // absent/../rom.bin alias (must NOT create `absent/`)
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--trace-mmio",
            absent_rom_s,
        ],
        "--trace-mmio",
    );
    assert!(
        !absent_dir.exists(),
        "alias guard must fail before creating nonexistent intermediate directory"
    );
    // --boot-flash alias
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--boot-flash",
            flash_s,
            "--trace-mmio",
            flash_s,
        ],
        "--trace-mmio",
    );
    // ELF input alias on ruscv-virt
    assert_refused(&["run", elf_s, "--trace-mmio", elf_s], "--trace-mmio");

    #[cfg(unix)]
    {
        let sym_s = sym_rom.to_str().unwrap();
        let hard_s = hard_rom.to_str().unwrap();
        assert_refused(
            &[
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--trace-mmio",
                sym_s,
            ],
            "--trace-mmio",
        );
        assert_refused(
            &[
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--trace-mmio",
                hard_s,
            ],
            "--trace-mmio",
        );
    }

    assert_eq!(std::fs::read(&rom_path).unwrap(), rom_bytes);
    assert_eq!(std::fs::read(&flash_path).unwrap(), flash_bytes);
    assert_eq!(std::fs::read(&elf_path).unwrap(), elf_bytes);

    // Also guard `--replay-inputs` against `--trace-mmio` (exact, symlink, hard link,
    // and nonexistent intermediate dir) and guard `--record-inputs` vs `--trace-mmio`
    // output aliasing before opening either file.
    let rec_path = tmp.path().join("valid_rec.jsonl");
    let rec_out = Command::new(bin_path())
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--boot-flash",
            flash_s,
            "--ram-size",
            "65536",
            "--max-cycles",
            "30",
            "--record-inputs",
            rec_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        rec_out.status.success(),
        "recording setup failed: {}",
        String::from_utf8_lossy(&rec_out.stderr)
    );
    let rec_bytes = std::fs::read(&rec_path).unwrap();
    assert!(!rec_bytes.is_empty());

    let rec_s = rec_path.to_str().unwrap();
    let absent_rec = absent_dir.join("..").join("valid_rec.jsonl");
    let absent_rec_s = absent_rec.to_str().unwrap();
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--boot-flash",
            flash_s,
            "--ram-size",
            "65536",
            "--max-cycles",
            "30",
            "--replay-inputs",
            rec_s,
            "--trace-mmio",
            rec_s,
        ],
        "--trace-mmio",
    );
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--boot-flash",
            flash_s,
            "--ram-size",
            "65536",
            "--max-cycles",
            "30",
            "--replay-inputs",
            rec_s,
            "--trace-mmio",
            absent_rec_s,
        ],
        "--trace-mmio",
    );
    assert!(!absent_dir.exists());

    // `--record-inputs` and `--trace-mmio` aliasing the same output (exact & `absent/../`)
    let shared_out = tmp.path().join("shared_out.jsonl");
    let shared_out_s = shared_out.to_str().unwrap();
    let absent_shared = absent_dir.join("..").join("shared_out.jsonl");
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--ram-size",
            "65536",
            "--max-cycles",
            "30",
            "--record-inputs",
            shared_out_s,
            "--trace-mmio",
            shared_out_s,
        ],
        "--trace-mmio",
    );
    assert!(
        !shared_out.exists(),
        "must fail before creating shared output"
    );
    assert_refused(
        &[
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom_s,
            "--ram-size",
            "65536",
            "--max-cycles",
            "30",
            "--record-inputs",
            shared_out_s,
            "--trace-mmio",
            absent_shared.to_str().unwrap(),
        ],
        "--trace-mmio",
    );
    assert!(!absent_dir.exists());
    assert!(!shared_out.exists());

    #[cfg(unix)]
    {
        let sym_rec = tmp.path().join("sym_rec.jsonl");
        let hard_rec = tmp.path().join("hard_rec.jsonl");
        std::os::unix::fs::symlink(&rec_path, &sym_rec).unwrap();
        std::fs::hard_link(&rec_path, &hard_rec).unwrap();
        let absent_hard_rec = absent_dir.join("..").join("hard_rec.jsonl");
        for alias in [
            sym_rec.to_str().unwrap(),
            hard_rec.to_str().unwrap(),
            absent_hard_rec.to_str().unwrap(),
        ] {
            assert_refused(
                &[
                    "run",
                    "--board",
                    "ruscv-ref-soc",
                    "--bootrom",
                    rom_s,
                    "--boot-flash",
                    flash_s,
                    "--ram-size",
                    "65536",
                    "--max-cycles",
                    "30",
                    "--replay-inputs",
                    rec_s,
                    "--trace-mmio",
                    alias,
                ],
                "--trace-mmio",
            );
            assert!(!absent_dir.exists());
        }
        // Symlink/hard-link collision between --record-inputs and --trace-mmio
        // (both directions, including reverse nonexistent intermediate dir and
        // dangling symlink pointing to a nonexistent record destination).
        assert_refused(
            &[
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                rec_s,
                "--trace-mmio",
                hard_rec.to_str().unwrap(),
            ],
            "--trace-mmio",
        );
        // Reverse: `--record-inputs absent/../hard_rec.jsonl --trace-mmio valid_rec.jsonl`
        assert_refused(
            &[
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                absent_hard_rec.to_str().unwrap(),
                "--trace-mmio",
                rec_s,
            ],
            "--trace-mmio",
        );
        assert!(!absent_dir.exists());
        assert_refused(
            &[
                "run",
                elf_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                absent_hard_rec.to_str().unwrap(),
                "--trace-mmio",
                rec_s,
            ],
            "--trace-mmio",
        );
        assert!(!absent_dir.exists());

        // Dangling symlink pointing to missing record destination (both boards & directions).
        let missing_target = tmp.path().join("missing_target.jsonl");
        let dangling_sym = tmp.path().join("dangling_sym.jsonl");
        std::os::unix::fs::symlink(&missing_target, &dangling_sym).unwrap();
        let missing_s = missing_target.to_str().unwrap();
        let dangling_s = dangling_sym.to_str().unwrap();
        for args in [
            vec![
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                missing_s,
                "--trace-mmio",
                dangling_s,
            ],
            vec![
                "run",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                rom_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                dangling_s,
                "--trace-mmio",
                missing_s,
            ],
            vec![
                "run",
                elf_s,
                "--ram-size",
                "65536",
                "--max-cycles",
                "30",
                "--record-inputs",
                missing_s,
                "--trace-mmio",
                dangling_s,
            ],
        ] {
            assert_refused(&args, "--trace-mmio");
            assert!(
                !missing_target.exists(),
                "dangling symlink alias must not create target file for {args:?}"
            );
        }
    }

    assert_eq!(
        std::fs::read(&rec_path).unwrap(),
        rec_bytes,
        "valid replay recording must remain untouched after refused --trace-mmio aliases"
    );
}
