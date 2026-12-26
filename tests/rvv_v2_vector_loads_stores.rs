//! Integration tests for RVV 1.0 Milestone V2: Full Vector Loads & Stores (`src/ext/rvv/mem.rs`).

#[allow(dead_code)]
mod common;

use ruscv_sim::blocking::{
    BlockingCommand, BlockingDebug, BlockingResponseStatus, BlockingTarget, BlockingTransaction,
    Femtoseconds, Transport, ZeroDelayRam,
};
use ruscv_sim::core::observation::Observation;
use ruscv_sim::core::trap::{ExceptionCause, Trap};
use ruscv_sim::core::{PrivilegeMode, RiscvCore, StepOutcome};
use ruscv_sim::csr::{machine, mstatus, supervisor};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::{load_and_run_image_with_config_and_rx, SYSTEM_BUS_UART_BASE};
use ruscv_sim::ext::rvv::{CSR_VL, CSR_VSTART, VTYPE_VILL};
use ruscv_sim::ext::{rvv_extension, rvv_extension_128, CompositionRoute, ExtensionRegistry};
use ruscv_sim::machine::{IsaProfile, Machine, MachineConfig, PlatformKind};
use ruscv_sim::memory::{MemoryInterface, SimpleMemory};
use ruscv_sim::physical::{
    AtomicAccess, AtomicAccessError, AtomicRequest, AtomicResponse, NativeRamBackend,
    PhysicalAccess, PhysicalAccessError, PhysicalAccessKind, PhysicalRequest, PhysicalResponse,
    ValidatedPhysicalAccess,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;

const WIDTH_8: u32 = 0b000;
const WIDTH_16: u32 = 0b101;
const WIDTH_32: u32 = 0b110;
const WIDTH_64: u32 = 0b111;

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

#[allow(clippy::too_many_arguments)]
const fn enc_vec_mem(
    nf_raw: u32,
    mew: u32,
    mop: u32,
    vm: bool,
    rs2_or_lumop: u32,
    rs1: u32,
    width: u32,
    vd_or_vs3: u32,
    opcode: u32,
) -> u32 {
    ((nf_raw & 0x7) << 29)
        | ((mew & 1) << 28)
        | ((mop & 0x3) << 26)
        | ((vm as u32) << 25)
        | ((rs2_or_lumop & 0x1F) << 20)
        | ((rs1 & 0x1F) << 15)
        | ((width & 0x7) << 12)
        | ((vd_or_vs3 & 0x1F) << 7)
        | (opcode & 0x7F)
}

const fn enc_vle(vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b00000, rs1, width, vd, 0x07)
}

const fn enc_vse(vs3: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b00000, rs1, width, vs3, 0x27)
}

const fn enc_vlseg(nf: u32, vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b00, vm, 0b00000, rs1, width, vd, 0x07)
}

const fn enc_vsseg(nf: u32, vs3: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b00, vm, 0b00000, rs1, width, vs3, 0x27)
}

const fn enc_vlr(n: u32, vd: u32, rs1: u32, width: u32) -> u32 {
    enc_vec_mem(n - 1, 0, 0b00, true, 0b01000, rs1, width, vd, 0x07)
}

const fn enc_vsr(n: u32, vs3: u32, rs1: u32) -> u32 {
    enc_vec_mem(n - 1, 0, 0b00, true, 0b01000, rs1, WIDTH_8, vs3, 0x27)
}

const fn enc_vlm(vd: u32, rs1: u32) -> u32 {
    enc_vec_mem(0, 0, 0b00, true, 0b01011, rs1, WIDTH_8, vd, 0x07)
}

const fn enc_vsm(vs3: u32, rs1: u32) -> u32 {
    enc_vec_mem(0, 0, 0b00, true, 0b01011, rs1, WIDTH_8, vs3, 0x27)
}

const fn enc_vleff(vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b10000, rs1, width, vd, 0x07)
}

const fn enc_vlsegff(nf: u32, vd: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b00, vm, 0b10000, rs1, width, vd, 0x07)
}

const fn enc_vlse(vd: u32, rs1: u32, rs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b10, vm, rs2, rs1, width, vd, 0x07)
}

const fn enc_vsse(vs3: u32, rs1: u32, rs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b10, vm, rs2, rs1, width, vs3, 0x27)
}

const fn enc_vlsseg(nf: u32, vd: u32, rs1: u32, rs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b10, vm, rs2, rs1, width, vd, 0x07)
}

const fn enc_vssseg(nf: u32, vs3: u32, rs1: u32, rs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b10, vm, rs2, rs1, width, vs3, 0x27)
}

const fn enc_vluxei(vd: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b01, vm, vs2, rs1, width, vd, 0x07)
}

const fn enc_vsuxei(vs3: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b01, vm, vs2, rs1, width, vs3, 0x27)
}

const fn enc_vloxei(vd: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b11, vm, vs2, rs1, width, vd, 0x07)
}

const fn enc_vsoxei(vs3: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b11, vm, vs2, rs1, width, vs3, 0x27)
}

const fn enc_vluxseg(nf: u32, vd: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b01, vm, vs2, rs1, width, vd, 0x07)
}

const fn enc_vsoxseg(nf: u32, vs3: u32, rs1: u32, vs2: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(nf - 1, 0, 0b11, vm, vs2, rs1, width, vs3, 0x27)
}

fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

#[allow(dead_code)]
fn enc_lui(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x37
}

fn enc_auipc(rd: u32, imm20: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | 0x17
}

fn enc_sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = imm as u32;
    let imm_hi = (u >> 5) & 0x7F;
    let imm_lo = u & 0x1F;
    (imm_hi << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | (imm_lo << 7) | 0x23
}

fn enc_csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
    ((csr as u32) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
}

fn enc_jal(rd: u32, offset: i32) -> u32 {
    let u = offset as u32;
    let b20 = (u >> 20) & 1;
    let b10_1 = (u >> 1) & 0x3FF;
    let b11 = (u >> 11) & 1;
    let b19_12 = (u >> 12) & 0xFF;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (rd << 7) | 0x6F
}

fn enc_flw(fd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b010 << 12) | (fd << 7) | 0x07
}

fn enc_flh(fd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (0b001 << 12) | (fd << 7) | 0x07
}

fn build_code_image(words: &[u32], size: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; size];
    for (i, &w) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    bytes
}

fn setup_core(
    words: &[u32],
    isa: IsaProfile,
    route: CompositionRoute,
    vlen: u32,
    ram_size: usize,
) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    {
        let mut m = ram.lock().unwrap();
        for (i, &w) in words.iter().enumerate() {
            m.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let port = || {
        Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), 0, ram_size),
        )))
    };
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram.clone(), port(), port());
    core.compose_isa(isa, vec![rvv_extension(vlen).unwrap()], route)
        .unwrap();
    core.set_ram_window(RAM_BASE, ram_size);
    core.reset(RAM_BASE, RAM_BASE);
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(
            machine::MSTATUS,
            (cur & !(mstatus::VS | mstatus::FS)) | mstatus::VS_INITIAL | mstatus::FS_INITIAL,
        )
        .unwrap();
    (core, ram)
}

fn set_mstatus_vs(core: &mut RiscvCore, vs: u64) {
    let cur = core.state().csr.read(machine::MSTATUS).unwrap();
    core.state_mut()
        .csr
        .write(machine::MSTATUS, (cur & !mstatus::VS) | vs)
        .unwrap();
}

fn read_vstart(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VSTART).unwrap()
}

fn write_vstart(core: &mut RiscvCore, val: u64) {
    core.write_csr(CSR_VSTART, val).unwrap();
}

fn read_vl(core: &RiscvCore) -> u64 {
    core.read_csr_as_machine(CSR_VL).unwrap()
}

fn step_until_pc(core: &mut RiscvCore, target_pc: u64, observe: bool) -> (usize, Vec<Observation>) {
    let mut turns = 0usize;
    let mut obs = Vec::new();
    while core.state().pc < target_pc {
        let res = core.step_transition(observe);
        turns += 1;
        if let Some(o) = res.observation {
            obs.push(o);
        }
        match res.outcome {
            StepOutcome::InstructionRetired(_) | StepOutcome::InstructionInProgress(_) => {}
            other => panic!("unexpected outcome at pc={:#x}: {other:?}", core.state().pc),
        }
        assert!(turns < 2000, "exceeded step limit");
    }
    (turns, obs)
}

#[derive(Debug)]
struct CountingDataAccess<T> {
    inner: T,
    reads: Arc<AtomicU64>,
    writes: Arc<AtomicU64>,
}

impl<T: PhysicalAccess> PhysicalAccess for CountingDataAccess<T> {
    fn access(
        &mut self,
        request: PhysicalRequest<'_>,
    ) -> Result<PhysicalResponse, PhysicalAccessError> {
        if request.category() == PhysicalAccessKind::DataWrite {
            self.writes.fetch_add(1, Ordering::Relaxed);
        } else {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.access(request)
    }
}

impl<T: AtomicAccess> AtomicAccess for CountingDataAccess<T> {
    fn access_atomic(
        &mut self,
        request: AtomicRequest<'_>,
    ) -> Result<AtomicResponse, AtomicAccessError> {
        self.inner.access_atomic(request)
    }
}

#[derive(Debug)]
struct ScriptedTlmRam {
    inner: ZeroDelayRam,
    reject_write_addr: Option<u64>,
    unknown_read_addr: Option<u64>,
}

impl ScriptedTlmRam {
    fn new() -> Self {
        Self {
            inner: ZeroDelayRam::new(),
            reject_write_addr: None,
            unknown_read_addr: None,
        }
    }
}

impl BlockingTarget for ScriptedTlmRam {
    fn b_transport(&self, tx: &mut BlockingTransaction<'_>) {
        tx.set_response_delay(Femtoseconds::new(0));
        let addr = tx.address();
        let len = tx.data_length() as u64;
        if tx.command() == BlockingCommand::Read {
            if let Some(bad) = self.unknown_read_addr {
                if addr <= bad && bad < addr + len {
                    tx.extension_mut().mark_outcome_unknown();
                    return;
                }
            }
        } else if let Some(bad) = self.reject_write_addr {
            if addr <= bad && bad < addr + len {
                tx.set_status(BlockingResponseStatus::AddressError);
                return;
            }
        }
        self.inner.b_transport(tx);
    }

    fn declared_max_delay(&self) -> Femtoseconds {
        Femtoseconds::new(0)
    }

    fn transport_dbg(&self, dbg: &mut BlockingDebug<'_>) -> usize {
        self.inner.transport_dbg(dbg)
    }

    fn transport_reset(&self) -> bool {
        self.inner.transport_reset()
    }
}

#[test]
fn composition_disjointness_with_rva23_scalar_and_fp_loads() {
    for profile in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
    ] {
        for route in [CompositionRoute::Bounded, CompositionRoute::UnboundedNative] {
            let reg = ExtensionRegistry::build(profile, route, vec![rvv_extension_128()])
                .expect("RVV must compose cleanly without overlapping F/D or Zfhmin");
            assert!(reg.has_vector_vs());
            assert!(reg.has_resumable_claims());
        }
    }

    // Verify `flh` (Zfhmin, width=1) and `flw` (F, width=2) still execute on Rva23Scalar + RVV.
    let words = vec![
        enc_flh(1, 10, 0),
        enc_flw(2, 10, 8),
        enc_vsetvli(5, 11, vtype_bits(false, false, 2, 0)),
        enc_vle(3, 10, WIDTH_32, true),
        enc_vsr(1, 3, 12),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        m.write_word(0x1000, 0xCAFE_3C00).unwrap();
        m.write_word(0x1004, 0xCAFE_BABE).unwrap();
        m.write_word(0x1008, 0x3F80_0000).unwrap();
    }
    core.state_mut().regs[10] = RAM_BASE + 0x1000;
    core.state_mut().regs[11] = 2;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;
    step_until_pc(&mut core, RAM_BASE + 20, false);
    assert_eq!(core.state().fpr.read(1).bits(), 0xFFFF_FFFF_FFFF_3C00);
    assert_eq!(core.state().fpr.read(2).bits(), 0xFFFF_FFFF_3F80_0000);
    let m = ram.lock().unwrap();
    assert_eq!(m.read_word(0x2000).unwrap(), 0xCAFE_3C00);
    assert_eq!(m.read_word(0x2004).unwrap(), 0xCAFE_BABE);
}

#[test]
fn unit_stride_all_widths_lmul_masked_tail_undisturbed_and_vs_status() {
    for (width, sew_bits, vsew, lmul_eighths, vlmul, vl) in [
        (WIDTH_8, 8u16, 0u32, 4u8, 7u32, 5u64),
        (WIDTH_16, 16, 1, 8, 0, 6),
        (WIDTH_32, 32, 2, 16, 1, 5),
        (WIDTH_64, 64, 3, 32, 2, 6),
    ] {
        let elem_bytes = (sew_bits / 8) as usize;
        let words = vec![
            enc_vlr(1, 0, 13, WIDTH_8),
            enc_vlr(4, 4, 14, WIDTH_8),
            enc_vsetvli(0, 10, vtype_bits(false, false, vsew, vlmul)),
            enc_vle(4, 11, width, false),
            enc_vse(4, 12, width, false),
            enc_vsr(4, 4, 15),
        ];
        let (mut core, ram) = setup_core(
            &words,
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            128,
            0x4000,
        );
        {
            let mut m = ram.lock().unwrap();
            for i in 0..8usize {
                let val = 0xA0u64
                    .wrapping_add(i as u64)
                    .wrapping_mul(0x0101_0101_0101_0101);
                for b in 0..elem_bytes {
                    m.write_byte((0x1000 + i * elem_bytes + b) as u64, (val >> (b * 8)) as u8)
                        .unwrap();
                    m.write_byte((0x2000 + i * elem_bytes + b) as u64, 0xEE)
                        .unwrap();
                }
            }
            m.write_byte(0x1800, 0b0001_0101).unwrap();
            for b in 0..64 {
                m.write_byte((0x1900 + b) as u64, 0x5A).unwrap();
            }
        }
        core.state_mut().regs[10] = vl;
        core.state_mut().regs[11] = RAM_BASE + 0x1000;
        core.state_mut().regs[12] = RAM_BASE + 0x2000;
        core.state_mut().regs[13] = RAM_BASE + 0x1800;
        core.state_mut().regs[14] = RAM_BASE + 0x1900;
        core.state_mut().regs[15] = RAM_BASE + 0x3000;

        step_until_pc(&mut core, RAM_BASE + 12, false);
        assert_eq!(read_vl(&core), vl);

        set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
        step_until_pc(&mut core, RAM_BASE + 16, false);
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_DIRTY
        );

        set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
        step_until_pc(&mut core, RAM_BASE + 20, false);
        assert_eq!(
            core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
            mstatus::VS_DIRTY,
            "multi-slice Bounded store updates vstart via InstructionInProgress so VS becomes Dirty"
        );

        step_until_pc(&mut core, RAM_BASE + 24, false);

        let max_elems = (128usize * usize::from(lmul_eighths)) / (8 * usize::from(sew_bits));
        let m = ram.lock().unwrap();
        for i in 0..max_elems {
            let active = (i as u64) < vl && (i % 2 == 0);
            for b in 0..elem_bytes {
                let vrf_byte = m.read_byte((0x3000 + i * elem_bytes + b) as u64).unwrap();
                let mem_byte = m.read_byte((0x2000 + i * elem_bytes + b) as u64).unwrap();
                let src_byte = m.read_byte((0x1000 + i * elem_bytes + b) as u64).unwrap();
                if active {
                    assert_eq!(vrf_byte, src_byte);
                    assert_eq!(mem_byte, src_byte);
                } else {
                    assert_eq!(
                        vrf_byte, 0x5A,
                        "tail/masked elem {i} disturbed for sew={sew_bits}, lmul_8={lmul_eighths}"
                    );
                    assert_eq!(
                        mem_byte, 0xEE,
                        "masked/tail RAM byte overwritten at elem {i}"
                    );
                }
            }
        }
    }

    // Store with incoming vstart == 0 on UnboundedNative preserves VS = Clean.
    let words_clean = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vse(4, 11, WIDTH_32, true),
    ];
    let (mut core_clean, _) = setup_core(
        &words_clean,
        IsaProfile::Rv64imafdc,
        CompositionRoute::UnboundedNative,
        128,
        0x4000,
    );
    core_clean.state_mut().regs[10] = 4;
    core_clean.state_mut().regs[11] = RAM_BASE + 0x1000;
    step_until_pc(&mut core_clean, RAM_BASE + 4, false);
    set_mstatus_vs(&mut core_clean, mstatus::VS_CLEAN);
    step_until_pc(&mut core_clean, RAM_BASE + 8, false);
    assert_eq!(
        core_clean.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_CLEAN,
        "UnboundedNative store with vstart == 0 must keep VS Clean"
    );

    // Store with incoming vstart != 0 clears vstart=0 and marks VS=Dirty.
    let words = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vse(4, 11, WIDTH_32, true),
    ];
    let (mut core, _) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    step_until_pc(&mut core, RAM_BASE + 4, false);
    write_vstart(&mut core, 3);
    set_mstatus_vs(&mut core, mstatus::VS_CLEAN);
    step_until_pc(&mut core, RAM_BASE + 8, false);
    assert_eq!(read_vstart(&core), 0);
    assert_eq!(
        core.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
}

#[test]
fn empty_suffix_and_all_masked_off_issue_zero_data_accesses() {
    let words = [
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vle(2, 11, WIDTH_32, true),
        enc_vse(2, 11, WIDTH_32, false),
    ];
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        for (i, &w) in words.iter().enumerate() {
            m.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let reads = Arc::new(AtomicU64::new(0));
    let writes = Arc::new(AtomicU64::new(0));
    let fetch_port = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let data_port = Arc::new(Mutex::new(CountingDataAccess {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        reads: reads.clone(),
        writes: writes.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram, fetch_port, data_port);
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![rvv_extension_128()],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_ram_window(RAM_BASE, 0x4000);
    core.reset(RAM_BASE, RAM_BASE);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);

    core.state_mut().regs[10] = 0; // vl = 0
    core.state_mut().regs[11] = 0xDEAD_BEEF_0000;
    step_until_pc(&mut core, RAM_BASE + 8, false);
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    core.state_mut().pc = RAM_BASE;
    core.state_mut().regs[10] = 4;
    step_until_pc(&mut core, RAM_BASE + 4, false);
    write_vstart(&mut core, 2);
    core.state_mut().pc = RAM_BASE + 8;
    step_until_pc(&mut core, RAM_BASE + 12, false);
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(read_vstart(&core), 0);
}

#[test]
fn strided_positive_zero_and_negative_strides() {
    let words = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vlse(1, 11, 12, WIDTH_32, true),
        enc_vlse(2, 11, 13, WIDTH_32, true),
        enc_vsse(1, 14, 15, WIDTH_32, true),
        enc_vsr(1, 2, 16),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        for i in 0..4usize {
            m.write_word((0x1000 + i * 12) as u64, 0x100 + i as u32)
                .unwrap();
        }
    }
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = 12;
    core.state_mut().regs[13] = 0;
    core.state_mut().regs[14] = RAM_BASE + 0x2030;
    core.state_mut().regs[15] = (-8i64) as u64;
    core.state_mut().regs[16] = RAM_BASE + 0x2400;

    step_until_pc(&mut core, RAM_BASE + 20, false);

    let m = ram.lock().unwrap();
    for i in 0..4usize {
        assert_eq!(
            m.read_word((0x2030 - i * 8) as u64).unwrap(),
            0x100 + i as u32
        );
        assert_eq!(m.read_word((0x2400 + i * 4) as u64).unwrap(), 0x100);
    }
}

#[test]
fn indexed_unordered_ordered_mixed_eew_and_ordered_overlap_store() {
    let words = vec![
        enc_vlr(1, 6, 13, WIDTH_8),
        enc_vlr(1, 5, 14, WIDTH_16),
        enc_vlr(1, 7, 15, WIDTH_16),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)), // SEW=32, LMUL=2
        enc_vluxei(2, 11, 6, WIDTH_8, true),
        enc_vloxei(4, 11, 5, WIDTH_16, true), // vd=v4..v5, vs2=v5 (highest part overlap!)
        enc_vsr(2, 2, 16),
        enc_vsr(2, 4, 17),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)), // SEW=32, LMUL=1
        enc_vsuxei(2, 18, 7, WIDTH_16, true),               // vsuxei16.v v2, (x18), v7
        enc_vsoxei(2, 12, 7, WIDTH_16, true),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        for off in (0..0x80).step_by(4) {
            m.write_word((0x1000 + off) as u64, 0xCAFE_0000 + off as u32)
                .unwrap();
        }
        for (i, &idx) in [12u8, 4, 24, 0, 32, 16].iter().enumerate() {
            m.write_byte((0x1800 + i) as u64, idx).unwrap();
        }
        for (i, &idx) in [8u16, 16, 24, 32, 40, 48].iter().enumerate() {
            m.write_half((0x1900 + i * 2) as u64, idx).unwrap();
        }
        for (i, &idx) in [12u16, 0, 28, 8].iter().enumerate() {
            m.write_half((0x1A00 + i * 2) as u64, idx).unwrap();
        }
    }
    core.state_mut().regs[10] = 6;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;
    core.state_mut().regs[13] = RAM_BASE + 0x1800;
    core.state_mut().regs[14] = RAM_BASE + 0x1900;
    core.state_mut().regs[15] = RAM_BASE + 0x1A00;
    core.state_mut().regs[16] = RAM_BASE + 0x2200;
    core.state_mut().regs[17] = RAM_BASE + 0x2300;
    core.state_mut().regs[18] = RAM_BASE + 0x2500;

    step_until_pc(&mut core, RAM_BASE + 32, false);
    core.state_mut().regs[10] = 4;
    step_until_pc(&mut core, RAM_BASE + 44, false);

    let m = ram.lock().unwrap();
    for (i, &idx) in [12u32, 4, 24, 0, 32, 16].iter().enumerate() {
        assert_eq!(
            m.read_word((0x2200 + i * 4) as u64).unwrap(),
            0xCAFE_0000 + idx
        );
    }
    for (i, &idx) in [8u32, 16, 24, 32, 40, 48].iter().enumerate() {
        assert_eq!(
            m.read_word((0x2300 + i * 4) as u64).unwrap(),
            0xCAFE_0000 + idx
        );
    }
    for (i, &dst_off) in [12u64, 0, 28, 8].iter().enumerate() {
        let src_idx = [12u32, 4, 24, 0][i];
        assert_eq!(
            m.read_word(0x2500 + dst_off).unwrap(),
            0xCAFE_0000 + src_idx
        );
        assert_eq!(
            m.read_word(0x2000 + dst_off).unwrap(),
            0xCAFE_0000 + src_idx
        );
    }
}

#[test]
fn segment_loads_stores_and_field_f_gt_0_fault_rollback_with_tlm() {
    let words = vec![
        enc_vlr(1, 16, 15, WIDTH_16),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vlseg(4, 4, 11, WIDTH_32, true),
        enc_vssseg(2, 4, 12, 13, WIDTH_32, true),
        enc_vlsseg(2, 10, 12, 13, WIDTH_32, true),
        enc_vluxseg(2, 8, 11, 16, WIDTH_16, true),
        enc_vsoxseg(2, 8, 14, 16, WIDTH_16, true),
        enc_vsr(4, 4, 17),
        enc_vsr(2, 10, 18),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        for elem in 0..3usize {
            for field in 0..4usize {
                m.write_word(
                    (0x1000 + (elem * 4 + field) * 4) as u64,
                    ((elem as u32) << 8) | field as u32,
                )
                .unwrap();
            }
            m.write_half((0x1800 + elem * 2) as u64, (elem * 16) as u16)
                .unwrap();
        }
    }
    core.state_mut().regs[10] = 3;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;
    core.state_mut().regs[13] = 16;
    core.state_mut().regs[14] = RAM_BASE + 0x2400;
    core.state_mut().regs[15] = RAM_BASE + 0x1800;
    core.state_mut().regs[17] = RAM_BASE + 0x3000;
    core.state_mut().regs[18] = RAM_BASE + 0x3200;

    step_until_pc(&mut core, RAM_BASE + 36, false);
    {
        let m = ram.lock().unwrap();
        for elem in 0..3usize {
            for field in 0..4usize {
                assert_eq!(
                    m.read_word((0x3000 + field * 16 + elem * 4) as u64)
                        .unwrap(),
                    ((elem as u32) << 8) | field as u32
                );
            }
            assert_eq!(
                m.read_word((0x2000 + elem * 16) as u64).unwrap(),
                (elem as u32) << 8
            );
            assert_eq!(
                m.read_word((0x2000 + elem * 16 + 4) as u64).unwrap(),
                ((elem as u32) << 8) | 1
            );
            assert_eq!(
                m.read_word((0x3200 + elem * 4) as u64).unwrap(),
                (elem as u32) << 8
            );
            assert_eq!(
                m.read_word((0x3210 + elem * 4) as u64).unwrap(),
                ((elem as u32) << 8) | 1
            );
            assert_eq!(
                m.read_word((0x2400 + elem * 16) as u64).unwrap(),
                (elem as u32) << 8
            );
            assert_eq!(
                m.read_word((0x2400 + elem * 16 + 4) as u64).unwrap(),
                ((elem as u32) << 8) | 1
            );
        }
    }

    // Segment field-f > 0 TargetRejected rollback on Machine with ScriptedTlmRam:
    let words2 = vec![
        enc_vlr(4, 4, 12, WIDTH_8),
        enc_vsetvli(0, 10, vtype_bits(false, false, 3, 1)), // SEW=64, LMUL=2
        enc_vsseg(2, 4, 11, WIDTH_64, true),                // vsseg2e64.v v4..v7, (x11)
        enc_jal(0, 0),
    ];
    let mut img_bytes = build_code_image(&words2, 0x2000);
    img_bytes[0x1010..0x1018].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
    for elem in 0..3usize {
        img_bytes[0x1200 + elem * 8..0x1200 + elem * 8 + 8]
            .copy_from_slice(&(0xAA00u64 + elem as u64).to_le_bytes());
        img_bytes[0x1220 + elem * 8..0x1220 + elem * 8 + 8]
            .copy_from_slice(&(0xBB00u64 + elem as u64).to_le_bytes());
    }
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &img_bytes).unwrap());

    let mut target = ScriptedTlmRam::new();
    target.reject_write_addr = Some(RAM_BASE + 0x1018);
    let target = Arc::new(target);

    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.transport = Transport::Tlm(target);
    cfg.extensions = vec![rvv_extension_128()];
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();

    {
        machine.request_quiesce().unwrap();
        machine.try_drain().unwrap();
        let mut s = machine.inspect().unwrap().hart;
        s.csr.write(machine::MSTATUS, mstatus::VS_INITIAL).unwrap();
        s.csr.write(machine::MTVEC, RAM_BASE + 0x400).unwrap();
        s.regs[10] = 3;
        s.regs[11] = RAM_BASE + 0x1000;
        s.regs[12] = RAM_BASE + 0x1200;
        machine.set_hart_state(s).unwrap();
        machine.resume().unwrap();
    }

    loop {
        let step = machine.step(true).unwrap();
        let retired_pc = match step.hart().outcome {
            StepOutcome::InstructionRetired(r) => Some(r.pc),
            _ => None,
        };
        drop(step);
        if retired_pc == Some(RAM_BASE) {
            break;
        }
    }
    assert!(matches!(
        machine.step(true).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));

    // Slice 1: element 0 commits, then InstructionInProgress yields before element 1.
    let slice1 = machine.step(true).unwrap();
    assert!(
        matches!(slice1.hart().outcome, StepOutcome::InstructionInProgress(_)),
        "expected InstructionInProgress after element 0, got {:?}",
        slice1.hart().outcome
    );
    let Some(Observation::Progress(prog_rec)) = &slice1.hart().observation else {
        panic!("expected ProgressRecord on slice 1");
    };
    let slice1_writes: Vec<u64> = prog_rec
        .effects
        .memory
        .iter()
        .filter(|m| !m.implicit && m.write.is_some())
        .map(|m| m.guest_address)
        .collect();
    assert_eq!(slice1_writes, vec![RAM_BASE + 0x1000, RAM_BASE + 0x1008]);
    drop(slice1);

    // Slice 2: element 1 field 0 writes then field 1 rejects -> rolls back field 0, traps StoreAccessFault!
    let trap_step = machine.step(true).unwrap();
    let StepOutcome::TrapEntered(trap) = trap_step.hart().outcome else {
        panic!("expected TrapEntered, got {:?}", trap_step.hart().outcome);
    };
    assert_eq!(
        trap.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(trap.mtval, RAM_BASE + 0x1018);
    let Some(Observation::Trap(trap_rec)) = &trap_step.hart().observation else {
        panic!("expected TrapRecord");
    };
    assert!(
        trap_rec.effects.memory.is_empty(),
        "faulting element 1 must be rolled back with zero duplicate or rollback effects: {:?}",
        trap_rec.effects.memory
    );
    drop(trap_step);

    let ram_bytes = machine.read_mem(0x1000, 32).unwrap();
    assert_eq!(
        u64::from_le_bytes(ram_bytes[0..8].try_into().unwrap()),
        0xAA00
    );
    assert_eq!(
        u64::from_le_bytes(ram_bytes[8..16].try_into().unwrap()),
        0xBB00
    );
    assert_eq!(
        u64::from_le_bytes(ram_bytes[16..24].try_into().unwrap()),
        0xDEAD_BEEF_CAFE_BABE,
        "element 1 field 0 must be rolled back to sentinel"
    );
    let inspected = machine.inspect().unwrap();
    assert_eq!(inspected.read_csr_as_machine(CSR_VSTART).unwrap(), 1);
    assert_eq!(
        inspected.read_csr(machine::MSTATUS).unwrap() & mstatus::VS,
        mstatus::VS_DIRTY
    );
}

#[test]
fn sv39_cross_page_segment_trap_and_vstart_retry() {
    let words = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vlseg(2, 4, 11, WIDTH_32, true),
        enc_vsr(2, 4, 12),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x10000,
    );
    {
        let mut m = ram.lock().unwrap();
        let l1_pa = RAM_BASE + 0x5000;
        let l0_pa = RAM_BASE + 0x6000;
        m.write_dword(0x4000 + 2 * 8, ((RAM_BASE >> 12) << 10) | 0xCF)
            .unwrap();
        m.write_dword(0x4000, ((l1_pa >> 12) << 10) | 0x01).unwrap();
        m.write_dword(0x5000, ((l0_pa >> 12) << 10) | 0x01).unwrap();
        m.write_dword(
            0x6000 + 0x10 * 8,
            (((RAM_BASE + 0x2000) >> 12) << 10) | 0xC7,
        )
        .unwrap();

        m.write_word(0x2FF4, 0x1111_0001).unwrap();
        m.write_word(0x2FF8, 0x2222_0002).unwrap();
        m.write_word(0x2FFC, 0x3333_0003).unwrap();
        m.write_word(0x3000, 0x4444_0004).unwrap();
        m.write_word(0x3004, 0x5555_0005).unwrap();
        m.write_word(0x3008, 0x6666_0006).unwrap();
    }

    let satp_val = (8u64 << 60) | ((RAM_BASE + 0x4000) >> 12);
    core.state_mut()
        .csr
        .write(supervisor::SATP, satp_val)
        .unwrap();
    core.state_mut()
        .csr
        .write(supervisor::STVEC, RAM_BASE + 0x800)
        .unwrap();
    core.state_mut()
        .csr
        .write(
            machine::MEDELEG,
            1 << (ExceptionCause::LoadPageFault as u32),
        )
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);

    core.state_mut().regs[10] = 3;
    core.state_mut().regs[11] = 0x1_0FF4;
    core.state_mut().regs[12] = 0x1_0F00;

    step_until_pc(&mut core, RAM_BASE + 4, false);

    let trap_step = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = trap_step.outcome else {
        panic!("expected LoadPageFault, got {:?}", trap_step.outcome);
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadPageFault));
    assert_eq!(trap.mtval, 0x1_1000);
    assert_eq!(read_vstart(&core), 1);

    let Some(Observation::Trap(trap_rec)) = &trap_step.observation else {
        panic!("expected TrapRecord");
    };
    for v in &trap_rec.effects.vrf {
        assert_eq!(
            &v.after[4..8],
            &[0, 0, 0, 0],
            "elem 1 must remain zero on trap"
        );
    }

    ram.lock()
        .unwrap()
        .write_dword(
            0x6000 + 0x11 * 8,
            (((RAM_BASE + 0x3000) >> 12) << 10) | 0xC7,
        )
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().pc = RAM_BASE + 4;

    step_until_pc(&mut core, RAM_BASE + 12, false);
    assert_eq!(read_vstart(&core), 0);

    let m = ram.lock().unwrap();
    assert_eq!(m.read_word(0x2F00).unwrap(), 0x1111_0001);
    assert_eq!(m.read_word(0x2F04).unwrap(), 0x3333_0003);
    assert_eq!(m.read_word(0x2F08).unwrap(), 0x5555_0005);
    assert_eq!(m.read_word(0x2F10).unwrap(), 0x2222_0002);
    assert_eq!(m.read_word(0x2F14).unwrap(), 0x4444_0004);
    assert_eq!(m.read_word(0x2F18).unwrap(), 0x6666_0006);
}

#[test]
fn mask_and_whole_register_loads_stores_ignore_vill_and_respect_vstart() {
    let words = vec![
        enc_vlr(1, 3, 13, WIDTH_8),
        enc_vsetvli(0, 10, vtype_bits(false, false, 0, 0)),
        enc_vlm(3, 11),
        enc_vsm(3, 12),
        enc_vsr(1, 3, 14),
    ];
    let (mut core, ram) = setup_core(
        &words,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram.lock().unwrap();
        m.write_byte(0x1800, 0x77).unwrap();
        m.write_byte(0x1000, 0xAA).unwrap();
        m.write_byte(0x1001, 0x55).unwrap();
        m.write_byte(0x1002, 0xFF).unwrap();
        m.write_byte(0x2000, 0x99).unwrap();
    }
    core.state_mut().regs[10] = 11;
    core.state_mut().regs[11] = RAM_BASE + 0x1000;
    core.state_mut().regs[12] = RAM_BASE + 0x2000;
    core.state_mut().regs[13] = RAM_BASE + 0x1800;
    core.state_mut().regs[14] = RAM_BASE + 0x2400;
    step_until_pc(&mut core, RAM_BASE + 8, false);

    write_vstart(&mut core, 1);
    step_until_pc(&mut core, RAM_BASE + 12, false);
    assert_eq!(read_vstart(&core), 0);

    write_vstart(&mut core, 1);
    step_until_pc(&mut core, RAM_BASE + 20, false);
    {
        let m = ram.lock().unwrap();
        assert_eq!(m.read_byte(0x2400).unwrap(), 0x77);
        assert_eq!(m.read_byte(0x2401).unwrap(), 0x55);
        assert_eq!(m.read_byte(0x2402).unwrap(), 0x00);
        assert_eq!(m.read_byte(0x2000).unwrap(), 0x99);
        assert_eq!(m.read_byte(0x2001).unwrap(), 0x55);
    }

    let words2 = vec![
        enc_vlr(1, 4, 13, WIDTH_32),
        enc_vlr(2, 4, 11, WIDTH_32),
        enc_vsr(2, 4, 12),
        enc_vsr(2, 4, 14),
    ];
    let (mut core2, ram2) = setup_core(
        &words2,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    assert_eq!(
        core2
            .read_csr_as_machine(ruscv_sim::ext::rvv::CSR_VTYPE)
            .unwrap(),
        VTYPE_VILL
    );
    assert_eq!(read_vl(&core2), 0);
    {
        let mut m = ram2.lock().unwrap();
        m.write_word(0x1800, 0x1234_5678).unwrap();
        for i in 0..8usize {
            m.write_word((0x1000 + i * 4) as u64, 0x8000_0000 + i as u32)
                .unwrap();
        }
        m.write_half(0x2000, 0xABCD).unwrap();
    }
    core2.state_mut().regs[11] = RAM_BASE + 0x1000;
    core2.state_mut().regs[12] = RAM_BASE + 0x2000;
    core2.state_mut().regs[13] = RAM_BASE + 0x1800;
    core2.state_mut().regs[14] = RAM_BASE + 0x2400;

    step_until_pc(&mut core2, RAM_BASE + 4, false);
    write_vstart(&mut core2, 1);
    step_until_pc(&mut core2, RAM_BASE + 8, false);

    write_vstart(&mut core2, 2);
    step_until_pc(&mut core2, RAM_BASE + 16, false);
    {
        let m = ram2.lock().unwrap();
        assert_eq!(m.read_word(0x2400).unwrap(), 0x1234_5678);
        assert_eq!(m.read_half(0x2000).unwrap(), 0xABCD);
        assert_eq!(m.read_half(0x2002).unwrap(), 0x1234);
        for i in 1..8usize {
            assert_eq!(
                m.read_word((0x2400 + i * 4) as u64).unwrap(),
                0x8000_0000 + i as u32
            );
            assert_eq!(
                m.read_word((0x2000 + i * 4) as u64).unwrap(),
                0x8000_0000 + i as u32
            );
        }
    }
}

#[test]
fn fault_only_first_zero_trap_nonzero_shorten_masked_zero_slices_and_unknown() {
    let words_zero = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vleff(2, 11, WIDTH_32, true),
    ];
    let (mut core, _) = setup_core(
        &words_zero,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    core.state_mut().regs[10] = 4;
    core.state_mut().regs[11] = SYSTEM_BUS_UART_BASE;
    step_until_pc(&mut core, RAM_BASE + 4, false);
    let t = core.step_transition(true);
    let StepOutcome::TrapEntered(trap) = t.outcome else {
        panic!("expected TrapEntered on elem 0 fault");
    };
    assert_eq!(trap.cause, Trap::Exception(ExceptionCause::LoadAccessFault));
    assert_eq!(read_vstart(&core), 0);
    assert_eq!(read_vl(&core), 4);

    let words_masked = vec![
        enc_vlr(1, 0, 12, WIDTH_8),
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vleff(2, 11, WIDTH_32, false),
        enc_vsr(2, 2, 13),
    ];
    let (mut core_m, ram_m) = setup_core(
        &words_masked,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    {
        let mut m = ram_m.lock().unwrap();
        m.write_byte(0x1800, 0b110).unwrap();
        m.write_word(0x3FFC, 0xAAAA_BBBB).unwrap();
    }
    core_m.state_mut().regs[10] = 4;
    core_m.state_mut().regs[11] = RAM_BASE + 0x3FF8;
    core_m.state_mut().regs[12] = RAM_BASE + 0x1800;
    core_m.state_mut().regs[13] = RAM_BASE + 0x2000;
    step_until_pc(&mut core_m, RAM_BASE + 16, false);
    assert_eq!(read_vl(&core_m), 2);
    assert_eq!(read_vstart(&core_m), 0);
    assert_eq!(
        ram_m.lock().unwrap().read_word(0x2004).unwrap(),
        0xAAAA_BBBB
    );

    let words_slice = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 1)),
        enc_vlsegff(2, 4, 11, WIDTH_32, true),
        enc_vsr(4, 4, 12),
    ];
    let (mut core_s, ram_s) = setup_core(
        &words_slice,
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        256,
        0x4000,
    );
    {
        let mut m = ram_s.lock().unwrap();
        for i in 0..5usize {
            m.write_word((0x3FD8 + i * 8) as u64, 0x10 + i as u32)
                .unwrap();
            m.write_word((0x3FD8 + i * 8 + 4) as u64, 0x20 + i as u32)
                .unwrap();
        }
    }
    core_s.state_mut().regs[10] = 10;
    core_s.state_mut().regs[11] = RAM_BASE + 0x3FD8;
    core_s.state_mut().regs[12] = RAM_BASE + 0x2000;
    step_until_pc(&mut core_s, RAM_BASE + 4, false);
    let (turns, _) = step_until_pc(&mut core_s, RAM_BASE + 8, false);
    assert!(
        turns >= 2,
        "expected multi-slice InstructionInProgress, got {turns}"
    );
    assert_eq!(read_vl(&core_s), 5);
    assert_eq!(read_vstart(&core_s), 0);
    step_until_pc(&mut core_s, RAM_BASE + 12, false);
    {
        let m = ram_s.lock().unwrap();
        for i in 0..5usize {
            assert_eq!(
                m.read_word((0x2000 + i * 4) as u64).unwrap(),
                0x10 + i as u32
            );
            assert_eq!(
                m.read_word((0x2040 + i * 4) as u64).unwrap(),
                0x20 + i as u32
            );
        }
    }

    let words_unk = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vleff(2, 11, WIDTH_32, true),
        enc_jal(0, 0),
    ];
    let mut img = build_code_image(&words_unk, 0x2000);
    img[0x1000..0x1004].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &img).unwrap());
    let mut target = ScriptedTlmRam::new();
    target.unknown_read_addr = Some(RAM_BASE + 0x1004);
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rv64imafdc;
    cfg.transport = Transport::Tlm(Arc::new(target));
    cfg.extensions = vec![rvv_extension_128()];
    let machine = Machine::new(cfg);
    machine.install(image).unwrap();
    machine.resume().unwrap();
    {
        machine.request_quiesce().unwrap();
        machine.try_drain().unwrap();
        let mut s = machine.inspect().unwrap().hart;
        s.csr.write(machine::MSTATUS, mstatus::VS_INITIAL).unwrap();
        s.regs[10] = 4;
        s.regs[11] = RAM_BASE + 0x1000;
        machine.set_hart_state(s).unwrap();
        machine.resume().unwrap();
    }
    assert!(matches!(
        machine.step(true).unwrap().hart().outcome,
        StepOutcome::InstructionRetired(_)
    ));
    let unk_step = machine.step(true).unwrap();
    assert!(
        matches!(unk_step.hart().outcome, StepOutcome::SimulatorFailure(_)),
        "UnknownCompletion at i > 0 must quarantine, got {:?}",
        unk_step.hart().outcome
    );

    // 5. All widths vle{8,16,64}ff.v shorten vl cleanly at RAM boundary.
    for (width, vsew, elem_bytes, expected_vl) in [
        (WIDTH_8, 0u32, 1u64, 3u64),
        (WIDTH_16, 1, 2, 2),
        (WIDTH_64, 3, 8, 1),
    ] {
        let words_w = vec![
            enc_vsetvli(0, 10, vtype_bits(false, false, vsew, 0)),
            enc_vleff(2, 11, width, true),
        ];
        let (mut cw, _) = setup_core(
            &words_w,
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            128,
            0x4000,
        );
        cw.state_mut().regs[10] = 4;
        cw.state_mut().regs[11] = RAM_BASE + 0x4000 - expected_vl * elem_bytes;
        step_until_pc(&mut cw, RAM_BASE + 8, false);
        assert_eq!(read_vl(&cw), expected_vl, "width={width} vl shortening");
        assert_eq!(read_vstart(&cw), 0);
    }
}

#[test]
fn bounded_vs_unbounded_equivalence_disjoint_observations_and_public_elf_path() {
    let program = vec![
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 2)),
        enc_vle(4, 11, WIDTH_32, true),
        enc_vse(4, 12, WIDTH_32, true),
        enc_vlseg(2, 8, 11, WIDTH_32, true),
        enc_vsseg(2, 8, 13, WIDTH_32, true),
        enc_vsr(8, 8, 14),
    ];

    let init_ram = |ram: &Arc<Mutex<SimpleMemory>>| {
        let mut m = ram.lock().unwrap();
        for i in 0..32usize {
            m.write_word((0x1000 + i * 4) as u64, 0x5000 + i as u32)
                .unwrap();
        }
    };

    let (mut core_b, ram_b) = setup_core(
        &program,
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        128,
        0x4000,
    );
    init_ram(&ram_b);
    core_b.state_mut().regs[10] = 16;
    core_b.state_mut().regs[11] = RAM_BASE + 0x1000;
    core_b.state_mut().regs[12] = RAM_BASE + 0x2000;
    core_b.state_mut().regs[13] = RAM_BASE + 0x2800;
    core_b.state_mut().regs[14] = RAM_BASE + 0x3000;

    let (mut core_n, ram_n) = setup_core(
        &program,
        IsaProfile::Rva23Scalar,
        CompositionRoute::UnboundedNative,
        128,
        0x4000,
    );
    init_ram(&ram_n);
    core_n.state_mut().regs[10] = 16;
    core_n.state_mut().regs[11] = RAM_BASE + 0x1000;
    core_n.state_mut().regs[12] = RAM_BASE + 0x2000;
    core_n.state_mut().regs[13] = RAM_BASE + 0x2800;
    core_n.state_mut().regs[14] = RAM_BASE + 0x3000;

    let (turns_b, obs_b) = step_until_pc(&mut core_b, RAM_BASE + 24, true);
    let (turns_n, _) = step_until_pc(&mut core_n, RAM_BASE + 24, false);

    assert_eq!(turns_n, 6);
    assert!(
        turns_b > 12,
        "bounded route must slice into many turns, got {turns_b}"
    );
    let progress_count = obs_b
        .iter()
        .filter(|o| matches!(o, Observation::Progress(_)))
        .count();
    let commit_count = obs_b
        .iter()
        .filter(|o| matches!(o, Observation::Commit(_)))
        .count();
    assert_eq!(commit_count, 6);
    assert_eq!(progress_count + commit_count, turns_b);

    assert_eq!(read_vstart(&core_b), read_vstart(&core_n));
    assert_eq!(read_vl(&core_b), read_vl(&core_n));
    assert_eq!(
        core_b.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS,
        core_n.state().csr.read(machine::MSTATUS).unwrap() & mstatus::VS
    );

    let mut vle_addrs = Vec::new();
    for o in &obs_b {
        match o {
            Observation::Progress(p) if p.progress.pc == RAM_BASE + 4 => {
                for m in &p.effects.memory {
                    if !m.implicit && m.read.is_some() {
                        vle_addrs.push(m.guest_address);
                    }
                }
            }
            Observation::Commit(c) if c.retired.pc == RAM_BASE + 4 => {
                for m in &c.effects.memory {
                    if !m.implicit && m.read.is_some() {
                        vle_addrs.push(m.guest_address);
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(vle_addrs.len(), 16);
    for (i, &addr) in vle_addrs.iter().enumerate() {
        assert_eq!(addr, RAM_BASE + 0x1000 + (i as u64) * 4);
    }

    {
        let mb = ram_b.lock().unwrap();
        let mn = ram_n.lock().unwrap();
        for off in 0x2000..0x3100u64 {
            assert_eq!(mb.read_byte(off).unwrap(), mn.read_byte(off).unwrap());
        }
    }

    // Public ELF path: build a real ELF64 image via `common::public_elf::elf_with_signature`,
    // load via `LoadImage::parse`, exercise unit-stride (`vle32`/`vse32`), strided
    // (`vlse32`/`vsse32`), and indexed (`vluxei16`/`vsoxei16`) vector memory ops, and verify
    // every transferred word in guest code before writing `tohost = 1` (pass) vs `tohost = 3` (fail).
    let enc_sw = |rs2: u8, rs1: u8, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (0b010 << 12)
            | ((u & 0x1F) << 7)
            | 0x23
    };
    let enc_sh = |rs2: u8, rs1: u8, imm: i32| -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (0b001 << 12)
            | ((u & 0x1F) << 7)
            | 0x23
    };
    let enc_lw = |rd: u8, rs1: u8, imm: i32| -> u32 {
        (((imm as u32) & 0xFFF) << 20)
            | (u32::from(rs1) << 15)
            | (0b010 << 12)
            | (u32::from(rd) << 7)
            | 0x03
    };
    let enc_bne = |rs1: u8, rs2: u8, imm: i32| -> u32 {
        let u = imm as u32;
        let b12 = (u >> 12) & 1;
        let b11 = (u >> 11) & 1;
        let b10_5 = (u >> 5) & 0x3F;
        let b4_1 = (u >> 1) & 0xF;
        (b12 << 31)
            | (b10_5 << 25)
            | (u32::from(rs2) << 20)
            | (u32::from(rs1) << 15)
            | (0b001 << 12)
            | (b4_1 << 8)
            | (b11 << 7)
            | 0x63
    };

    let mut guest: Vec<u32> = Vec::new();
    let mut bne_fixups: Vec<usize> = Vec::new();
    // Enable mstatus.VS = Initial
    guest.push(enc_addi(1, 0, 0x200));
    guest.push(enc_csrrs(0, machine::MSTATUS, 1));
    // x11 = BASE + 0x2000 (data scratch base, well past code & .tohost @ BASE + 0x1000)
    guest.push(enc_auipc(11, 2)); // PC=8 -> x11 = BASE + 0x2008
    guest.push(enc_addi(11, 11, -8)); // x11 = BASE + 0x2000
                                      // Seed 4 source words at [x11 + 0..16]: [101, 202, 303, 404]
    for (i, val) in [101i32, 202, 303, 404].iter().enumerate() {
        guest.push(enc_addi(2, 0, *val));
        guest.push(enc_sw(2, 11, (i as i32) * 4));
    }
    // Seed 4 16-bit byte-offsets at [x11 + 0x40..0x48]: [12, 8, 4, 0] (reverse order)
    for (i, off) in [12i32, 8, 4, 0].iter().enumerate() {
        guest.push(enc_addi(2, 0, *off));
        guest.push(enc_sh(2, 11, 0x40 + (i as i32) * 2));
    }
    // vsetvli x0, x10(=4), e32, m1
    guest.push(enc_addi(10, 0, 4));
    guest.push(enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)));
    // 1) Unit-stride: vle32 v4, (x11) -> vse32 v4, (x11 + 0x100)
    guest.push(enc_vle(4, 11, WIDTH_32, true));
    guest.push(enc_addi(12, 11, 0x100));
    guest.push(enc_vse(4, 12, WIDTH_32, true));
    // 2) Strided (stride = 8): vsse32 v4, (x11 + 0x200), x13(=8) -> verify stride-8 layout
    //    directly in RAM ([0x200, 0x208, 0x210, 0x218] == [101, 202, 303, 404] and gaps == 0)
    //    -> vlse32 v5, (x11 + 0x200), x13(=8) -> vse32 v5, (x11 + 0x280)
    guest.push(enc_addi(12, 11, 0x200));
    guest.push(enc_addi(13, 0, 8));
    guest.push(enc_vsse(4, 12, 13, WIDTH_32, true));
    for (i, expected) in [101i32, 202, 303, 404].iter().enumerate() {
        guest.push(enc_lw(3, 11, 0x200 + (i as i32) * 8));
        guest.push(enc_addi(4, 0, *expected));
        bne_fixups.push(guest.len());
        guest.push(0);
    }
    guest.push(enc_addi(4, 0, 0));
    for i in 0..3i32 {
        guest.push(enc_lw(3, 11, 0x204 + i * 8));
        bne_fixups.push(guest.len());
        guest.push(0); // bne x3, x4(=0), fail
    }
    guest.push(enc_vlse(5, 12, 13, WIDTH_32, true));
    guest.push(enc_addi(12, 11, 0x280));
    guest.push(enc_vse(5, 12, WIDTH_32, true));
    // 3) Indexed (16-bit indices in v2): vle16 v2, (x11 + 0x40); vluxei16 v6, (x11), v2;
    //    dump gathered v6 contiguously at 0x2C0 to verify [404, 303, 202, 101] independently
    //    before scattering v6 via vsoxei16 to 0x300 (restoring [101, 202, 303, 404]!).
    guest.push(enc_addi(12, 11, 0x40));
    guest.push(enc_vle(2, 12, WIDTH_16, true));
    guest.push(enc_vluxei(6, 11, 2, WIDTH_16, true));
    guest.push(enc_addi(12, 11, 0x2C0));
    guest.push(enc_vse(6, 12, WIDTH_32, true));
    for (i, expected) in [404i32, 303, 202, 101].iter().enumerate() {
        guest.push(enc_lw(3, 11, 0x2C0 + (i as i32) * 4));
        guest.push(enc_addi(4, 0, *expected));
        bne_fixups.push(guest.len());
        guest.push(0);
    }
    guest.push(enc_addi(12, 11, 0x300));
    guest.push(enc_vsoxei(6, 12, 2, WIDTH_16, true));
    // Verify all 4 words in each of the 3 output buffers (0x100, 0x280, 0x300)
    for buf_off in [0x100i32, 0x280, 0x300] {
        for (i, expected) in [101i32, 202, 303, 404].iter().enumerate() {
            guest.push(enc_lw(3, 11, buf_off + (i as i32) * 4));
            guest.push(enc_addi(4, 0, *expected));
            bne_fixups.push(guest.len());
            guest.push(0); // placeholder for bne x3, x4, fail
        }
    }
    // Pass path: write 1 to .tohost @ BASE + 0x1000 (x11 - 0x1000)
    guest.push(enc_addi(14, 11, -2048));
    guest.push(enc_addi(14, 14, -2048));
    guest.push(enc_addi(15, 0, 1));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));
    // Fail path: write 3 to .tohost (exit_code = 1)
    let fail_idx = guest.len();
    guest.push(enc_addi(14, 11, -2048));
    guest.push(enc_addi(14, 14, -2048));
    guest.push(enc_addi(15, 0, 3));
    guest.push(enc_sd(15, 14, 0));
    guest.push(enc_jal(0, 0));
    for idx in bne_fixups {
        let disp = ((fail_idx as i32) - (idx as i32)) * 4;
        guest[idx] = enc_bne(3, 4, disp);
    }

    let elf_bytes = common::public_elf::elf_with_signature(
        &guest,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x4000,
    );
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23Scalar;
    cfg.extensions = vec![rvv_extension_128()];
    let res =
        load_and_run_image_with_config_and_rx(image, cfg, Some(500), None, None, false, None, None)
            .unwrap();
    assert!(!res.timed_out && res.error.is_none());
    assert_eq!(
        res.exit_code, 0,
        "public ELF guest must pass unit-stride, strided, and indexed data verification"
    );
}

#[test]
fn legality_negative_tests_and_mmio_tohost_exclusion_preserve_vstart() {
    let probe_illegal = |vtype_val: u64, vl_val: u64, instr: u32| {
        let code = if (vtype_val & VTYPE_VILL) == 0 {
            vec![enc_vsetvli(0, 10, vtype_val as u32), instr]
        } else {
            vec![instr]
        };
        let (mut c, _) = setup_core(
            &code,
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            128,
            0x4000,
        );
        c.state_mut().regs[10] = vl_val;
        c.state_mut().regs[11] = RAM_BASE + 0x1000;
        if (vtype_val & VTYPE_VILL) == 0 {
            step_until_pc(&mut c, RAM_BASE + 4, false);
        }
        write_vstart(&mut c, 3);
        let t = c.step_transition(true);
        let StepOutcome::TrapEntered(trap) = t.outcome else {
            panic!(
                "expected IllegalInstruction for {instr:#010x}, got {:?}",
                t.outcome
            );
        };
        assert_eq!(
            trap.cause,
            Trap::Exception(ExceptionCause::IllegalInstruction)
        );
        assert_eq!(trap.mtval, u64::from(instr));
        assert_eq!(read_vstart(&c), 3, "illegal trap must preserve vstart");
        if let Some(Observation::Trap(rec)) = &t.observation {
            assert!(
                rec.effects.memory.iter().all(|m| m.implicit),
                "illegal trap for {instr:#010x} must issue zero explicit data accesses"
            );
        }
    };

    let vtype_sew32_lmul1 = u64::from(vtype_bits(false, false, 2, 0));
    let vtype_sew32_lmul2 = u64::from(vtype_bits(false, false, 2, 1));
    let vtype_sew64_lmul_half = u64::from(vtype_bits(false, false, 3, 7));
    let vtype_sew8_lmul4 = u64::from(vtype_bits(false, false, 0, 2));

    probe_illegal(VTYPE_VILL, 0, enc_vle(2, 11, WIDTH_32, true));
    probe_illegal(VTYPE_VILL, 0, enc_vleff(2, 11, WIDTH_32, true));
    probe_illegal(VTYPE_VILL, 0, enc_vlse(2, 11, 12, WIDTH_32, true));
    probe_illegal(VTYPE_VILL, 0, enc_vluxei(2, 11, 4, WIDTH_32, true));
    probe_illegal(VTYPE_VILL, 0, enc_vlm(2, 11));

    probe_illegal(vtype_sew64_lmul_half, 1, enc_vle(2, 11, WIDTH_8, true));
    probe_illegal(vtype_sew8_lmul4, 4, enc_vle(4, 11, WIDTH_64, true));

    probe_illegal(vtype_sew32_lmul2, 4, enc_vle(3, 11, WIDTH_32, true));
    probe_illegal(vtype_sew32_lmul2, 4, enc_vse(5, 11, WIDTH_32, true));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vluxei(2, 11, 5, WIDTH_64, true));
    probe_illegal(VTYPE_VILL, 0, enc_vlr(4, 2, 11, WIDTH_32));
    probe_illegal(VTYPE_VILL, 0, enc_vsr(4, 6, 11));

    probe_illegal(vtype_sew32_lmul2, 4, enc_vlseg(5, 8, 11, WIDTH_32, true));
    probe_illegal(vtype_sew32_lmul2, 4, enc_vlseg(2, 30, 11, WIDTH_32, true));

    // Masked loads cannot overwrite `v0` even at single-register LMUL=1, and masked stores /
    // indexed ops cannot read `v0` as both 1-bit mask and store data / index (RVV 1.0 §§5.2–5.3).
    probe_illegal(vtype_sew32_lmul1, 4, enc_vle(0, 11, WIDTH_8, false));
    probe_illegal(vtype_sew32_lmul2, 4, enc_vle(0, 11, WIDTH_32, false));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vlseg(2, 0, 11, WIDTH_32, false));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vse(0, 11, WIDTH_8, false));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vluxei(4, 11, 0, WIDTH_8, false));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vsuxei(4, 11, 0, WIDTH_8, false));
    // Indexed stores cannot read overlapping source groups (`vs3` and `vs2`) at different EEWs.
    probe_illegal(vtype_sew32_lmul1, 4, enc_vsuxei(4, 11, 4, WIDTH_16, true));
    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vec_mem(1, 0, 0b01, true, 5, 11, WIDTH_16, 4, 0x27),
    );

    // Equal-EEW indexed store source overlap (`vsuxei32.v v4, (x11), v4` at SEW=32, LMUL=1)
    // remains legal and writes RAM.
    {
        let code = vec![
            enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
            enc_vle(4, 11, WIDTH_32, true),
            enc_vsuxei(4, 12, 4, WIDTH_32, true),
        ];
        let (mut c, ram) = setup_core(
            &code,
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            128,
            0x4000,
        );
        {
            let mut m = ram.lock().unwrap();
            for i in 0..4u32 {
                // Element values = byte offsets [0, 4, 8, 12]
                m.write_word(0x1000 + u64::from(i) * 4, i * 4).unwrap();
            }
        }
        c.state_mut().regs[10] = 4;
        c.state_mut().regs[11] = RAM_BASE + 0x1000;
        c.state_mut().regs[12] = RAM_BASE + 0x2000;
        step_until_pc(&mut c, RAM_BASE + 12, false);
        let m = ram.lock().unwrap();
        for i in 0..4u32 {
            assert_eq!(m.read_word(0x2000 + u64::from(i) * 4).unwrap(), i * 4);
        }
    }

    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vluxseg(2, 4, 11, 5, WIDTH_32, true),
    );
    probe_illegal(vtype_sew32_lmul1, 4, enc_vluxei(5, 11, 4, WIDTH_64, true));
    probe_illegal(vtype_sew32_lmul1, 4, enc_vluxei(4, 11, 4, WIDTH_16, true));
    probe_illegal(vtype_sew32_lmul2, 4, enc_vluxei(4, 11, 4, WIDTH_16, true));

    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vec_mem(0, 1, 0, true, 0, 11, WIDTH_32, 2, 0x07),
    );
    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vec_mem(0, 0, 0, true, 0, 11, 0b100, 2, 0x07),
    );
    probe_illegal(
        VTYPE_VILL,
        0,
        enc_vec_mem(1, 0, 0, true, 0b01000, 11, WIDTH_32, 2, 0x27),
    );
    probe_illegal(
        VTYPE_VILL,
        0,
        enc_vec_mem(2, 0, 0, true, 0b01000, 11, WIDTH_8, 4, 0x07),
    );
    probe_illegal(
        VTYPE_VILL,
        0,
        enc_vec_mem(0, 0, 0, false, 0b01000, 11, WIDTH_8, 4, 0x07),
    );
    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vec_mem(0, 0, 0, true, 0b10000, 11, WIDTH_32, 2, 0x27),
    );
    probe_illegal(
        vtype_sew32_lmul1,
        4,
        enc_vec_mem(0, 0, 0, false, 0b01011, 11, WIDTH_8, 2, 0x07),
    );

    let excl_words = [
        enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
        enc_vse(4, 11, WIDTH_32, true),
        enc_vle(4, 12, WIDTH_32, true),
    ];
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    {
        let mut m = ram.lock().unwrap();
        for (i, &w) in excl_words.iter().enumerate() {
            m.write_word((i * 4) as u64, w).unwrap();
        }
    }
    let reads = Arc::new(AtomicU64::new(0));
    let writes = Arc::new(AtomicU64::new(0));
    let fetch_port = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), 0, 0x4000),
    )));
    let data_port = Arc::new(Mutex::new(CountingDataAccess {
        inner: ValidatedPhysicalAccess::new(NativeRamBackend::new(ram.clone(), 0, 0x4000)),
        reads: reads.clone(),
        writes: writes.clone(),
    }));
    let mut core = RiscvCore::new_with_physical_ports(ram.clone(), ram, fetch_port, data_port);
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![rvv_extension_128()],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.set_ram_window(RAM_BASE, 0x4000);
    core.set_ram_tohost_window(Some(RAM_BASE + 0x1008));
    core.reset(RAM_BASE, RAM_BASE);
    set_mstatus_vs(&mut core, mstatus::VS_INITIAL);
    core.state_mut().regs[10] = 2;
    core.state_mut().regs[11] = RAM_BASE + 0x1008;
    core.state_mut().regs[12] = SYSTEM_BUS_UART_BASE;

    step_until_pc(&mut core, RAM_BASE + 4, false);
    let t1 = core.step_transition(true);
    let StepOutcome::TrapEntered(trap1) = t1.outcome else {
        panic!("tohost store must trap");
    };
    assert_eq!(
        trap1.cause,
        Trap::Exception(ExceptionCause::StoreAccessFault)
    );
    assert_eq!(trap1.mtval, RAM_BASE + 0x1008);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().pc = RAM_BASE + 8;
    let t2 = core.step_transition(true);
    let StepOutcome::TrapEntered(trap2) = t2.outcome else {
        panic!("MMIO load must trap");
    };
    assert_eq!(
        trap2.cause,
        Trap::Exception(ExceptionCause::LoadAccessFault)
    );
    assert_eq!(trap2.mtval, SYSTEM_BUS_UART_BASE);
    assert_eq!(reads.load(Ordering::Relaxed), 0);
}
