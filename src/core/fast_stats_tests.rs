use super::*;
use crate::core::translation::{AccessKind, SoftwareTlb};
use crate::core::PrivilegeMode;
use crate::csr::{machine, mhpmevent, mstatus};
use crate::elf::LoadImage;
use crate::executor::load_and_run_image_with_config_and_stats;
use crate::isa::IsaProfile;
use crate::machine::{MachineConfig, OwnedMachine, PlatformKind};
use crate::mmu::pte::{flags, PageTableEntry};
use std::sync::Arc;
use tempfile::tempdir;

const RAM_BASE: u64 = 0x8000_0000;
const TOHOST_PA: u64 = RAM_BASE + 0x1_0000;

fn encode_words(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

fn build_raw_image(words: &[u32]) -> Arc<LoadImage> {
    let bytes = encode_words(words);
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).expect("valid raw image"))
}

#[test]
fn stats_invariants_reject_inconsistent_sums() {
    let mut s = FastPathStats::new();
    s.record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
        AdmissionRejectReason::HpmMcountinhibitCyIr,
    ));
    s.record_batch_outcome(BatchOutcomeKind::ZeroRetireAfterRetry);
    s.record_batch_outcome(BatchOutcomeKind::BoundaryShortened);
    s.record_batch_outcome(BatchOutcomeKind::FullLimit);
    s.record_fast_retired(4096, false, 4096);
    s.record_single_step_turn(false, true, false, true);
    s.record_single_step_turn(true, false, true, true);
    s.validate_invariants().expect("balanced stats pass");

    let mut bad_batch = s.clone();
    bad_batch.total_batch_requests += 1;
    assert!(bad_batch.validate_invariants().is_err());

    let mut bad_reject = s.clone();
    bad_reject.admission_reject_reasons.virtualized += 1;
    assert!(bad_reject.validate_invariants().is_err());

    let mut bad_turns = s.clone();
    bad_turns.execution.v0_turns += 1;
    assert!(bad_turns.validate_invariants().is_err());

    let mut bad_retired = s;
    bad_retired.execution.single_step_retired_instructions_v0 += 2;
    assert!(bad_retired.validate_invariants().is_err());
}

#[test]
fn admission_reject_reasons_follow_mutually_exclusive_priority() {
    // Program: simple loop of addi instructions.
    let image = build_raw_image(&[
        0x0010_8093, // addi x1, x1, 1
        0x0010_8093, // addi x1, x1, 1
        0xFF9F_F06F, // jal x0, -8
    ]);
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23S64;
    cfg.ram_size_override = Some(2 * 1024 * 1024);
    let mut machine = OwnedMachine::new(cfg, image).expect("build machine");
    machine.enable_fast_stats();

    // 1. mcountinhibit.IR=1 + active EVENT_FENCE -> M6-B admits CY/IR, so primary
    //    rejection reason is HpmActiveEventFence (no co-occurring CY/IR preemption).
    {
        let st = machine.state_mut();
        st.csr.write(machine::MCOUNTINHIBIT, 0b100).unwrap();
        st.csr
            .write(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
            .unwrap();
        st.virtualized = false;
    }
    let _ = machine.step(false).unwrap(); // clear `edited` latch
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    let r = machine
        .fast_stats_mut()
        .unwrap()
        .take_pending_admission_reject();
    assert_eq!(r, Some(AdmissionRejectReason::HpmActiveEventFence));
    assert_eq!(
        machine
            .fast_stats_mut()
            .unwrap()
            .secondary_hpm_event_fence_co_occurring,
        0
    );

    // 2. Clear mcountinhibit.IR -> primary reason becomes HpmActiveEventFence.
    machine
        .state_mut()
        .csr
        .write(machine::MCOUNTINHIBIT, 0)
        .unwrap();
    let _ = machine.step(false).unwrap();
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    let r = machine
        .fast_stats_mut()
        .unwrap()
        .take_pending_admission_reject();
    assert_eq!(r, Some(AdmissionRejectReason::HpmActiveEventFence));

    // 3. Set MPRV=1, MPP=S, MPV=1 with V=0 -> EffectiveDataVirtualizedMprvMpv wins over EVENT_FENCE.
    {
        let st = machine.state_mut();
        st.csr.set_mstatus(
            st.csr.mstatus() | mstatus::MPRV | (1 << mstatus::MPP_SHIFT) | mstatus::MPV,
        );
        st.virtualized = false;
    }
    let _ = machine.step(false).unwrap();
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    let r = machine
        .fast_stats_mut()
        .unwrap()
        .take_pending_admission_reject();
    assert_eq!(
        r,
        Some(AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv)
    );

    // 4. Set V=1 in VS-mode with allow-all PMP0, no active EVENT_FENCE, and
    //    no pending IRQ -> M6-C ADMITS V=1 fast batches (no Virtualized reject).
    {
        let st = machine.state_mut();
        st.csr.write(machine::PMPADDR0, (1u64 << 54) - 1).unwrap();
        st.csr.write(machine::PMPCFG0, 0x1F).unwrap();
        st.csr.write(machine::MHPMEVENT3, 0).unwrap();
        st.privilege = PrivilegeMode::Supervisor;
        st.csr.set_privilege(PrivilegeMode::Supervisor);
        st.virtualized = true;
        st.csr.set_virtualized(true);
    }
    let _ = machine.step(false).unwrap();
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    assert!(
        machine
            .fast_stats_mut()
            .unwrap()
            .take_pending_admission_reject()
            .is_none(),
        "V=1 with no active EVENT_FENCE and no pending IRQ must be admitted by M6-C"
    );
    // Reset stats tracking for the next explicit admission-reject check.
    machine.fast_stats_mut().unwrap().clear_pending_batch();
    // With active EVENT_FENCE in VS-mode (VSINH=0), V=1 rejects with HpmActiveEventFence.
    machine
        .state_mut()
        .csr
        .write_as_machine(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    let _ = machine.step(false).unwrap();
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    let r = machine
        .fast_stats_mut()
        .unwrap()
        .take_pending_admission_reject();
    assert_eq!(r, Some(AdmissionRejectReason::HpmActiveEventFence));
}

#[test]
fn host_side_retired_count_ignores_guest_mcountinhibit_ir_and_matches_uninstrumented() {
    // Program:
    //   li t0, 0x5        (inhibit CY and IR -> guest minstret stays 0!)
    //   csrw mcountinhibit, t0
    //   addi x1, x0, 1
    //   addi x1, x1, 2
    //   addi x1, x1, 3
    //   li t1, 0x80010000 (zero-extended using addi+slli so RV64 does not sign-extend!)
    //   li t2, 1          (exit code 0: (0 << 1) | 1)
    //   sd t2, 0(t1)
    //   j .
    let prog = [
        0x0050_0293, // addi t0, x0, 5
        0x3202_9073, // csrrw x0, mcountinhibit, t0
        0x0010_0093, // addi x1, x0, 1
        0x0020_8093, // addi x1, x1, 2
        0x0030_8093, // addi x1, x1, 3
        0x0080_0313, // addi t1, x0, 0x8 (t1 = 0x8)
        0x00C3_1313, // slli t1, t1, 12  (t1 = 0x8000)
        0x0013_0313, // addi t1, t1, 1   (t1 = 0x8001)
        0x0103_1313, // slli t1, t1, 16  (t1 = 0x8001_0000)
        0x0010_0393, // addi t2, x0, 1
        0x0073_3023, // sd t2, 0(t1)
        0x0000_006F, // jal x0, 0
    ];
    let image = build_raw_image(&prog);

    let make_cfg = || {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = IsaProfile::Rva23S64;
        cfg.ram_size_override = Some(2 * 1024 * 1024);
        cfg.tohost_override = Some(TOHOST_PA);
        cfg
    };

    let dir = tempdir().unwrap();
    let stats_path = dir.path().join("stats.json");

    let res_off = load_and_run_image_with_config_and_stats(
        Arc::clone(&image),
        make_cfg(),
        Some(100),
        Some(TOHOST_PA),
        None,
        false,
        None,
        None,
        None,
    )
    .unwrap();
    let res_on = load_and_run_image_with_config_and_stats(
        image,
        make_cfg(),
        Some(100),
        Some(TOHOST_PA),
        None,
        false,
        None,
        None,
        Some(stats_path.clone()),
    )
    .unwrap();

    // Zero behavioral divergence with diagnostics on vs. off.
    assert_eq!(res_on.exit_code, 0);
    assert_eq!(res_off.exit_code, res_on.exit_code);
    assert_eq!(res_off.cycles, res_on.cycles);
    assert_eq!(res_off.final_pc, res_on.final_pc);
    assert_eq!(res_off.timed_out, res_on.timed_out);
    assert_eq!(res_off.error, res_on.error);

    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert_eq!(
        stats["execution_result_cycles"].as_u64(),
        Some(res_on.cycles)
    );
    assert_eq!(
        stats["execution"]["total_completed_turns"].as_u64(),
        Some(res_on.cycles)
    );
    // All 11 retired instructions (through `sd t2, 0(t1)`) are counted on host side
    // even though `mcountinhibit.CY | IR` kept guest `mcycle`/`minstret` inhibited!
    // M6-B admits batches with `mcountinhibit.CY | IR` set when no EVENT_FENCE is active.
    assert_eq!(stats["total_retired_instructions"].as_u64(), Some(11));
    assert_eq!(
        stats["admission_reject_reasons"]["hpm_mcountinhibit_cy_ir"].as_u64(),
        Some(0)
    );
    assert!(
        stats["execution"]["fast_retired_instructions_v0"]
            .as_u64()
            .unwrap()
            >= 6,
        "expected fast retirements while mcountinhibit.CY|IR is set: {}",
        stats["execution"]
    );
    // Mutual exclusivity sum check on serialized JSON.
    let bo = &stats["batch_outcomes"];
    let bo_sum = bo["admission_rejected"].as_u64().unwrap()
        + bo["zero_retire_after_retry"].as_u64().unwrap()
        + bo["boundary_shortened"].as_u64().unwrap()
        + bo["full_limit"].as_u64().unwrap();
    assert_eq!(bo_sum, stats["total_batch_requests"].as_u64().unwrap());
    let rr = &stats["admission_reject_reasons"];
    let rr_sum = rr["virtualized"].as_u64().unwrap()
        + rr["effective_data_virtualized_mprv_mpv"].as_u64().unwrap()
        + rr["hpm_mcountinhibit_cy_ir"].as_u64().unwrap()
        + rr["hpm_active_event_fence"].as_u64().unwrap()
        + rr["pending_interrupt"].as_u64().unwrap()
        + rr["observation_or_debug"].as_u64().unwrap()
        + rr["unresolved_or_wfi_or_other"].as_u64().unwrap();
    assert_eq!(rr_sum, bo["admission_rejected"].as_u64().unwrap());
}

#[test]
fn pt_tracking_overflow_counter_increments_past_512_pages() {
    let mut tlb = SoftwareTlb::new();
    let pte = PageTableEntry::from_raw(
        ((0x80000u64) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    for i in 0..515u64 {
        tlb.admit(
            0x4000_0000 + (i << 12),
            0,
            PrivilegeMode::Supervisor,
            false,
            false,
            AccessKind::Load,
            pte,
            12,
            &[0x90000 + i],
        );
    }
    let (_stats, overflow_count, overflow_active, peak) = tlb.diag_snapshot();
    assert_eq!(overflow_count, 1);
    assert!(overflow_active);
    assert_eq!(peak, 512);
}

#[test]
fn pmp_superpage_4k_clip_counter_and_fast_block_diagnostics_work() {
    use crate::machine::PmpEntries;

    // Bare M-mode setup installs a 1 GiB Sv39 identity leaf at RAM_BASE (0x8000_0000),
    // configures PMP0 as NAPOT allow-all, drops to S-mode, executes fast ALU + load/store
    // instructions across two 4 KiB pages (forcing PMP superpage 4 KiB clipping), then
    // executes ecall (non-fast opcode) -> trapped to M-mode handler -> writes tohost exit 0.
    const ROOT: u64 = RAM_BASE + 0x4000;
    const DATA: u64 = RAM_BASE + 0x5000;
    const TRAP_OFF: u64 = 0x200;
    const SMODE_OFF: u64 = 0x300;
    const SMODE_DATA_OFF: u64 = 0x1000; // page 1

    fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    }
    fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
        ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
    }
    fn or_r(rd: u32, rs1: u32, rs2: u32) -> u32 {
        (rs2 << 20) | (rs1 << 15) | (6 << 12) | (rd << 7) | 0x33
    }
    fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
        let u = imm as u32;
        (((u >> 5) & 0x7F) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
    }
    fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
    }
    fn csrw(csr: u32, rs1: u32) -> u32 {
        ((csr & 0xFFF) << 20) | (rs1 << 15) | (1 << 12) | 0x73
    }
    fn li32(code: &mut Vec<u32>, rd: u32, val: u64) {
        let mut chunks = Vec::new();
        let mut tmp = val;
        if tmp == 0 {
            code.push(addi(rd, 0, 0));
            return;
        }
        while tmp != 0 {
            chunks.push((tmp & 0x7FF) as i32);
            tmp >>= 11;
        }
        code.push(addi(rd, 0, *chunks.last().unwrap()));
        for &c in chunks[..chunks.len() - 1].iter().rev() {
            code.push(slli(rd, rd, 11));
            if c != 0 {
                code.push(addi(rd, rd, c));
            }
        }
    }

    let mut code: Vec<u32> = Vec::new();
    // M-mode setup at 0x0:
    li32(&mut code, 5, RAM_BASE + TRAP_OFF);
    code.push(csrw(0x305, 5)); // mtvec
    li32(&mut code, 5, (1u64 << 54) - 1);
    code.push(csrw(0x3B0, 5)); // pmpaddr0
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(0x3A0, 5)); // pmpcfg0 = NAPOT | R | W | X
                               // Write 1 GiB leaf PTE at ROOT + 2*8 (for VA 0x8000_0000 -> PA 0x8000_0000, RWXAD|V)
    li32(&mut code, 10, ROOT);
    li32(
        &mut code,
        5,
        ((RAM_BASE >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    code.push(sd(5, 10, 2 * 8));
    // satp = Sv39 | (ROOT >> 12)
    li32(&mut code, 5, (8u64 << 60) | (ROOT >> 12));
    code.push(csrw(0x180, 5));
    code.push(0x1200_0073); // sfence.vma
                            // mstatus.MPP = S (1 << 11)
    li32(&mut code, 5, 1u64 << 11);
    code.push(csrw(0x300, 5));
    li32(&mut code, 5, RAM_BASE + SMODE_OFF);
    code.push(csrw(0x341, 5)); // mepc
    code.push(0x3020_0073); // mret
    assert!(code.len() * 4 <= TRAP_OFF as usize);
    code.resize(TRAP_OFF as usize / 4, 0x0000_0013);

    // M-mode trap handler at 0x200: write 1 to TOHOST_PA (exit 0) and spin.
    li32(&mut code, 11, TOHOST_PA);
    code.push(addi(12, 0, 1));
    code.push(sd(12, 11, 0));
    code.push(0x0000_006F); // j .
    assert!(code.len() * 4 <= SMODE_OFF as usize);
    code.resize(SMODE_OFF as usize / 4, 0x0000_0013);

    // S-mode code at 0x300: store/load at DATA (page 5), store at DATA + 4 KiB (page 6),
    // and store at DATA + 8 KiB (page 7) — all inside the same 1 GiB leaf!
    li32(&mut code, 6, DATA);
    li32(&mut code, 10, DATA + SMODE_DATA_OFF);
    li32(&mut code, 11, DATA + 2 * SMODE_DATA_OFF);
    code.push(addi(7, 0, 42));
    code.push(sd(7, 6, 0)); // TLB miss -> single-step admits 1 GiB store leaf
    code.push(ld(8, 6, 0)); // TLB miss -> single-step admits 1 GiB load leaf
    code.push(sd(8, 10, 0)); // fills store_mini with widened span
    code.push(sd(8, 11, 0)); // MUST hit store_mini across 4 KiB boundary!
    code.push(or_r(9, 8, 7));
    code.push(0x0000_0073); // ecall -> non-fast opcode (SystemCsrOrPriv)

    let image = build_raw_image(&code);
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23S64;
    cfg.pmp_entries = Some(PmpEntries::Sixteen);
    cfg.ram_size_override = Some(2 * 1024 * 1024);
    cfg.tohost_override = Some(TOHOST_PA);

    let dir = tempdir().unwrap();
    let stats_path = dir.path().join("pmp_clip.json");
    let res = load_and_run_image_with_config_and_stats(
        image,
        cfg,
        Some(1000),
        Some(TOHOST_PA),
        None,
        false,
        None,
        None,
        Some(stats_path.clone()),
    )
    .unwrap();
    assert_eq!(res.exit_code, 0, "error={:?}", res.error);
    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stats_path).unwrap()).unwrap();
    // Uniform allow-all NAPOT PMP0 covering the full 1 GiB leaf intersected with
    // 2 MiB RAM must NOT clip the superpage to 4 KiB (M6-B span widening).
    assert_eq!(
        stats["pmp"]["superpage_4k_span_clips"].as_u64(),
        Some(0),
        "uniform PMP must not clip 1 GiB superpage leaf to 4 KiB: {}",
        stats["pmp"]
    );
    assert_eq!(
        stats["pmp"]["mini_tlb_4k_inserts"].as_u64(),
        Some(0),
        "uniform PMP must not insert 4 KiB-clipped mini-TLB spans: {}",
        stats["pmp"]
    );
    assert_eq!(
        stats["tlb"]["mini_tlb_misses_store"].as_u64(),
        Some(2),
        "first store misses SoftwareTlb, second fills widened store_mini, third MUST hit across 4 KiB boundary: {}",
        stats["tlb"]
    );
    assert!(
        stats["tlb"]["mini_tlb_misses_fetch"].as_u64().unwrap() >= 1,
        "expected fetch mini-TLB miss: {}",
        stats["tlb"]
    );
    assert!(
        stats["execution"]["fast_retired_instructions_v0"]
            .as_u64()
            .unwrap()
            >= 4,
        "expected fast retirements in S-mode with PMP: {}",
        stats["execution"]
    );
    assert_eq!(
        stats["execution"]["total_completed_turns"].as_u64(),
        Some(res.cycles)
    );
    assert!(
        stats["fast_bailout_reasons"]["block_build_non_fast_opcode"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected block_build_non_fast_opcode on ecall/csrw: {}",
        stats["fast_bailout_reasons"]
    );
}

#[test]
fn admission_reject_reasons_match_gate_priority_and_record_v1_coincidents() {
    use crate::core::RiscvCore;
    use crate::isa::IsaProfile;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    // 1. Overlapping V=1 + mcountinhibit.CY/IR + active EVENT_FENCE + pending IRQ:
    //    since M6-C admits V=1, primary reason is HpmActiveEventFence (ahead of PendingInterrupt).
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    mem.lock().unwrap().write_word(0, 0x1050_0073).unwrap(); // WFI at address 0
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.set_sscofpmf(true).unwrap();
    core.set_hypervisor(true).unwrap();
    core.enable_fast_stats();
    core.state_mut()
        .csr
        .write(machine::MCOUNTINHIBIT, 0b101)
        .unwrap();
    core.state_mut()
        .csr
        .write(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    // Make M-mode software interrupt takeable while in V=1 (M-mode IRQ preempts V=1).
    core.state_mut().csr.set_mstatus(mstatus::MIE);
    core.state_mut().csr.write(machine::MIE, 1 << 3).unwrap();
    core.state_mut()
        .csr
        .set_machine_interrupt_lines(true, false, false);
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_virtualized(true);
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::HpmActiveEventFence
    );
    {
        let s = core.fast_stats_mut().unwrap();
        assert_eq!(s.v1_coincident_hpm_cy_ir, 1);
        assert_eq!(s.v1_coincident_hpm_event_fence, 1);
        assert_eq!(s.v1_coincident_pending_interrupt, 1);
        s.record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::HpmActiveEventFence,
        ));
    }

    // 2. physical_permission_checker (top of can_run_fast_batch) wins over HpmActiveEventFence.
    #[derive(Debug)]
    struct AllowAllChecker;
    impl crate::core::translation::PhysicalPermissionChecker for AllowAllChecker {
        fn check_physical(
            &self,
            _paddr: u64,
            _len: usize,
            _access: crate::physical::PhysicalAccessKind,
            _privilege: PrivilegeMode,
        ) -> Result<(), crate::core::translation::PhysicalPermissionFault> {
            Ok(())
        }
    }
    core.set_physical_permission_checker(Some(Arc::new(AllowAllChecker)));
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::UnresolvedOrWfiOrOther
    );
    core.fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::UnresolvedOrWfiOrOther,
        ));
    core.set_physical_permission_checker(None);

    // 3. Clear V=1 -> EffectiveDataVirtualizedMprvMpv wins over debug.step, verbose, HPM, IRQ.
    core.state_mut().privilege = PrivilegeMode::Machine;
    core.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    core.state_mut().virtualized = false;
    core.state_mut().csr.set_virtualized(false);
    core.state_mut()
        .csr
        .set_mstatus(mstatus::MIE | mstatus::MPRV | (1 << mstatus::MPP_SHIFT) | mstatus::MPV);
    core.write_dcsr(1 << 2); // step=1
    core.set_verbose(true);
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv
    );
    core.fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv,
        ));

    // 4. Clear MPRV/MPV -> debug.step (ObservationOrDebug) wins over HPM and pending IRQ.
    core.state_mut().csr.set_mstatus(mstatus::MIE);
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::ObservationOrDebug
    );
    core.fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::ObservationOrDebug,
        ));

    // 5. Clear debug.step, keep verbose=true -> ObservationOrDebug still wins over HPM and IRQ.
    core.write_dcsr(0);
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::ObservationOrDebug
    );
    core.fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::ObservationOrDebug,
        ));

    // 6. Execute WFI with verbose=true -> WFI is checked BEFORE verbose in can_run_fast_batch!
    core.state_mut().csr.write(machine::MIE, 0).unwrap();
    core.state_mut().pc = 0;
    let _ = core.step_outcome();
    assert!(core.is_wfi_waiting());
    assert!(!core.can_run_fast_batch());
    assert_eq!(
        core.classify_admission_reject_reason(),
        AdmissionRejectReason::UnresolvedOrWfiOrOther
    );
    core.fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(
            AdmissionRejectReason::UnresolvedOrWfiOrOther,
        ));

    let stats = core.take_fast_stats().unwrap();
    stats.validate_invariants().unwrap();
    assert_eq!(stats.total_batch_requests, 6);
    assert_eq!(stats.admission_reject_reasons.virtualized, 0);
    assert_eq!(stats.admission_reject_reasons.hpm_active_event_fence, 1);
    assert_eq!(
        stats
            .admission_reject_reasons
            .effective_data_virtualized_mprv_mpv,
        1
    );
    assert_eq!(stats.admission_reject_reasons.observation_or_debug, 2);
    assert_eq!(stats.admission_reject_reasons.unresolved_or_wfi_or_other, 2);
    assert_eq!(stats.admission_reject_reasons.hpm_mcountinhibit_cy_ir, 0);
    assert_eq!(stats.admission_reject_reasons.pending_interrupt, 0);
    // Secondary coincident counters fire on every rejected V=1 batch regardless
    // of which primary reason won (step 1: HpmActiveEventFence, step 2: UnresolvedOrWfiOrOther).
    assert_eq!(stats.v1_coincident_hpm_cy_ir, 2);
    assert_eq!(stats.v1_coincident_hpm_event_fence, 2);
    assert_eq!(stats.v1_coincident_pending_interrupt, 2);
}

#[test]
fn ndmreset_and_fresh_reset_preserve_fast_stats_and_close_active_v1_span() {
    const DM_DMCONTROL: u8 = 0x10;
    const DM_DMACTIVE: u32 = 1;
    const DM_NDMRESET: u32 = 1 << 1;

    let image = build_raw_image(&[
        0x0010_8093, // addi x1, x1, 1
        0x0000_006F, // jal x0, 0
    ]);
    let mut cfg = MachineConfig::new(PlatformKind::Native);
    cfg.isa = IsaProfile::Rva23S64;
    cfg.ram_size_override = Some(2 * 1024 * 1024);
    let mut owned = OwnedMachine::new(cfg, image).expect("build machine");
    owned.enable_fast_stats();
    {
        let s = owned.fast_stats_mut().unwrap();
        s.start_run();
        s.record_fast_retired(5, false, 16);
        s.tlb_offset.software_tlb_hits = 123;
        s.tlb_offset.pt_pages_tracked_peak = 7;
        s.observe_virtualization(true);
        assert!(s.is_in_v1_for_test());
        assert!(s.has_open_v1_span_for_test());
    }

    // Trigger a real Debug Module ndmreset while a V=1 span is open.
    owned
        .dmi_write(DM_DMCONTROL, DM_DMACTIVE | DM_NDMRESET)
        .expect("assert ndmreset");
    assert!(
        owned.has_fast_stats(),
        "ndmreset must preserve fast_stats on the replacement core"
    );
    {
        let s = owned.fast_stats_mut().unwrap();
        assert!(
            !s.is_in_v1_for_test(),
            "active V=1 span must close on reset"
        );
        assert!(!s.has_open_v1_span_for_test());
        assert_eq!(s.execution.v1_transitions_in, 1);
        assert_eq!(s.execution.v1_transitions_out, 1);
        assert_eq!(s.execution.fast_retired_instructions_v0, 5);
    }

    // Release ndmreset, open another V=1 span, and verify OwnedMachine::fresh_reset() as well.
    owned.dmi_write(DM_DMCONTROL, DM_DMACTIVE).unwrap();
    {
        let s = owned.fast_stats_mut().unwrap();
        s.observe_virtualization(true);
        assert!(s.is_in_v1_for_test());
    }
    owned.fresh_reset().expect("fresh_reset");
    assert!(
        owned.has_fast_stats(),
        "fresh_reset must preserve fast_stats"
    );
    let mut stats = owned.take_fast_stats().expect("stats survived both resets");
    assert!(!stats.is_in_v1_for_test());
    assert!(!stats.has_open_v1_span_for_test());
    assert_eq!(stats.execution.v1_transitions_in, 2);
    assert_eq!(stats.execution.v1_transitions_out, 2);
    assert_eq!(stats.execution.fast_retired_instructions_v0, 5);
    assert_eq!(stats.tlb.pt_pages_tracked_peak, 7);
    assert_eq!(stats.tlb.software_tlb_hits, 123);
    stats.finish_run(5);
    stats.validate_invariants().unwrap();
    assert_eq!(
        stats.execution.v0_wall_ns + stats.execution.v1_wall_ns,
        stats.execution.total_wall_ns
    );
}

#[test]
fn pt_pages_overflow_active_resets_across_consecutive_resets() {
    use crate::core::RiscvCore;
    use crate::memory::SimpleMemory;
    use std::sync::Mutex;

    fn make_core_with_tlb() -> RiscvCore {
        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let mut core = RiscvCore::new(mem.clone(), mem);
        core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
        core.software_tlb = Some(Box::new(SoftwareTlb::new()));
        core
    }

    fn admit_overflow_pages(core: &mut RiscvCore, va_base: u64, pt_ppn_base: u64) {
        let tlb = core.software_tlb.as_deref_mut().unwrap();
        let pte = PageTableEntry::from_raw(
            ((0x80000u64) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
        );
        for i in 0..515u64 {
            tlb.admit(
                va_base + (i << 12),
                0,
                PrivilegeMode::Supervisor,
                false,
                false,
                AccessKind::Load,
                pte,
                12,
                &[pt_ppn_base + i],
            );
        }
    }

    // Initial TLB overflows the 512-page PT tracking cap.
    let mut core1 = make_core_with_tlb();
    core1.enable_fast_stats();
    admit_overflow_pages(&mut core1, 0x4000_0000, 0x90000);
    core1.sync_tlb_stats_into_fast_stats();
    {
        let s = core1.fast_stats_mut().unwrap();
        assert!(s.tlb.pt_pages_overflow_active);
        assert_eq!(s.tlb.pt_tracking_overflows, 1);
        assert_eq!(s.tlb.pt_pages_tracked_peak, 512);
        assert!(s.tlb.software_tlb_admissions >= 515);
    }

    // Reset 1: prepared stats must clear active overflow flag immediately, and
    // restoring onto a fresh TLB must keep it false while preserving cumulative counts.
    let stats_after_r1 = core1.take_fast_stats_for_reset().unwrap();
    assert!(!stats_after_r1.tlb.pt_pages_overflow_active);
    assert!(!stats_after_r1.tlb_offset.pt_pages_overflow_active);
    assert_eq!(stats_after_r1.tlb.pt_tracking_overflows, 1);
    assert_eq!(stats_after_r1.tlb.pt_pages_tracked_peak, 512);
    assert!(stats_after_r1.tlb.software_tlb_admissions >= 515);

    let mut core2 = make_core_with_tlb();
    core2.restore_fast_stats_after_reset(stats_after_r1);
    core2.sync_tlb_stats_into_fast_stats();
    {
        let s = core2.fast_stats_mut().unwrap();
        assert!(
            !s.tlb.pt_pages_overflow_active,
            "fresh TLB after reset 1 must not inherit stale pt_pages_overflow_active"
        );
        assert_eq!(s.tlb.pt_tracking_overflows, 1);
        assert_eq!(s.tlb.pt_pages_tracked_peak, 512);
        assert!(s.tlb.software_tlb_admissions >= 515);
    }

    // Reset 2: consecutive reset with a fresh TLB keeps active=false and cumulative counts intact.
    let stats_after_r2 = core2.take_fast_stats_for_reset().unwrap();
    assert!(!stats_after_r2.tlb.pt_pages_overflow_active);
    assert!(!stats_after_r2.tlb_offset.pt_pages_overflow_active);

    let mut core3 = make_core_with_tlb();
    core3.restore_fast_stats_after_reset(stats_after_r2);
    core3.sync_tlb_stats_into_fast_stats();
    {
        let s = core3.fast_stats_mut().unwrap();
        assert!(
            !s.tlb.pt_pages_overflow_active,
            "fresh TLB after reset 2 must not inherit stale pt_pages_overflow_active"
        );
        assert_eq!(s.tlb.pt_tracking_overflows, 1);
        assert_eq!(s.tlb.pt_pages_tracked_peak, 512);
        assert!(s.tlb.software_tlb_admissions >= 515);
    }

    // A subsequent overflow on the fresh TLB sets active back to true and increments the count.
    admit_overflow_pages(&mut core3, 0x5000_0000, 0xA0000);
    core3.sync_tlb_stats_into_fast_stats();
    let final_stats = core3.take_fast_stats().unwrap();
    assert!(final_stats.tlb.pt_pages_overflow_active);
    assert_eq!(final_stats.tlb.pt_tracking_overflows, 2);
    assert_eq!(final_stats.tlb.pt_pages_tracked_peak, 512);
    assert!(final_stats.tlb.software_tlb_admissions >= 1030);
}

#[test]
fn csr_requested_fast_cache_invalidation_counts_only_csr_requested() {
    use crate::core::fast::FastRamSlice;
    use crate::core::RiscvCore;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10_000)));
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x04, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x08, 0xFF9F_F06F).unwrap(); // jal x0, -8
    }
    let mut core = RiscvCore::new(ram.clone(), ram.clone())
        .with_pmp_entries(crate::isa::PmpEntries::Sixteen)
        .with_svadu(true);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.reset(RAM_BASE, 0);
    core.enable_fast_stats();

    let run_batch = |core: &mut RiscvCore| {
        let ram_guard = ram.lock().unwrap();
        ram_guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                8,
                rec,
            );
            let wrote = out.wrote_ram;
            (out, wrote)
        })
    };

    // Warm up the fast block cache so we observe real invalidations.
    let first = run_batch(&mut core);
    assert!(first.executed > 0);
    let before_non_pmp = core
        .fast_stats_mut()
        .unwrap()
        .block_cache_invalidations
        .clone();

    // Case A: non-PMP CSR write (MENVCFG.ADUE) latches `pending_fast_cache_invalidation`
    // without advancing `pmp_epoch`, so only `csr_requested` must increment.
    let prev_menvcfg = core.state().csr.read(machine::MENVCFG).unwrap();
    core.state_mut()
        .csr
        .write(machine::MENVCFG, prev_menvcfg ^ crate::csr::envcfg::ADUE)
        .expect("toggle menvcfg.ADUE");
    let second = run_batch(&mut core);
    assert!(second.executed > 0);
    let after_non_pmp = core
        .fast_stats_mut()
        .unwrap()
        .block_cache_invalidations
        .clone();
    let mut expected_non_pmp = before_non_pmp;
    expected_non_pmp.csr_requested += 1;
    assert_eq!(
        after_non_pmp, expected_non_pmp,
        "non-PMP CSR flush must increment only csr_requested"
    );

    // Case B: PMP CSR write (PMPADDR0) advances `pmp_epoch` and latches
    // `pending_fast_cache_invalidation`, so only `pmp_epoch_mismatch` must increment.
    core.state_mut()
        .csr
        .write(machine::PMPADDR0, (1u64 << 54) - 1)
        .expect("write pmpaddr0");
    let third = run_batch(&mut core);
    assert!(third.executed > 0);
    let after_pmp = core.take_fast_stats().unwrap().block_cache_invalidations;
    let mut expected_pmp = after_non_pmp;
    expected_pmp.pmp_epoch_mismatch += 1;
    assert_eq!(
        after_pmp, expected_pmp,
        "PMP CSR flush must increment only pmp_epoch_mismatch"
    );
}

#[test]
fn cold_cache_pmp_write_before_first_batch_counts_once() {
    use crate::core::fast::FastRamSlice;
    use crate::core::RiscvCore;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10_000)));
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x04, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x08, 0xFF9F_F06F).unwrap(); // jal x0, -8
    }
    let mut core =
        RiscvCore::new(ram.clone(), ram.clone()).with_pmp_entries(crate::isa::PmpEntries::Sixteen);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.reset(RAM_BASE, 0);
    // `reset()` performs an explicit fast-cache invalidation, so no stale CSR
    // invalidation latch should remain afterward.
    assert!(!core.state_mut().csr.take_fast_cache_invalidation());
    core.enable_fast_stats();

    let pre_epoch = core.state().csr.pmp_epoch();
    // Mutate PMPADDR0 before any fast batch has allocated `self.fast_cache`.
    core.state_mut()
        .csr
        .write(machine::PMPADDR0, (1u64 << 54) - 1)
        .expect("write pmpaddr0 on cold cache");
    assert_ne!(core.state().csr.pmp_epoch(), pre_epoch);

    let first = {
        let ram_guard = ram.lock().unwrap();
        ram_guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                8,
                rec,
            );
            let wrote = out.wrote_ram;
            (out, wrote)
        })
    };
    assert!(first.executed > 0);

    let after = core.take_fast_stats().unwrap().block_cache_invalidations;
    let expected = super::BlockCacheInvalidationCounts {
        csr_requested: 1,
        ..Default::default()
    };
    assert_eq!(
        after, expected,
        "cold-cache PMP write before first batch must record only csr_requested once"
    );
}

#[test]
fn guest_csrrw_pmpaddr0_on_warm_cache_counts_only_pmp_epoch_mismatch() {
    use crate::core::fast::FastRamSlice;
    use crate::core::RiscvCore;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10_000)));
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x04, 0x0000_006F).unwrap(); // jal x0, 0
        mem.write_word(0x08, 0x3B02_9073).unwrap(); // csrrw x0, pmpaddr0, x5
    }
    let mut core =
        RiscvCore::new(ram.clone(), ram.clone()).with_pmp_entries(crate::isa::PmpEntries::Sixteen);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.reset(0, 0);
    core.enable_fast_stats();

    let run_batch = |core: &mut RiscvCore| {
        let ram_guard = ram.lock().unwrap();
        ram_guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: 0,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                4,
                rec,
            );
            let wrote = out.wrote_ram;
            (out, wrote)
        })
    };

    // Warm up fast block cache.
    let first = run_batch(&mut core);
    assert!(first.executed > 0);
    let before = core
        .fast_stats_mut()
        .unwrap()
        .block_cache_invalidations
        .clone();

    // Execute real guest `csrrw x0, pmpaddr0, x5` via single-step (`exec.rs`).
    core.state_mut().regs[5] = (1u64 << 54) - 1;
    core.state_mut().pc = 0x08;
    let _ = core.step_outcome();
    assert_eq!(
        core.state().csr.read(machine::PMPADDR0).unwrap(),
        (1u64 << 54) - 1
    );

    // Next fast batch must not double-count or re-flush for the same PMP write.
    core.state_mut().pc = 0;
    let second = run_batch(&mut core);
    assert!(second.executed > 0);

    let after = core.take_fast_stats().unwrap().block_cache_invalidations;
    let mut expected = before;
    expected.pmp_epoch_mismatch += 1;
    assert_eq!(
        after, expected,
        "guest CSRRW to PMPADDR0 on warm cache must increment only pmp_epoch_mismatch"
    );
}

#[test]
fn set_pmp_entries_on_warm_cache_counts_only_pmp_epoch_mismatch() {
    use crate::core::fast::FastRamSlice;
    use crate::core::RiscvCore;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x10_000)));
    {
        let mut mem = ram.lock().unwrap();
        mem.write_word(0x00, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x04, 0x0010_8093).unwrap(); // addi x1, x1, 1
        mem.write_word(0x08, 0xFF9F_F06F).unwrap(); // jal x0, -8
    }
    let mut core =
        RiscvCore::new(ram.clone(), ram.clone()).with_pmp_entries(crate::isa::PmpEntries::Disabled);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.reset(RAM_BASE, 0);
    core.enable_fast_stats();

    let run_batch = |core: &mut RiscvCore| {
        let ram_guard = ram.lock().unwrap();
        ram_guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen,
                    tohost_offset: None,
                    track_writes,
                },
                8,
                rec,
            );
            let wrote = out.wrote_ram;
            (out, wrote)
        })
    };

    // Warm up the fast block cache.
    let first = run_batch(&mut core);
    assert!(first.executed > 0);
    let before = core
        .fast_stats_mut()
        .unwrap()
        .block_cache_invalidations
        .clone();

    // `set_pmp_entries` bumps `pmp_epoch`, latches `pending_fast_cache_invalidation`,
    // and immediately invokes `invalidate_fast_cache()`.
    core.set_pmp_entries(crate::isa::PmpEntries::Sixteen);
    let second = run_batch(&mut core);
    assert!(second.executed > 0);

    let after = core.take_fast_stats().unwrap().block_cache_invalidations;
    let mut expected = before;
    expected.pmp_epoch_mismatch += 1;
    assert_eq!(
        after, expected,
        "set_pmp_entries on warm cache must increment only pmp_epoch_mismatch once"
    );
}
