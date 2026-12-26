//! Stage 6 U4: JTAG DTM and OpenOCD `remote_bitbang`.
//!
//! `docs/dev-plan.md` §7 item 4. An in-process client speaks the character
//! protocol in OpenOCD `remote_bitbang.c` and shifts IR and DR. The TCP tests
//! use the same client against the native and flat run loops.

#[path = "common/public_elf.rs"]
#[allow(dead_code)]
mod public_elf;
mod shared_harness;

use assert_cmd::cargo::cargo_bin_cmd;
use ruscv_sim::core::RiscvCore;
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::{
    DebugModule, DmiBus, DmiFault, JtagDtm, RemoteBitbangConfig, RiscVSimulator, TapState,
};
use shared_harness::rbb::{Client, Link, TcpLink};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ENTRY: u64 = public_elf::BASE;
const IDCODE: u64 = 0xdead_beef;
const IR_IDCODE: u8 = 0x01;
const IR_DTMCS: u8 = 0x10;
const IR_DMI: u8 = 0x11;
const DMCONTROL: u8 = 0x10;
const DMSTATUS: u8 = 0x11;
const DATA0: u8 = 0x04;
const ABSTRACTCS: u8 = 0x16;
const COMMAND: u8 = 0x17;
const PROGBUF0: u8 = 0x20;
const ABSTRACTCS_BUSY: u32 = 1 << 12;
const DMACTIVE: u32 = 1;
const RESUMEREQ: u32 = 1 << 30;
const HALTREQ: u32 = 1 << 31;
/// `jal x0, -4`.
const JAL_BACK_4: u32 = 0xffdf_f06f;
const WFI: u32 = 0x1050_0073;

fn elf(code: &[u32]) -> Vec<u8> {
    public_elf::elf_with_code(code, 0, true, false, 0x4000)
}

fn exit_from(auipc_offset: i32) -> [u32; 4] {
    [
        public_elf::auipc(5, 1),
        public_elf::addi(5, 5, -auipc_offset),
        public_elf::addi(6, 0, 1),
        public_elf::sd(6, 5, 0),
    ]
}

struct ModuleBus {
    dm: DebugModule,
    hart: RiscvCore,
}

impl ModuleBus {
    fn new() -> Self {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(4096)));
        // A nop so a later step, if a test takes one, has something to fetch.
        mem.lock().unwrap().write_word(0, 0x0000_0013).unwrap();
        let hart = RiscvCore::new(mem.clone(), mem);
        Self {
            dm: DebugModule::new(),
            hart,
        }
    }
}

impl DmiBus for ModuleBus {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiFault> {
        Ok(self.dm.dmi_read(&mut self.hart, addr))
    }

    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiFault> {
        self.dm.dmi_write(&mut self.hart, addr, value);
        Ok(())
    }
}

struct MemoryLink {
    tap: JtagDtm,
    bus: ModuleBus,
}

impl Link for MemoryLink {
    fn exchange(&mut self, byte: u8) -> Option<u8> {
        self.tap
            .command(byte, &mut self.bus)
            .expect("in-process DMI")
            .tdo
    }

    fn tap_state(&self) -> Option<TapState> {
        Some(self.tap.tap_state())
    }

    fn latched_ir(&self) -> Option<u8> {
        Some(self.tap.latched_instruction())
    }
}

fn in_process_client() -> Client<MemoryLink> {
    Client {
        link: MemoryLink {
            tap: JtagDtm::new(),
            bus: ModuleBus::new(),
        },
        state: TapState::TestLogicReset,
    }
}

fn dmi_request(addr: u64, data: u64, op: u64) -> u64 {
    Client::<TcpLink>::dmi_req(addr as u8, data as u32, op)
}

fn dmi_write<L: Link>(client: &mut Client<L>, addr: u8, value: u32) {
    client.dmi_write(addr, value);
}

fn dmi_read<L: Link>(client: &mut Client<L>, addr: u8) -> u32 {
    client.dmi_read(addr)
}

fn abstract_read<L: Link>(client: &mut Client<L>, regno: u32) -> u64 {
    // aarsize 3, transfer, read. regno is the register number.
    dmi_write(client, COMMAND, (3 << 20) | (1 << 17) | regno);
    let abstractcs = dmi_read(client, ABSTRACTCS);
    assert_eq!((abstractcs >> 8) & 0b111, 0, "cmderr reading {regno:#x}");
    let low = u64::from(dmi_read(client, DATA0));
    let high = u64::from(dmi_read(client, DATA0 + 1));
    low | (high << 32)
}

fn wait_port(slot: &AtomicU16) -> u16 {
    let start = Instant::now();
    loop {
        let port = slot.load(Ordering::Acquire);
        if port != 0 {
            return port;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "remote_bitbang port was not published"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn config(halted: bool) -> (RemoteBitbangConfig, Arc<AtomicU16>) {
    let bound = Arc::new(AtomicU16::new(0));
    let config = RemoteBitbangConfig {
        port: 0,
        halted,
        bound_port: Some(Arc::clone(&bound)),
    };
    (config, bound)
}

/// §7 item 4. After Test-Logic-Reset the DR scan is IDCODE, without an IR scan.
#[test]
fn bitbang_client_reads_idcode_after_test_logic_reset() {
    let mut client = in_process_client();
    client.select_ir(0x1f);
    client.tlr();
    assert_eq!(client.latched_ir(), IR_IDCODE);
    assert_eq!(client.shift_dr(0, 32), IDCODE);
    assert_eq!(IDCODE & 1, 1, "JTAG requires IDCODE bit 0 to be 1");
}

/// §7 item 4. An unimplemented IR, including `0x00` and `0x1f`, selects BYPASS.
#[test]
fn unimplemented_ir_selects_bypass() {
    let mut client = in_process_client();
    for instruction in [0x00_u8, 0x02, 0x1f] {
        client.select_ir(instruction);
        // Bypass is one bit and captures 0, so the second TDO bit is the first TDI.
        let shifted = client.shift_dr(0b11, 2);
        assert_eq!(
            shifted, 0b10,
            "IR {instruction:#x} did not select a 1-bit bypass"
        );
    }
}

/// §7 item 4. `dtmcs.version` is 1 and `dtmcs.abits` is 7.
#[test]
fn dtmcs_reports_version_1_and_abits_7() {
    let mut client = in_process_client();
    client.select_ir(IR_DTMCS);
    let dtmcs = client.shift_dr(0, 32) as u32;
    assert_eq!(dtmcs & 0xf, 1, "dtmcs.version {dtmcs:#x}");
    assert_eq!((dtmcs >> 4) & 0x3f, 7, "dtmcs.abits {dtmcs:#x}");
    assert_eq!((dtmcs >> 12) & 0x7, 0, "idle hint is 0");
    assert_eq!(dtmcs & (1 << 16), 0, "dmireset reads as 0");
}

/// §7 item 4. A DMI read of `dmstatus` reports version 3.
#[test]
fn dmi_read_returns_dmstatus_version_3() {
    let mut client = in_process_client();
    dmi_write(&mut client, DMCONTROL, DMACTIVE);
    let dmstatus = dmi_read(&mut client, DMSTATUS);
    assert_eq!(dmstatus & 0xf, 3, "dmstatus.version {dmstatus:#x}");
    assert_ne!(dmstatus & 0xf, 0, "version is not the inactive read of 0");
    assert_ne!(dmstatus & 0xf, 2, "version is not 0.13");
    assert_ne!(dmstatus & 0xf, 4);
}

/// §7 item 4. `dmireset` clears a sticky DMI error.
///
/// Debug Spec 1.0 leaves DMI `op` 3 unspecified. This DTM records it as sticky
/// `dmistat` 2 so the clear is visible to the bitbang client. OpenOCD does not
/// send `op` 3.
#[test]
fn dmireset_clears_a_sticky_dmi_error() {
    let mut client = in_process_client();
    client.select_ir(IR_DMI);
    let _ignored = client.shift_dr(dmi_request(0, 0, 3), 41);
    let sticky = client.shift_dr(dmi_request(u64::from(DMSTATUS), 0, 1), 41);
    assert_eq!(sticky & 0b11, 2, "sticky failure stays in dmi.op");

    client.select_ir(IR_DTMCS);
    let dtmcs = client.shift_dr(0, 32) as u32;
    assert_eq!((dtmcs >> 10) & 0b11, 2, "dtmcs.dmistat {dtmcs:#x}");

    let during_clear = client.shift_dr(1 << 16, 32) as u32;
    assert_eq!(
        (during_clear >> 10) & 0b11,
        2,
        "clear is visible on the next scan"
    );
    let cleared = client.shift_dr(0, 32) as u32;
    assert_eq!((cleared >> 10) & 0b11, 0, "dmireset cleared dmistat");
    assert_eq!(cleared & (1 << 16), 0, "dmireset reads as 0");

    dmi_write(&mut client, DMCONTROL, DMACTIVE);
    assert_eq!(dmi_read(&mut client, DMSTATUS) & 0xf, 3);
}

/// §7 item 4 negative mutation. Reset must select IDCODE. Leaving the previous
/// instruction in the IR fails this test.
#[test]
fn reset_selects_idcode_instead_of_the_previous_instruction() {
    let mut client = in_process_client();
    client.select_ir(IR_DTMCS);
    assert_eq!(client.latched_ir(), IR_DTMCS);
    client.protocol_reset();
    assert_eq!(client.latched_ir(), IR_IDCODE);
    assert_ne!(client.latched_ir(), IR_DTMCS);
    let idcode = client.shift_dr(0, 32);
    assert_eq!(idcode, IDCODE);
    assert_ne!(
        idcode, 0x71,
        "a stuck dtmcs IR would scan dtmcs, not IDCODE"
    );

    client.select_ir(0x00);
    assert_eq!(client.latched_ir(), 0x00);
    client.tlr();
    assert_eq!(client.latched_ir(), IR_IDCODE);
    assert_ne!(
        client.latched_ir(),
        0x00,
        "Test-Logic-Reset left BYPASS selected"
    );
    assert_eq!(client.shift_dr(0, 32), IDCODE);
}

/// §7 item 4. `--halted` without `--rbb-port` fails before the guest is opened.
#[test]
fn halted_without_rbb_port_fails_before_the_guest_runs() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .args(["run", "/nonexistent/does-not-run.elf", "--halted"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stderr.contains("--halted requires --rbb-port"), "{stderr}");
    assert!(
        !stderr.contains("No such file") && !stderr.contains("Execution failed"),
        "{stderr}"
    );
    assert!(!stdout.contains("Execution Result"), "{stdout}");
}

#[test]
fn run_help_lists_the_debug_flags() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .args(["run", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("--rbb-port"), "{text}");
    assert!(text.contains("--halted"), "{text}");
}

/// §5. Flat `--rbb-port --halted` stops before the first instruction.
/// Halted time does not consume `max-cycles`.
#[test]
fn flat_halted_stops_before_the_first_instruction() {
    let mut code = vec![public_elf::addi(1, 0, 1)];
    code.extend(exit_from(4));
    let mut sim = RiscVSimulator::new(0x4000);
    sim.load_elf(&elf(&code)).unwrap();
    let (config, bound) = config(true);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(sim.run_debug(Some(1), config));
    });
    let port = wait_port(&bound);
    thread::sleep(Duration::from_millis(150));
    assert!(
        rx.try_recv().is_err(),
        "halted run consumed max-cycles or finished before the client connected"
    );

    let mut client = Client::connect(port);
    // Keep haltreq set. A dmcontrol write without it would release the latch.
    dmi_write(&mut client, DMCONTROL, DMACTIVE | HALTREQ);
    let dmstatus = dmi_read(&mut client, DMSTATUS);
    assert_eq!(dmstatus & 0xf, 3, "dmstatus.version {dmstatus:#x}");
    assert!(
        dmstatus & (1 << 8) != 0 && dmstatus & (1 << 9) != 0,
        "halted before fetch: {dmstatus:#x}"
    );
    assert_eq!(abstract_read(&mut client, 0x7b1), ENTRY, "dpc");
    assert_eq!(abstract_read(&mut client, 0xb02), 0, "minstret");
    assert_eq!(abstract_read(&mut client, 0x1001), 0, "addi did not retire");
    drop(client);

    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("flat run did not finish after the socket closed")
        .expect("flat run");
    assert_eq!(result.cycles, 0, "{result:?}");
    assert!(!result.timed_out, "{result:?}");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
}

/// U2 §3: a `postexec` command started over the bitbang socket completes and
/// stores 7 to `SIGNATURE`. The halted guest is a spin loop, so only the
/// buffer store and the resume can change it. The silent-socket grant itself
/// is proven by `executor::u3_tests::silent_bitbang_socket_does_not_block_a_busy_program_buffer_command`,
/// which drives this same boundary with a connected client that never writes.
const SIGNATURE: u64 = ENTRY + 0x400;

/// Window with no DMI traffic: a synchronization margin before the single
/// inspection. It is not what proves progress; the silent-socket test does.
const NO_INPUT_WINDOW: Duration = Duration::from_millis(250);

fn spinning_guest() -> Vec<u32> {
    let mut code = vec![public_elf::addi(1, 1, 1), JAL_BACK_4];
    code.extend(exit_from(8));
    code
}

fn write_register<L: Link>(client: &mut Client<L>, regno: u32, value: u64) {
    dmi_write(client, DATA0, value as u32);
    dmi_write(client, DATA0 + 1, (value >> 32) as u32);
    dmi_write(client, COMMAND, (3 << 20) | (1 << 17) | (1 << 16) | regno);
    assert_eq!(
        (dmi_read(client, ABSTRACTCS) >> 8) & 7,
        0,
        "cmderr writing {regno:#x}"
    );
}

/// An Access Memory read of one 32-bit word, valid only while halted.
fn read_memory_word<L: Link>(client: &mut Client<L>, address: u64) -> u32 {
    dmi_write(client, DATA0 + 2, address as u32);
    dmi_write(client, DATA0 + 3, (address >> 32) as u32);
    dmi_write(client, COMMAND, (2 << 24) | (2 << 20));
    assert_eq!((dmi_read(client, ABSTRACTCS) >> 8) & 7, 0, "cmderr reading");
    dmi_read(client, DATA0)
}

fn postexec_store_without_input<L: Link>(client: &mut Client<L>) {
    write_register(client, 0x1003, SIGNATURE);
    dmi_write(client, PROGBUF0, 0x0070_0293); // addi x5, x0, 7
    dmi_write(client, PROGBUF0 + 1, 0x0051_a023); // sw x5, 0(x3)
    dmi_write(client, COMMAND, (3 << 20) | (1 << 18));

    // The client sends nothing during the window. The inspection then reports
    // completion, and the signature read proves the store landed.
    thread::sleep(NO_INPUT_WINDOW);
    let abstractcs = dmi_read(client, ABSTRACTCS);
    assert_eq!(
        abstractcs & ABSTRACTCS_BUSY,
        0,
        "the command did not complete without client input: {abstractcs:#x}"
    );
    assert_eq!((abstractcs >> 8) & 7, 0, "{abstractcs:#x}");
    assert_eq!(
        read_memory_word(client, SIGNATURE),
        7,
        "the buffer store did not land"
    );
}

/// U2 §3: the flat run loop grants program-buffer work between boundaries.
#[test]
fn flat_postexec_completes_without_further_client_input() {
    let mut sim = RiscVSimulator::new(0x4000);
    sim.load_elf(&elf(&spinning_guest())).unwrap();
    let (config, bound) = config(true);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(
            sim.run_debug(Some(5_000_000), config)
                .map_err(|e| e.to_string()),
        );
    });
    let port = wait_port(&bound);
    let mut client = Client::connect(port);
    dmi_write(&mut client, DMCONTROL, DMACTIVE | HALTREQ);
    postexec_store_without_input(&mut client);
    dmi_write(&mut client, DMCONTROL, DMACTIVE | RESUMEREQ);
    drop(client);
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("flat run did not finish")
        .expect("flat run");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
}

/// U2 §3: the native run loop grants program-buffer work between boundaries.
#[test]
fn native_postexec_completes_without_further_client_input() {
    let bytes = elf(&spinning_guest());
    let (config, bound) = config(true);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(
            ruscv_sim::load_and_run_with_debug(&bytes, Some(5_000_000), None, None, false, config)
                .map_err(|e| e.to_string()),
        );
    });
    let port = wait_port(&bound);
    let mut client = Client::connect(port);
    dmi_write(&mut client, DMCONTROL, DMACTIVE | HALTREQ);
    postexec_store_without_input(&mut client);
    dmi_write(&mut client, DMCONTROL, DMACTIVE | RESUMEREQ);
    drop(client);
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("native run did not finish")
        .expect("native run");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
}

/// §5. Native `--rbb-port --halted` stops at the same reset entry.
#[test]
fn native_halted_stops_before_the_first_instruction() {
    let mut code = vec![public_elf::addi(1, 0, 1)];
    code.extend(exit_from(4));
    let bytes = elf(&code);
    let (config, bound) = config(true);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(ruscv_sim::load_and_run_with_debug(
            &bytes,
            Some(1),
            None,
            None,
            false,
            config,
        ));
    });
    let port = wait_port(&bound);
    let mut client = Client::connect(port);
    dmi_write(&mut client, DMCONTROL, DMACTIVE | HALTREQ);
    let dmstatus = dmi_read(&mut client, DMSTATUS);
    assert_eq!(dmstatus & 0xf, 3, "{dmstatus:#x}");
    assert!(dmstatus & (1 << 8) != 0, "{dmstatus:#x}");
    assert_eq!(abstract_read(&mut client, 0x7b1), ENTRY);
    assert_eq!(abstract_read(&mut client, 0xb02), 0);
    assert_eq!(abstract_read(&mut client, 0x1001), 0);
    drop(client);

    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("native run did not finish")
        .expect("native run");
    assert_eq!(result.cycles, 0, "{result:?}");
    assert!(!result.timed_out, "{result:?}");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
}

/// A running hart is polled at each boundary, so a client can read `dmstatus`
/// without `--halted`.
#[test]
fn running_flat_guest_serves_dmi_at_each_boundary() {
    let mut code = vec![public_elf::addi(1, 1, 1), JAL_BACK_4];
    code.extend(exit_from(8));
    let mut sim = RiscVSimulator::new(0x4000);
    sim.load_elf(&elf(&code)).unwrap();
    let (config, bound) = config(false);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(sim.run_debug(Some(5_000_000), config));
    });
    let port = wait_port(&bound);
    let mut client = Client::connect(port);
    dmi_write(&mut client, DMCONTROL, DMACTIVE);
    let dmstatus = dmi_read(&mut client, DMSTATUS);
    assert_eq!(dmstatus & 0xf, 3, "{dmstatus:#x}");
    assert!(
        dmstatus & (1 << 10) != 0,
        "the spinning hart is running: {dmstatus:#x}"
    );
    drop(client);
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("running guest did not notice the socket close")
        .expect("run");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
    assert!(!result.timed_out, "{result:?}");
}

/// Without a client, `--rbb-port` still lets the guest exit. A WFI with the
/// socket open waits instead of reporting `NoProgress`.
#[test]
fn rbb_guest_exits_without_a_client_and_wfi_waits() {
    let mut code = Vec::new();
    code.extend(exit_from(0));
    let mut sim = RiscVSimulator::new(0x4000);
    sim.load_elf(&elf(&code)).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(sim.run_debug(Some(1000), RemoteBitbangConfig::listen(0)));
    });
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("guest did not exit while the socket was idle")
        .expect("run");
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert!(result.error.is_none(), "{result:?}");
    assert!(!result.timed_out);

    let mut wfi = vec![WFI];
    wfi.extend(exit_from(4));
    let mut alone = RiscVSimulator::new(0x4000);
    alone.load_elf(&elf(&wfi)).unwrap();
    let stopped = alone.run(Some(100)).unwrap();
    assert_eq!(stopped.error.as_deref(), Some("NoProgress"));

    let mut waiting = RiscVSimulator::new(0x4000);
    waiting.load_elf(&elf(&wfi)).unwrap();
    let (config, bound) = config(false);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(waiting.run_debug(Some(100), config));
    });
    let _port = wait_port(&bound);
    thread::sleep(Duration::from_millis(200));
    assert!(
        rx.try_recv().is_err(),
        "attached WFI returned instead of waiting for the bitbang client"
    );
    // Closing the listener is not enough: nothing is connected. Connect and drop.
    let client = TcpStream::connect(("127.0.0.1", _port)).unwrap();
    drop(client);
    let result = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("WFI run did not finish when the client disconnected")
        .expect("run");
    assert_eq!(result.error.as_deref(), Some("remote_bitbang closed"));
    assert_ne!(result.error.as_deref(), Some("NoProgress"));
    assert_eq!(result.cycles, 1, "{result:?}");
    assert!(!result.timed_out);
}
