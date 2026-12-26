//! Shared integration-test harness helpers for `tests/`.
//!
//! Kept separate from `tests/common/mod.rs` so unrelated test suites can share
//! forwarding proxies, JTAG/RBB clients, flat debug-module setup, and RV64
//! instruction-sequence helpers without touching `tests/common/public_elf.rs`.
#![allow(dead_code, unused_imports, unused_macros)]

pub mod debug_flat {
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::{DebugPort, RiscVSimulator};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    pub const BASE: u64 = 0x8000_0000;
    pub const TOHOST: u64 = BASE + 0x1000;
    pub const ENTRY: u64 = BASE;

    pub const DMCONTROL: u8 = 0x10;
    pub const DMSTATUS: u8 = 0x11;
    pub const ABSTRACTCS: u8 = 0x16;
    pub const COMMAND: u8 = 0x17;
    pub const DATA0: u8 = 0x04;
    pub const PROGBUF0: u8 = 0x20;

    pub const HALTREQ: u32 = 1 << 31;
    pub const RESUMEREQ: u32 = 1 << 30;
    pub const ACKHAVERESET: u32 = 1 << 28;
    pub const NDMRESET: u32 = 1 << 1;
    pub const DMACTIVE: u32 = 1;

    /// `jal x0, -4`. The target is the instruction before this one.
    pub const JAL_BACK_4: u32 = 0xffdf_f06f;
    pub const WFI: u32 = 0x1050_0073;

    pub fn loaded(elf_bytes: &[u8]) -> RiscVSimulator {
        let mut sim = RiscVSimulator::new(0x4000);
        sim.load_elf(elf_bytes).unwrap();
        sim
    }

    pub fn bit(word: u32, index: u32) -> bool {
        word & (1 << index) != 0
    }

    pub fn cmderr(port: &DebugPort) -> u32 {
        (port.dmi_read(ABSTRACTCS).unwrap() >> 8) & 0b111
    }

    pub fn access_register(write: bool, regno: u32) -> u32 {
        (3 << 20) | (1 << 17) | (u32::from(write) << 16) | regno
    }

    pub fn read_reg(port: &DebugPort, regno: u32) -> u64 {
        port.dmi_write(COMMAND, access_register(false, regno))
            .unwrap();
        assert_eq!(cmderr(port), 0, "read regno {regno:#x}");
        let low = u64::from(port.dmi_read(DATA0).unwrap());
        let high = u64::from(port.dmi_read(DATA0 + 1).unwrap());
        low | (high << 32)
    }

    pub fn write_reg(port: &DebugPort, regno: u32, value: u64) {
        port.dmi_write(DATA0, value as u32).unwrap();
        port.dmi_write(DATA0 + 1, (value >> 32) as u32).unwrap();
        port.dmi_write(COMMAND, access_register(true, regno))
            .unwrap();
        assert_eq!(cmderr(port), 0, "write regno {regno:#x}");
    }

    /// One observation that the command already finished. Reading `abstractcs`
    /// while busy is legal and does not set `cmderr`, so this read cannot drive
    /// the command to completion.
    pub fn assert_idle(port: &DebugPort) {
        assert!(
            !bit(port.dmi_read(ABSTRACTCS).unwrap(), 12),
            "the command had not finished without further client input"
        );
    }

    pub fn wait_halted(port: &DebugPort, message: &str) {
        let start = Instant::now();
        while !bit(port.dmi_read(DMSTATUS).unwrap(), 8) {
            assert!(start.elapsed() < Duration::from_secs(10), "{message}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn wait_abstract_idle(port: &DebugPort, timeout: Duration) -> u32 {
        let start = Instant::now();
        loop {
            let abstractcs = port.dmi_read(ABSTRACTCS).unwrap();
            if !bit(abstractcs, 12) {
                return abstractcs;
            }
            assert!(
                start.elapsed() < timeout,
                "abstract command stayed busy past {timeout:?}: abstractcs={abstractcs:#x}"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn wait_turns(port: &DebugPort, min_exclusive: u64, message: &str) {
        let start = Instant::now();
        while port.completed_turns() <= min_exclusive {
            assert!(start.elapsed() < Duration::from_secs(10), "{message}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn spawn_sim(
        mut sim: RiscVSimulator,
        max_cycles: u64,
    ) -> (DebugPort, mpsc::Receiver<ruscv_sim::ExecutionResult>) {
        let port = sim.attach_debugger();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(sim.run(Some(max_cycles)).unwrap());
        });
        (port, rx)
    }

    pub fn _keep_simple_memory_unused(_: &SimpleMemory) {}
}

pub mod rbb {
    use ruscv_sim::TapState;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::thread;
    use std::time::{Duration, Instant};

    pub const IR_DMI: u8 = 0x11;

    pub trait Link {
        fn exchange(&mut self, byte: u8) -> Option<u8>;
        fn tap_state(&self) -> Option<TapState> {
            None
        }
        fn latched_ir(&self) -> Option<u8> {
            None
        }
    }

    pub struct TcpLink {
        stream: TcpStream,
    }

    impl TcpLink {
        pub fn connect(port: u16) -> Self {
            let mut stream = None;
            let start = Instant::now();
            while stream.is_none() {
                match TcpStream::connect(("127.0.0.1", port)) {
                    Ok(connected) => stream = Some(connected),
                    Err(error) => {
                        assert!(
                            start.elapsed() < Duration::from_secs(5),
                            "connect {port}: {error}"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }
            let stream = stream.expect("connected");
            stream.set_nodelay(true).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            Self { stream }
        }
    }

    impl Link for TcpLink {
        fn exchange(&mut self, byte: u8) -> Option<u8> {
            self.stream
                .write_all(&[byte])
                .expect("write remote_bitbang command");
            if byte != b'R' {
                return None;
            }
            let mut response = [0_u8; 1];
            self.stream.read_exact(&mut response).expect("read TDO");
            Some(response[0])
        }
    }

    /// OpenOCD `remote_bitbang_write`: bit 0 is TDI, bit 1 is TMS, bit 2 is TCK.
    pub fn encode(tck: bool, tms: bool, tdi: bool) -> u8 {
        let mut byte = b'0';
        if tdi {
            byte |= 1;
        }
        if tms {
            byte |= 2;
        }
        if tck {
            byte |= 4;
        }
        byte
    }

    pub fn next_state(state: TapState, tms: bool) -> TapState {
        use TapState::*;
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

    pub fn path(from: TapState, to: TapState) -> Vec<bool> {
        if from == to {
            return Vec::new();
        }
        let mut seen = [false; 16];
        let mut parent: [Option<(TapState, bool)>; 16] = [None; 16];
        let mut queue = VecDeque::new();
        queue.push_back(from);
        seen[from as usize] = true;
        while let Some(state) = queue.pop_front() {
            for tms in [false, true] {
                let next = next_state(state, tms);
                if seen[next as usize] {
                    continue;
                }
                seen[next as usize] = true;
                parent[next as usize] = Some((state, tms));
                if next == to {
                    let mut steps = Vec::new();
                    let mut cur = to;
                    while cur != from {
                        let (prev, tms_bit) = parent[cur as usize].unwrap();
                        steps.push(tms_bit);
                        cur = prev;
                    }
                    steps.reverse();
                    return steps;
                }
                queue.push_back(next);
            }
        }
        unreachable!("TAP FSM is strongly connected");
    }

    pub struct Client<L> {
        pub link: L,
        pub state: TapState,
    }

    impl Client<TcpLink> {
        pub fn connect(port: u16) -> Self {
            Self {
                link: TcpLink::connect(port),
                state: TapState::TestLogicReset,
            }
        }

        pub fn connect_tlr(port: u16) -> Self {
            let mut client = Self::connect(port);
            client.tlr();
            client
        }
    }

    impl<L: Link> Client<L> {
        pub fn clock(&mut self, tms: bool, tdi: bool, sample: bool) -> bool {
            self.link.exchange(encode(false, tms, tdi));
            let tdo = if sample {
                match self.link.exchange(b'R') {
                    Some(b'1') => true,
                    Some(b'0') => false,
                    other => panic!("TDO response {other:?}"),
                }
            } else {
                false
            };
            self.link.exchange(encode(true, tms, tdi));
            self.state = next_state(self.state, tms);
            if let Some(actual) = self.link.tap_state() {
                assert_eq!(actual, self.state, "client and TAP diverged");
            }
            tdo
        }

        pub fn tlr(&mut self) {
            for _ in 0..5 {
                self.clock(true, false, false);
            }
            assert_eq!(self.state, TapState::TestLogicReset);
        }

        pub fn protocol_reset(&mut self) {
            self.link.exchange(b'r');
            self.state = TapState::TestLogicReset;
            if let Some(actual) = self.link.tap_state() {
                assert_eq!(actual, TapState::TestLogicReset);
            }
        }

        pub fn goto(&mut self, target: TapState) {
            for tms in path(self.state, target) {
                self.clock(tms, false, false);
            }
            assert_eq!(self.state, target);
        }

        pub fn select_ir(&mut self, instruction: u8) {
            self.goto(TapState::ShiftIr);
            let _captured = self.shift_while(u64::from(instruction), 5);
            self.exit_to_idle();
        }

        pub fn shift_dr(&mut self, tdi: u64, bits: usize) -> u64 {
            self.goto(TapState::ShiftDr);
            let value = self.shift_while(tdi, bits);
            self.exit_to_idle();
            value
        }

        pub fn shift_while(&mut self, tdi: u64, bits: usize) -> u64 {
            let mut out = 0_u64;
            for bit in 0..bits {
                let tms = bit + 1 == bits;
                let tdi_bit = (tdi >> bit) & 1 == 1;
                if self.clock(tms, tdi_bit, true) {
                    out |= 1_u64 << bit;
                }
            }
            out
        }

        pub fn exit_to_idle(&mut self) {
            assert!(
                matches!(self.state, TapState::Exit1Dr | TapState::Exit1Ir),
                "scan ended in {:?}",
                self.state
            );
            self.clock(true, false, false);
            self.clock(false, false, false);
            assert_eq!(self.state, TapState::RunTestIdle);
        }

        pub fn latched_ir(&self) -> u8 {
            self.link
                .latched_ir()
                .expect("latched IR is visible on the in-process TAP")
        }

        pub fn dmi_req(addr: u8, data: u32, op: u64) -> u64 {
            (u64::from(addr) << 34) | (u64::from(data) << 2) | (op & 3)
        }

        pub fn dmi_write(&mut self, addr: u8, value: u32) {
            self.select_ir(IR_DMI);
            let _ = self.shift_dr(Self::dmi_req(addr, value, 2), 41);
            let status = self.shift_dr(Self::dmi_req(addr, 0, 0), 41);
            assert_eq!(status & 3, 0, "DMI write {addr:#x} failed: {status:#x}");
        }

        pub fn dmi_write_no_poll(&mut self, addr: u8, value: u32) {
            self.select_ir(IR_DMI);
            let _ = self.shift_dr(Self::dmi_req(addr, value, 2), 41);
        }

        pub fn dmi_read(&mut self, addr: u8) -> u32 {
            self.select_ir(IR_DMI);
            let _ = self.shift_dr(Self::dmi_req(addr, 0, 1), 41);
            let resp = self.shift_dr(Self::dmi_req(addr, 0, 0), 41);
            assert_eq!(resp & 3, 0, "DMI read {addr:#x} failed: {resp:#x}");
            ((resp >> 2) & 0xFFFF_FFFF) as u32
        }
    }
}

pub mod rv_asm {
    fn addi(rd: u8, rs1: u8, imm: i32) -> u32 {
        (((imm as u32) & 0xfff) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x13
    }

    fn lui(rd: u8, imm20: u32) -> u32 {
        ((imm20 & 0x000f_ffff) << 12) | (u32::from(rd) << 7) | 0x37
    }

    fn ori(rd: u8, rs1: u8, imm: i32) -> u32 {
        (((imm as u32) & 0xfff) << 20)
            | (u32::from(rs1) << 15)
            | (0b110 << 12)
            | (u32::from(rd) << 7)
            | 0x13
    }

    fn slli(rd: u8, rs1: u8, shamt: u8) -> u32 {
        (u32::from(shamt & 0x3f) << 20)
            | (u32::from(rs1) << 15)
            | (0b001 << 12)
            | (u32::from(rd) << 7)
            | 0x13
    }

    fn srli(rd: u8, rs1: u8, shamt: u8) -> u32 {
        (u32::from(shamt & 0x3f) << 20)
            | (u32::from(rs1) << 15)
            | (0b101 << 12)
            | (u32::from(rd) << 7)
            | 0x13
    }

    fn bne(rs1: u8, rs2: u8, offset: i32) -> u32 {
        let imm = offset as u32;
        (((imm >> 12) & 1) << 31)
            | (((imm >> 5) & 0x3f) << 25)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (0b001 << 12)
            | (((imm >> 1) & 0xf) << 8)
            | (((imm >> 11) & 1) << 7)
            | 0x63
    }

    /// Materializes any 64-bit constant into `rd` without RV64 sign-extension
    /// bugs in the `0x7fff_f800..=0x7fff_ffff` boundary range.
    pub fn push_li64(code: &mut Vec<u32>, rd: u8, val: u64) {
        let lo12 = (val as i64) << 52 >> 52;
        let hi = val.wrapping_sub(lo12 as u64);
        if hi == 0 {
            code.push(addi(rd, 0, lo12 as i32));
            return;
        }
        // `lui` sign-extends bit 31 on RV64, so `lui + addi` is exact iff `hi`
        // itself fits in a sign-extended 32-bit value. This rejects
        // `0x7fff_f800..=0x7fff_ffff`, where adding 0x800 flips bit 31 to 1.
        if i64::from(hi as i32) as u64 == hi {
            let hi20 = ((hi >> 12) as u32) & 0xf_ffff;
            code.push(lui(rd, hi20));
            if lo12 != 0 {
                code.push(addi(rd, rd, lo12 as i32));
            }
            return;
        }
        let top20 = ((val >> 44) & 0xf_ffff) as u32;
        code.push(lui(rd, top20));
        code.push(srli(rd, rd, 12));
        for shift in [33, 22, 11] {
            let chunk = ((val >> shift) & 0x7ff) as i32;
            code.push(slli(rd, rd, 11));
            if chunk != 0 {
                code.push(ori(rd, rd, chunk));
            }
        }
        let tail = (val & 0x7ff) as i32;
        code.push(slli(rd, rd, 11));
        if tail != 0 {
            code.push(ori(rd, rd, tail));
        }
    }

    pub fn patch_fail_branches(code: &mut [u32], fail_idx: usize) {
        patch_fail_branches_after(code, 0, fail_idx);
    }

    /// Patches every unresolved `bne rs1, rs2, 0` in `start_inclusive..fail_idx`
    /// to branch to `fail_idx`.
    pub fn patch_fail_branches_after(code: &mut [u32], start_inclusive: usize, fail_idx: usize) {
        for (idx, word) in code.iter_mut().enumerate() {
            if idx >= start_inclusive
                && idx < fail_idx
                && (*word & 0x7fff) == 0x1063
                && (*word >> 25) == 0
                && ((*word >> 7) & 0x1f) == 0
            {
                let off = ((fail_idx as isize - idx as isize) * 4) as i32;
                let rs1 = ((*word >> 15) & 0x1f) as u8;
                let rs2 = ((*word >> 20) & 0x1f) as u8;
                *word = bne(rs1, rs2, off);
            }
        }
    }
}

/// Forwards selected `BlockingTarget` methods to `self.$inner`.
macro_rules! forward_blocking_target {
    (@method $inner:ident declared_max_delay) => {
        fn declared_max_delay(&self) -> ruscv_sim::blocking::Femtoseconds {
            self.$inner.declared_max_delay()
        }
    };
    (@method $inner:ident b_transport) => {
        fn b_transport(&self, transaction: &mut ruscv_sim::blocking::BlockingTransaction<'_>) {
            self.$inner.b_transport(transaction);
        }
    };
    (@method $inner:ident transport_dbg) => {
        fn transport_dbg(&self, transaction: &mut ruscv_sim::blocking::BlockingDebug<'_>) -> usize {
            self.$inner.transport_dbg(transaction)
        }
    };
    (@method $inner:ident transport_reset) => {
        fn transport_reset(&self) -> bool {
            self.$inner.transport_reset()
        }
    };
    (@method $inner:ident get_direct_mem_ptr) => {
        fn get_direct_mem_ptr(
            &self,
            query: ruscv_sim::blocking::BlockingDirectMemQuery,
        ) -> ruscv_sim::blocking::BlockingDirectMemResponse {
            self.$inner.get_direct_mem_ptr(query)
        }
    };
    (@method $inner:ident register_direct_mem_invalidator) => {
        fn register_direct_mem_invalidator(
            &self,
            invalidator: ruscv_sim::blocking::BlockingDirectMemInvalidator,
        ) {
            self.$inner.register_direct_mem_invalidator(invalidator);
        }
    };
    ($inner:ident; $($method:ident),+ $(,)?) => {
        $(
            $crate::shared_harness::forward_blocking_target!(@method $inner $method);
        )+
    };
}
pub(crate) use forward_blocking_target;

/// Implements all 15 `MemoryInterface` methods by forwarding to a target
/// expression with `on_read` / `on_write` hooks.
macro_rules! impl_forwarding_memory_interface {
    (
        $ty:ty,
        read_target = |$sr:ident| $rt:expr,
        write_target = |$sw:ident| $wt:expr,
        size = |$ss:ident| $sz:expr,
        on_read = |$or_self:ident, $or_op:ident, $or_w:ident, $or_addr:ident| $or_body:expr,
        on_write = |$ow_self:ident, $ow_op:ident, $ow_w:ident, $ow_addr:ident, $ow_val:ident| $ow_body:expr $(,)?
    ) => {
        impl ruscv_sim::memory::MemoryInterface for $ty {
            fn read_dword(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_dword";
                let $or_w: u8 = 8;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_dword(addr)
            }
            fn read_word(&self, addr: u64) -> Result<u32, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_word";
                let $or_w: u8 = 4;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_word(addr)
            }
            fn read_half(&self, addr: u64) -> Result<u16, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_half";
                let $or_w: u8 = 2;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_half(addr)
            }
            fn read_byte(&self, addr: u64) -> Result<u8, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_byte";
                let $or_w: u8 = 1;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_byte(addr)
            }
            fn read_word_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_word_zext";
                let $or_w: u8 = 4;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_word_zext(addr)
            }
            fn read_half_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_half_zext";
                let $or_w: u8 = 2;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_half_zext(addr)
            }
            fn read_byte_zext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_byte_zext";
                let $or_w: u8 = 1;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_byte_zext(addr)
            }
            fn read_word_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_word_sext";
                let $or_w: u8 = 4;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_word_sext(addr)
            }
            fn read_half_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_half_sext";
                let $or_w: u8 = 2;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_half_sext(addr)
            }
            fn read_byte_sext(&self, addr: u64) -> Result<u64, ruscv_sim::memory::MemoryError> {
                let $or_self = self;
                let $or_op = "read_byte_sext";
                let $or_w: u8 = 1;
                let $or_addr = addr;
                $or_body;
                let $sr = self;
                $rt.read_byte_sext(addr)
            }
            fn write_dword(
                &mut self,
                addr: u64,
                value: u64,
            ) -> Result<(), ruscv_sim::memory::MemoryError> {
                let $ow_self = &mut *self;
                let $ow_op = "write_dword";
                let $ow_w: u8 = 8;
                let $ow_addr = addr;
                let $ow_val = value;
                $ow_body;
                let $sw = self;
                $wt.write_dword(addr, value)
            }
            fn write_word(
                &mut self,
                addr: u64,
                value: u32,
            ) -> Result<(), ruscv_sim::memory::MemoryError> {
                let $ow_self = &mut *self;
                let $ow_op = "write_word";
                let $ow_w: u8 = 4;
                let $ow_addr = addr;
                let $ow_val = u64::from(value);
                $ow_body;
                let $sw = self;
                $wt.write_word(addr, value)
            }
            fn write_half(
                &mut self,
                addr: u64,
                value: u16,
            ) -> Result<(), ruscv_sim::memory::MemoryError> {
                let $ow_self = &mut *self;
                let $ow_op = "write_half";
                let $ow_w: u8 = 2;
                let $ow_addr = addr;
                let $ow_val = u64::from(value);
                $ow_body;
                let $sw = self;
                $wt.write_half(addr, value)
            }
            fn write_byte(
                &mut self,
                addr: u64,
                value: u8,
            ) -> Result<(), ruscv_sim::memory::MemoryError> {
                let $ow_self = &mut *self;
                let $ow_op = "write_byte";
                let $ow_w: u8 = 1;
                let $ow_addr = addr;
                let $ow_val = u64::from(value);
                $ow_body;
                let $sw = self;
                $wt.write_byte(addr, value)
            }
            fn size(&self) -> usize {
                let $ss = self;
                $sz
            }
        }
    };
}
pub(crate) use impl_forwarding_memory_interface;
