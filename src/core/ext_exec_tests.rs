//! White-box component tests for W2-3: precise TLB & `FastBlockCache`
//! invalidation for extension RAM stores, and conservative full-flush safety
//! on rollback, `UnknownCompletion`, `SimulatorFailure`, and range overflow.

use super::super::fast::FastRamSlice;
use super::super::trap::ExceptionCause;
use super::super::{PrivilegeMode, RiscvCore, SimulatorFailureKind, StepOutcome};
use crate::csr::{machine, mstatus, supervisor, SATP_MODE_SV39};
use crate::ext::{
    rvv_extension_128, CompositionRoute, ContextStatusClass, EncodingClaim, ExecutionAtomicity,
    ExtensionClass, ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
    ExtensionId, ExtensionInstruction, ExtensionState, ExtensionStoreChunk, IsaExtension,
    TransactionBudget,
};
use crate::isa::IsaProfile;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::flags;
use crate::physical::{
    AtomicBackend, AtomicBackendResult, AtomicRequest, NativeRamBackend, PhysicalAccessKind,
    PhysicalBackend, PhysicalBackendError, PhysicalBackendResult, PhysicalRequest,
    PhysicalTargetRejectionReason, PhysicalWidth, ValidatedPhysicalAccess,
};
use std::any::Any;
use std::sync::{Arc, Mutex};

const PAGE: u64 = 0x1000;
const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x10_0000; // 1 MiB

const ROOT_PPN: u64 = 0x80000;
const MID_PPN: u64 = 0x80001;
const LEAF_PPN: u64 = 0x80002;

const PROG_PA: u64 = 0x8001_0000;
const PROG2_PA: u64 = 0x8001_1000;
const DATA_PA: u64 = 0x8001_2000;
const DATA2_PA: u64 = 0x8001_3000;
const MTVEC_PA: u64 = 0x8001_4000;

const PROG_VA: u64 = 0x1000;
const PROG2_VA: u64 = 0x2000;
const DATA_VA: u64 = 0x3000;
const DATA2_VA: u64 = 0x4000;
const LEAF_PT_VA: u64 = 0x5000;

const WIDTH_32: u32 = 0b110;
const WIDTH_64: u32 = 0b111;
const WIDTH_8: u32 = 0b000;

const fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

const fn enc_j(imm: i32, rd: u32) -> u32 {
    let u = imm as u32;
    let bit20 = (u >> 20) & 1;
    let bits10_1 = (u >> 1) & 0x3FF;
    let bit11 = (u >> 11) & 1;
    let bits19_12 = (u >> 12) & 0xFF;
    (bit20 << 31) | (bits10_1 << 21) | (bit11 << 20) | (bits19_12 << 12) | (rd << 7) | 0x6F
}

const fn enc_ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    enc_i(imm, rs1 as u32, 3, rd as u32, 0x03)
}

const fn enc_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x13)
}

const fn vtype_bits(vma: bool, vta: bool, vsew: u32, vlmul: u32) -> u32 {
    ((vma as u32) << 7) | ((vta as u32) << 6) | ((vsew & 0x7) << 3) | (vlmul & 0x7)
}

const fn enc_vsetvli(rd: u32, rs1: u32, vtypei: u32) -> u32 {
    ((vtypei & 0x7FF) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x57
}

const fn enc_vmv_vx(vd: u32, rs1: u32) -> u32 {
    (0b010111 << 26) | (1 << 25) | (rs1 << 15) | (0b100 << 12) | (vd << 7) | 0x57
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

const fn enc_vse(vs3: u32, rs1: u32, width: u32, vm: bool) -> u32 {
    enc_vec_mem(0, 0, 0b00, vm, 0b00000, rs1, width, vs3, 0x27)
}

const fn enc_vsr(n: u32, vs3: u32, rs1: u32) -> u32 {
    enc_vec_mem(n - 1, 0, 0b00, true, 0b01000, rs1, WIDTH_8, vs3, 0x27)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteFaultMode {
    None,
    RejectAtOffset(u64),
    UnknownAtOffset(u64),
    BackendFailAtOffset(u64),
}

struct FaultInjectBackend {
    inner: NativeRamBackend,
    mode: Arc<Mutex<WriteFaultMode>>,
}

impl PhysicalBackend for FaultInjectBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let desc = request.descriptor();
        if desc.category == PhysicalAccessKind::DataWrite {
            match *self.mode.lock().unwrap() {
                WriteFaultMode::None => {}
                WriteFaultMode::RejectAtOffset(pa) if desc.paddr == pa => {
                    return Err(PhysicalBackendError::target(
                        PhysicalTargetRejectionReason::PermissionDenied,
                        "injected write rejection",
                    ));
                }
                WriteFaultMode::UnknownAtOffset(pa) if desc.paddr == pa => {
                    return Err(PhysicalBackendError::unknown("injected unknown completion"));
                }
                WriteFaultMode::BackendFailAtOffset(pa) if desc.paddr == pa => {
                    return Err(PhysicalBackendError::host("injected backend failure"));
                }
                _ => {}
            }
        }
        self.inner.transact(request)
    }
}

impl AtomicBackend for FaultInjectBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.inner.transact_atomic(request)
    }
}

struct ExtHarness {
    core: RiscvCore,
    ram: Arc<Mutex<SimpleMemory>>,
    fault_mode: Arc<Mutex<WriteFaultMode>>,
}

impl ExtHarness {
    fn new(extra_exts: Vec<Arc<dyn IsaExtension>>) -> Self {
        Self::new_with_route(extra_exts, CompositionRoute::Bounded)
    }

    fn new_with_route(extra_exts: Vec<Arc<dyn IsaExtension>>, route: CompositionRoute) -> Self {
        let ram = Arc::new(Mutex::new(SimpleMemory::new(RAM_SIZE)));
        let fault_mode = Arc::new(Mutex::new(WriteFaultMode::None));
        let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
        let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            NativeRamBackend::new(ram.clone(), BASE, RAM_SIZE),
        )));
        let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
            FaultInjectBackend {
                inner: NativeRamBackend::new(ram.clone(), BASE, RAM_SIZE),
                mode: fault_mode.clone(),
            },
        )));
        let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
        core.reset(0, 0);
        core.set_ram_window(BASE, RAM_SIZE);
        let gen = ram.lock().unwrap().write_generation_counter();
        core.enable_native_ram_tlb(gen, BASE, RAM_SIZE);
        core.attach_native_ram_handle(ram.clone());
        let mut exts = vec![rvv_extension_128()];
        exts.extend(extra_exts);
        core.compose_isa(IsaProfile::Rv64imafdc, exts, route)
            .unwrap();
        core.state_mut()
            .csr
            .write(machine::MTVEC, MTVEC_PA)
            .unwrap();
        let ms = core.state().csr.mstatus() | mstatus::VS_INITIAL;
        core.state_mut().csr.write(machine::MSTATUS, ms).unwrap();
        Self {
            core,
            ram,
            fault_mode,
        }
    }

    fn write_u64(&self, guest_pa: u64, value: u64) {
        self.ram
            .lock()
            .unwrap()
            .write_dword(guest_pa - BASE, value)
            .unwrap();
    }

    fn read_u64(&self, guest_pa: u64) -> u64 {
        self.ram
            .lock()
            .unwrap()
            .read_dword(guest_pa - BASE)
            .unwrap()
    }

    fn read_u32(&self, guest_pa: u64) -> u32 {
        self.ram.lock().unwrap().read_word(guest_pa - BASE).unwrap()
    }

    fn store_code(&self, guest_pa: u64, words: &[u32]) {
        let mut ram = self.ram.lock().unwrap();
        let base = guest_pa - BASE;
        for (i, &w) in words.iter().enumerate() {
            ram.write_word(base + (i as u64) * 4, w).unwrap();
        }
    }

    fn install_4k(&self, va: u64, pa: u64, perm: u64) -> u64 {
        let vpn = [(va >> 12) & 0x1ff, (va >> 21) & 0x1ff, (va >> 30) & 0x1ff];
        self.write_u64(ROOT_PPN * PAGE + vpn[2] * 8, (MID_PPN << 10) | flags::V);
        self.write_u64(MID_PPN * PAGE + vpn[1] * 8, (LEAF_PPN << 10) | flags::V);
        let leaf_addr = LEAF_PPN * PAGE + vpn[0] * 8;
        self.write_u64(leaf_addr, ((pa >> 12) << 10) | perm | flags::V);
        leaf_addr
    }

    fn enter_sv39(&mut self, mode: PrivilegeMode, pc: u64) {
        self.core
            .state_mut()
            .csr
            .set_privilege(PrivilegeMode::Machine);
        self.core
            .state_mut()
            .csr
            .write(supervisor::SATP, (SATP_MODE_SV39 << 60) | ROOT_PPN)
            .unwrap();
        self.core.state_mut().privilege = mode;
        self.core.state_mut().csr.set_privilege(mode);
        self.core.state_mut().pc = pc;
    }

    fn step_to_pc_via_fast(&mut self, target_pc: u64) {
        let mut steps = 0usize;
        while self.core.state().pc != target_pc {
            assert!(
                steps < 64,
                "step_to_pc_via_fast exceeded budget (pc={:#x}, target={target_pc:#x})",
                self.core.state().pc
            );
            let executed = self.run_fast_batch(16);
            if executed > 0 {
                steps += executed as usize;
                continue;
            }
            let outcome = self.core.step_outcome();
            assert!(
                matches!(outcome, StepOutcome::InstructionRetired(_)),
                "unexpected outcome before target_pc {target_pc:#x}: {outcome:?}"
            );
            steps += 1;
        }
    }

    fn run_fast_batch(&mut self, limit: u64) -> u64 {
        let ram_arc = self.ram.clone();
        let ram = ram_arc.lock().unwrap();
        let (outcome, pre_gen) = ram.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = self.core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                limit,
                |off, len| rec.record(off, len),
            );
            ((out, write_gen), out.wrote_ram)
        });
        drop(ram);
        if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
            self.core
                .tlb_advance_ram_write_gen(pre_gen, pre_gen.wrapping_add(1));
        }
        outcome.executed
    }
}

#[test]
fn ext_rvv_data_store_and_vs8r_preserve_tlb_and_fast_cache() {
    let mut h = ExtHarness::new(Vec::new());
    let rw_ad = flags::R | flags::W | flags::A | flags::D;
    let rwx_ad = flags::R | flags::W | flags::X | flags::A | flags::D;
    h.install_4k(PROG_VA, PROG_PA, rwx_ad);
    h.install_4k(PROG2_VA, PROG2_PA, rwx_ad);
    h.install_4k(DATA_VA, DATA_PA, rw_ad);
    h.install_4k(DATA2_VA, DATA2_PA, rw_ad);

    // PROG_VA:
    //   0x00: addi x0, x0, 0          (warms PROG_VA TLB on first miss)
    //   0x04: addi x10, x0, 2         (cached in FastBlockCache at PROG_PA + 4)
    //   0x08: addi x11, x0, 0x55
    //   0x0c: ld x12, 0(x13)          (x13 = DATA2_VA -> warms DATA2_VA TLB)
    //   0x10: jal x0, (PROG2_VA - (PROG_VA + 0x10))
    let jump_off = (PROG2_VA as i32) - ((PROG_VA + 0x10) as i32);
    h.store_code(
        PROG_PA,
        &[
            enc_addi(0, 0, 0),
            enc_addi(10, 0, 1),
            enc_addi(11, 0, 0x55),
            enc_ld(12, 13, 0),
            enc_j(jump_off, 0),
        ],
    );

    // PROG2_VA:
    //   0x00: addi x0, x0, 0          (warms PROG2_VA TLB on first miss)
    //   0x04: addi x14, x0, 7         (cached in FastBlockCache at PROG2_PA + 4)
    //   0x08: vsetvli x0, x10, e64, m1
    //   0x0c: vmv.v.x v8, x11
    //   0x10: vse64.v v8, (x15)       (x15 = DATA_VA -> single-turn vector store)
    //   0x14: vs8r.v v8, (x15)        (x15 = DATA_VA -> multi-turn InstructionInProgress)
    //   0x18: addi x14, x14, 1        (resumes fast batch after vs8r.v)
    h.store_code(
        PROG2_PA,
        &[
            enc_addi(0, 0, 0),
            enc_addi(14, 0, 7),
            enc_vsetvli(0, 10, vtype_bits(false, false, 3, 0)),
            enc_vmv_vx(8, 11),
            enc_vse(8, 15, WIDTH_64, true),
            enc_vsr(8, 8, 15),
            enc_addi(14, 14, 1),
        ],
    );
    h.write_u64(DATA2_PA, 0xDEAD_BEEF_CAFE_BABEu64);

    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().regs[13] = DATA2_VA;
    h.core.state_mut().regs[15] = DATA_VA;

    // Warm FastBlockCache on PROG_PA+4 & PROG2_PA+4 and SoftwareTlb on PROG_VA, DATA2_VA, PROG2_VA.
    h.step_to_pc_via_fast(PROG2_VA + 0x10);
    assert!(h.core.fast_cache_has_block(PROG_PA + 4));
    assert!(h.core.fast_cache_has_block(PROG2_PA + 4));

    let tlb_before = h.core.software_tlb_stats().unwrap();

    // Execute vse64.v (data RAM store).
    let vse_outcome = h.core.step_outcome();
    assert!(
        matches!(vse_outcome, StepOutcome::InstructionRetired(_)),
        "expected vse64.v InstructionRetired, got {vse_outcome:?}"
    );
    assert_eq!(h.read_u64(DATA_PA), 0x55);
    assert_eq!(
        h.core.software_tlb_stats().unwrap().invalidations,
        tlb_before.invalidations,
        "vse64.v data store must not flush SoftwareTlb"
    );
    assert!(
        h.core.fast_cache_has_block(PROG_PA + 4) && h.core.fast_cache_has_block(PROG2_PA + 4),
        "vse64.v data store must not flush FastBlockCache"
    );

    // Execute multi-turn vs8r.v (128 bytes across multiple InstructionInProgress turns).
    let tlb_before_vs8r = h.core.software_tlb_stats().unwrap();
    let mut in_progress_turns = 0usize;
    loop {
        match h.core.step_outcome() {
            StepOutcome::InstructionInProgress(_) => {
                in_progress_turns += 1;
                let stats = h.core.software_tlb_stats().unwrap();
                assert_eq!(
                    stats.invalidations, tlb_before.invalidations,
                    "InstructionInProgress turn {in_progress_turns} must not flush SoftwareTlb"
                );
                assert_eq!(
                    stats.misses, tlb_before_vs8r.misses,
                    "InstructionInProgress turn {in_progress_turns} must not miss in SoftwareTlb"
                );
                assert!(
                    h.core.fast_cache_has_block(PROG_PA + 4)
                        && h.core.fast_cache_has_block(PROG2_PA + 4),
                    "InstructionInProgress turn {in_progress_turns} must not flush FastBlockCache"
                );
            }
            StepOutcome::InstructionRetired(_) => break,
            other => panic!("unexpected outcome during vs8r.v: {other:?}"),
        }
    }
    assert!(
        in_progress_turns > 0,
        "vs8r.v under Bounded route must span multiple InstructionInProgress turns"
    );
    assert_eq!(h.read_u64(DATA_PA), 0x55);
    let tlb_after_vs8r = h.core.software_tlb_stats().unwrap();
    assert_eq!(
        tlb_after_vs8r.invalidations, tlb_before.invalidations,
        "retired vs8r.v data store must not flush SoftwareTlb"
    );
    assert_eq!(
        tlb_after_vs8r.misses, tlb_before_vs8r.misses,
        "retired vs8r.v must not suffer mid-turn TLB misses"
    );
    assert!(
        tlb_after_vs8r.hits > tlb_before_vs8r.hits,
        "vs8r.v must hit in SoftwareTlb across elements and turns"
    );
    assert!(
        h.core.fast_cache_has_block(PROG_PA + 4) && h.core.fast_cache_has_block(PROG2_PA + 4),
        "retired vs8r.v data store must not flush FastBlockCache"
    );

    // Resuming fast batch sees synced ram_write_gen without flushing TLB or blocks.
    let executed2 = h.run_fast_batch(1);
    assert_eq!(executed2, 1);
    assert_eq!(h.core.state().regs[14], 8);
    assert_eq!(
        h.core.software_tlb_stats().unwrap().invalidations,
        tlb_before.invalidations
    );
}

#[test]
fn ext_rvv_smc_invalidates_overwritten_code_page_and_preserves_other_blocks_and_tlb() {
    let mut h = ExtHarness::new(Vec::new());
    let rwx_ad = flags::R | flags::W | flags::X | flags::A | flags::D;
    h.install_4k(PROG_VA, PROG_PA, rwx_ad);
    h.install_4k(PROG2_VA, PROG2_PA, rwx_ad);

    // PROG_VA (page 0):
    //   0x00: addi x0, x0, 0          (warms PROG_VA TLB)
    //   0x04: jal x0, PROG2_VA        (cached at PROG_PA + 4)
    //   0x08: vsetvli x0, x10, e32, m1
    //   0x0c: vmv.v.x v1, x12         (x12 = patched `addi x11, x0, 99`)
    //   0x10: vse32.v v1, (x13)       (x13 = PROG2_VA + 4 -> SMC on PROG2_PA!)
    //   0x14: jal x0, PROG2_VA + 4    (jump back to patched block in fast batch)
    let jump_to_prog2 = (PROG2_VA as i32) - ((PROG_VA + 0x04) as i32);
    let jump_back_to_prog2 = ((PROG2_VA + 0x04) as i32) - ((PROG_VA + 0x14) as i32);
    h.store_code(
        PROG_PA,
        &[
            enc_addi(0, 0, 0),
            enc_j(jump_to_prog2, 0),
            enc_vsetvli(0, 10, vtype_bits(false, false, 2, 0)),
            enc_vmv_vx(1, 12),
            enc_vse(1, 13, WIDTH_32, true),
            enc_j(jump_back_to_prog2, 0),
        ],
    );

    // PROG2_VA (page 1):
    //   0x00: addi x0, x0, 0          (warms PROG2_VA TLB)
    //   0x04: addi x11, x0, 11        (cached at PROG2_PA + 4; patched to 99 via vse32.v)
    //   0x08: jal x0, PROG_VA + 0x08
    let jump_to_smc_seq = ((PROG_VA + 0x08) as i32) - ((PROG2_VA + 0x08) as i32);
    h.store_code(
        PROG2_PA,
        &[
            enc_addi(0, 0, 0),
            enc_addi(11, 0, 11),
            enc_j(jump_to_smc_seq, 0),
        ],
    );

    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().regs[10] = 1;
    h.core.state_mut().regs[12] = enc_addi(11, 0, 99) as u64;
    h.core.state_mut().regs[13] = PROG2_VA + 4;

    // Warm FastBlockCache for PROG_PA+4 and PROG2_PA+4, plus SoftwareTlb, stopping at vse32.v.
    h.step_to_pc_via_fast(PROG_VA + 0x10);
    assert_eq!(h.core.state().regs[11], 11);
    assert!(h.core.fast_cache_has_block(PROG_PA + 4));
    assert!(h.core.fast_cache_has_block(PROG2_PA + 4));

    let tlb_before = h.core.software_tlb_stats().unwrap();

    // Execute vse32.v (writes new instruction to PROG2_PA + 4).
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.read_u32(PROG2_PA + 4), enc_addi(11, 0, 99));

    // Only PROG2_PA was invalidated; PROG_PA and SoftwareTlb remain intact!
    assert!(
        !h.core.fast_cache_has_block(PROG2_PA + 4),
        "SMC via vse32.v must invalidate overwritten code page"
    );
    assert!(
        h.core.fast_cache_has_block(PROG_PA + 4),
        "unrelated cached block on PROG_PA must stay valid"
    );
    assert_eq!(
        h.core.software_tlb_stats().unwrap().invalidations,
        tlb_before.invalidations,
        "SMC to non-PT code page must not flush SoftwareTlb"
    );

    // Fast batch re-executes PROG2_VA + 4 and observes patched instruction (x11 == 99).
    let executed2 = h.run_fast_batch(2);
    assert_eq!(executed2, 2); // jal(PROG+0x14) + addi(PROG2+4)
    assert_eq!(h.core.state().regs[11], 99);
}

#[test]
fn ext_rvv_pte_write_invalidates_tlb_while_data_store_preserves_tlb() {
    let mut h = ExtHarness::new(Vec::new());
    let rw_ad = flags::R | flags::W | flags::A | flags::D;
    let rwx_ad = flags::R | flags::W | flags::X | flags::A | flags::D;
    h.install_4k(PROG_VA, PROG_PA, rwx_ad);
    let data_pte_pa = h.install_4k(DATA_VA, DATA_PA, rw_ad);
    h.install_4k(DATA2_VA, DATA2_PA, rw_ad);
    h.install_4k(LEAF_PT_VA, LEAF_PPN * PAGE, rw_ad);

    h.write_u64(DATA_PA, 0x1111_2222_3333_4444);
    h.write_u64(DATA2_PA, 0xAAAA_BBBB_CCCC_DDDD);

    // PROG_VA:
    //   0x00: ld x5, 0(x10)           (warms PROG_VA & DATA_VA TLB)
    //   0x04: ld x6, 0(x11)           (warms DATA2_VA TLB)
    //   0x08: addi x5, x5, 0          (cached at PROG_PA + 8 in FastBlockCache!)
    //   0x0c: vsetvli x0, x12, e64, m1
    //   0x10: vmv.v.x v1, x13         (x13 = 0x5555)
    //   0x14: vse64.v v1, (x11)       (non-PT write to DATA2_VA -> TLB preserved)
    //   0x18: vmv.v.x v2, x14         (x14 = new PTE mapping DATA_VA -> DATA2_PA)
    //   0x1c: vse64.v v2, (x15)       (PT write to LEAF_PT_VA + pte_off -> TLB invalidated!)
    //   0x20: ld x7, 0(x10)           (re-read DATA_VA without SFENCE.VMA -> sees DATA2_PA!)
    h.store_code(
        PROG_PA,
        &[
            enc_ld(5, 10, 0),
            enc_ld(6, 11, 0),
            enc_addi(5, 5, 0),
            enc_vsetvli(0, 12, vtype_bits(false, false, 3, 0)),
            enc_vmv_vx(1, 13),
            enc_vse(1, 11, WIDTH_64, true),
            enc_vmv_vx(2, 14),
            enc_vse(2, 15, WIDTH_64, true),
            enc_ld(7, 10, 0),
        ],
    );

    let new_pte = ((DATA2_PA >> 12) << 10) | rw_ad | flags::V;
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().regs[10] = DATA_VA;
    h.core.state_mut().regs[11] = DATA2_VA;
    h.core.state_mut().regs[12] = 1;
    h.core.state_mut().regs[13] = 0x5555;
    h.core.state_mut().regs[14] = new_pte;
    h.core.state_mut().regs[15] = LEAF_PT_VA + (data_pte_pa & 0xFFF);

    // Warm SoftwareTlb + FastBlockCache at PROG_PA + 8, stopping at vse64.v (0x14).
    h.step_to_pc_via_fast(PROG_VA + 0x14);
    assert_eq!(h.core.state().regs[5], 0x1111_2222_3333_4444);
    assert_eq!(h.core.state().regs[6], 0xAAAA_BBBB_CCCC_DDDD);
    assert!(h.core.fast_cache_has_block(PROG_PA + 8));

    let tlb_before = h.core.software_tlb_stats().unwrap();

    // vse64.v (to non-PT DATA2_VA)
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.read_u64(DATA2_PA), 0x5555);
    assert_eq!(
        h.core.software_tlb_stats().unwrap().invalidations,
        tlb_before.invalidations,
        "non-PT RVV data store must preserve SoftwareTlb"
    );
    assert!(h.core.fast_cache_has_block(PROG_PA + 8));

    // vmv.v.x + vse64.v (modifying leaf PTE in RAM)
    h.step_to_pc_via_fast(PROG_VA + 0x1c);
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(
        h.core.software_tlb_stats().unwrap().invalidations,
        tlb_before.invalidations + 1,
        "PTE write via RVV store must invalidate SoftwareTlb"
    );
    assert!(
        h.core.fast_cache_has_block(PROG_PA + 8),
        "non-code PTE write must preserve FastBlockCache"
    );

    // Re-read DATA_VA without SFENCE.VMA -> must observe new mapping DATA2_PA (0x5555).
    assert!(matches!(
        h.core.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert_eq!(h.core.state().regs[7], 0x5555);
}

#[derive(Debug, Clone, Default)]
struct MockStoreState {
    vstart: u64,
}

impl ExtensionState for MockStoreState {
    fn clone_box(&self) -> Box<dyn ExtensionState> {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Custom test extension encoding ops in opcode `0x0B`:
/// - funct3 = 0: `store_multi_chunk` with 2 chunks (`[x10]`, `[x11]`), AtomicInstruction
/// - funct3 = 1: `store_multi_chunk` with 18 chunks (`[x10 + i*8]`), AtomicInstruction (tests >16 overflow)
/// - funct3 = 2: ElementResumable: element 0 commits `[x10]`, element 1 returns `ResumableTrap`
#[derive(Debug)]
struct TestFaultExt {
    desc: ExtensionDescriptor,
}

const ENC_MULTI_2: u32 = 0x0000_000B;
const ENC_MULTI_18: u32 = 0x0000_100B;
const ENC_RESUMABLE_TRAP: u32 = 0x0000_200B;

impl TestFaultExt {
    fn new() -> Self {
        Self {
            desc: ExtensionDescriptor {
                id: ExtensionId::new("test-w2-3-fault", "1.0"),
                class: ExtensionClass::Custom,
                encodings: vec![
                    EncodingClaim::new_32(0x0000_707F, ENC_MULTI_2),
                    EncodingClaim::new_32(0x0000_707F, ENC_MULTI_18),
                    EncodingClaim::new_32(0x0000_707F, ENC_RESUMABLE_TRAP)
                        .with_atomicity(ExecutionAtomicity::ElementResumable),
                ],
                csrs: Vec::new(),
                has_state: true,
                context_status: ContextStatusClass::UserCustomXs,
                program_buffer_eligible: false,
                budget: TransactionBudget {
                    max_data_translations: 64,
                    max_data_transactions: 128,
                },
            },
        }
    }
}

impl IsaExtension for TestFaultExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }

    fn init_state(&self) -> Box<dyn ExtensionState> {
        Box::new(MockStoreState::default())
    }

    fn execute(
        &self,
        instr: ExtensionInstruction,
        host: &mut dyn ExtensionHost,
    ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&0xCAFE_BABE_1234_5678u64.to_le_bytes());
        match instr.claim_index {
            0 => {
                let va0 = host.read_gpr(10);
                let va1 = host.read_gpr(11);
                host.store_multi_chunk(&[
                    ExtensionStoreChunk {
                        vaddr: va0,
                        width: PhysicalWidth::Doubleword,
                        bytes,
                    },
                    ExtensionStoreChunk {
                        vaddr: va1,
                        width: PhysicalWidth::Doubleword,
                        bytes,
                    },
                ])?;
                Ok(ExtensionExecOutcome::default())
            }
            1 => {
                let base_va = host.read_gpr(10);
                let chunks: Vec<ExtensionStoreChunk> = (0..18u64)
                    .map(|i| ExtensionStoreChunk {
                        vaddr: base_va + i * 8,
                        width: PhysicalWidth::Doubleword,
                        bytes: {
                            let mut b = [0u8; 8];
                            b.copy_from_slice(&(0x100 + i).to_le_bytes());
                            b
                        },
                    })
                    .collect();
                host.store_multi_chunk(&chunks)?;
                Ok(ExtensionExecOutcome::default())
            }
            2 => {
                let va0 = host.read_gpr(10);
                host.store_resumable_element(va0, &bytes)?;
                host.commit_resumable_element()?;
                if let Some(st) = host
                    .state_mut()
                    .as_any_mut()
                    .downcast_mut::<MockStoreState>()
                {
                    st.vstart = 1;
                }
                Err(ExtensionExecError::ResumableTrap {
                    cause: ExceptionCause::StorePageFault,
                    tval: Some(va0 + 8),
                    vs_dirty: true,
                })
            }
            _ => unreachable!(),
        }
    }
}

fn warm_caches(h: &mut ExtHarness, next_insn: u32) {
    let rw_ad = flags::R | flags::W | flags::A | flags::D;
    let rwx_ad = flags::R | flags::W | flags::X | flags::A | flags::D;
    h.install_4k(PROG_VA, PROG_PA, rwx_ad);
    h.install_4k(DATA_VA, DATA_PA, rw_ad);
    h.install_4k(DATA2_VA, DATA2_PA, rw_ad);
    h.write_u64(DATA_PA, 0x1111_2222_3333_4444);
    h.store_code(
        PROG_PA,
        &[
            enc_ld(5, 10, 0),
            enc_ld(6, 11, 0),
            enc_addi(7, 0, 1),
            next_insn,
        ],
    );
    h.enter_sv39(PrivilegeMode::Supervisor, PROG_VA);
    h.core.state_mut().regs[10] = DATA_VA;
    h.core.state_mut().regs[11] = DATA2_VA;
    h.step_to_pc_via_fast(PROG_VA + 12);
    assert!(h.core.fast_cache_has_block(PROG_PA + 8));
}

#[test]
fn ext_rollback_unknown_failure_and_overflow_force_conservative_full_flush() {
    // (a) Trap after partial write -> rollback + conservative full flush
    {
        let mut h = ExtHarness::new_with_route(
            vec![Arc::new(TestFaultExt::new())],
            CompositionRoute::UnboundedNative,
        );
        warm_caches(&mut h, ENC_MULTI_2);
        *h.fault_mode.lock().unwrap() = WriteFaultMode::RejectAtOffset(DATA2_PA);
        let tlb_before = h.core.software_tlb_stats().unwrap();

        let outcome = h.core.step_outcome();
        assert!(matches!(outcome, StepOutcome::TrapEntered(_)));
        assert_eq!(
            h.read_u64(DATA_PA),
            0x1111_2222_3333_4444,
            "partial write must be rolled back"
        );
        assert!(
            !h.core.fast_cache_has_block(PROG_PA + 8),
            "rollback must force full FastBlockCache flush"
        );
        assert!(
            h.core.software_tlb_stats().unwrap().invalidations > tlb_before.invalidations,
            "rollback must force full SoftwareTlb flush"
        );
    }

    // (b) ResumableTrap after committed element -> conservative full flush
    {
        let mut h = ExtHarness::new_with_route(
            vec![Arc::new(TestFaultExt::new())],
            CompositionRoute::UnboundedNative,
        );
        warm_caches(&mut h, ENC_RESUMABLE_TRAP);
        let tlb_before = h.core.software_tlb_stats().unwrap();

        let outcome = h.core.step_outcome();
        assert!(matches!(outcome, StepOutcome::TrapEntered(_)));
        assert_eq!(h.read_u64(DATA_PA), 0xCAFE_BABE_1234_5678);
        assert!(!h.core.fast_cache_has_block(PROG_PA + 8));
        assert!(h.core.software_tlb_stats().unwrap().invalidations > tlb_before.invalidations);
    }

    // (c) UnknownCompletion after partial write -> conservative full flush
    {
        let mut h = ExtHarness::new_with_route(
            vec![Arc::new(TestFaultExt::new())],
            CompositionRoute::UnboundedNative,
        );
        warm_caches(&mut h, ENC_MULTI_2);
        *h.fault_mode.lock().unwrap() = WriteFaultMode::UnknownAtOffset(DATA2_PA);
        let tlb_before = h.core.software_tlb_stats().unwrap();

        let outcome = h.core.step_outcome();
        assert!(matches!(
            outcome,
            StepOutcome::SimulatorFailure(ref f) if f.kind == SimulatorFailureKind::HostBackend
        ));
        assert!(!h.core.fast_cache_has_block(PROG_PA + 8));
        assert!(h.core.software_tlb_stats().unwrap().invalidations > tlb_before.invalidations);
    }

    // (d) SimulatorFailure after partial write -> conservative full flush
    {
        let mut h = ExtHarness::new_with_route(
            vec![Arc::new(TestFaultExt::new())],
            CompositionRoute::UnboundedNative,
        );
        warm_caches(&mut h, ENC_MULTI_2);
        *h.fault_mode.lock().unwrap() = WriteFaultMode::BackendFailAtOffset(DATA2_PA);
        let tlb_before = h.core.software_tlb_stats().unwrap();

        let outcome = h.core.step_outcome();
        assert!(matches!(
            outcome,
            StepOutcome::SimulatorFailure(ref f) if f.kind == SimulatorFailureKind::Invariant
        ));
        assert!(!h.core.fast_cache_has_block(PROG_PA + 8));
        assert!(h.core.software_tlb_stats().unwrap().invalidations > tlb_before.invalidations);
    }

    // (e) Inline range-buffer overflow (>16 chunks) -> clean retirement + fallback full flush
    {
        let mut h = ExtHarness::new_with_route(
            vec![Arc::new(TestFaultExt::new())],
            CompositionRoute::UnboundedNative,
        );
        warm_caches(&mut h, ENC_MULTI_18);
        let tlb_before = h.core.software_tlb_stats().unwrap();

        let outcome = h.core.step_outcome();
        assert!(matches!(outcome, StepOutcome::InstructionRetired(_)));
        for i in 0..18u64 {
            assert_eq!(h.read_u64(DATA_PA + i * 8), 0x100 + i);
        }
        assert!(!h.core.fast_cache_has_block(PROG_PA + 8));
        assert!(h.core.software_tlb_stats().unwrap().invalidations > tlb_before.invalidations);
    }
}
