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

    // 1. mcountinhibit.IR=1 + active EVENT_FENCE -> primary reason is HpmMcountinhibitCyIr,
    //    secondary co-occurring counter increments.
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
    assert_eq!(r, Some(AdmissionRejectReason::HpmMcountinhibitCyIr));
    assert_eq!(
        machine
            .fast_stats_mut()
            .unwrap()
            .secondary_hpm_event_fence_co_occurring,
        1
    );
    machine
        .fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(r.unwrap()));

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
    machine
        .fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(r.unwrap()));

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
    machine
        .fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(r.unwrap()));

    // 4. Set V=1 in VS-mode (with allow-all PMP0 so step doesn't trap back to M-mode)
    //    -> Virtualized wins over everything else.
    {
        let st = machine.state_mut();
        st.csr.write(machine::PMPADDR0, (1u64 << 54) - 1).unwrap();
        st.csr.write(machine::PMPCFG0, 0x1F).unwrap();
        st.privilege = PrivilegeMode::Supervisor;
        st.csr.set_privilege(PrivilegeMode::Supervisor);
        st.virtualized = true;
        st.csr.set_virtualized(true);
    }
    let _ = machine.step(false).unwrap();
    let _ = machine.run_fast_batch(16, TOHOST_PA).unwrap();
    let r = machine
        .fast_stats_mut()
        .unwrap()
        .take_pending_admission_reject();
    assert_eq!(r, Some(AdmissionRejectReason::Virtualized));
    machine
        .fast_stats_mut()
        .unwrap()
        .record_batch_outcome(BatchOutcomeKind::AdmissionRejected(r.unwrap()));

    let stats = machine.take_fast_stats().unwrap();
    stats.validate_invariants().unwrap();
    assert_eq!(stats.total_batch_requests, 4);
    assert_eq!(stats.batch_outcomes.admission_rejected, 4);
    assert_eq!(stats.admission_reject_reasons.hpm_mcountinhibit_cy_ir, 1);
    assert_eq!(stats.admission_reject_reasons.hpm_active_event_fence, 1);
    assert_eq!(
        stats
            .admission_reject_reasons
            .effective_data_virtualized_mprv_mpv,
        1
    );
    assert_eq!(stats.admission_reject_reasons.virtualized, 1);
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
    assert_eq!(stats["total_retired_instructions"].as_u64(), Some(11));
    assert!(
        stats["admission_reject_reasons"]["hpm_mcountinhibit_cy_ir"]
            .as_u64()
            .unwrap()
            >= 6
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

    // S-mode code at 0x300: store/load at DATA (page 5) and DATA + SMODE_DATA_OFF (page 6), then ecall.
    li32(&mut code, 6, DATA);
    code.push(addi(7, 0, 42));
    code.push(sd(7, 6, 0)); // slow_translate_store -> PMP clips 1 GiB leaf to 4 KiB
    code.push(ld(8, 6, 0)); // slow_translate_load -> PMP clips 1 GiB leaf to 4 KiB
    code.push(sd(8, 6, SMODE_DATA_OFF as i32)); // second 4 KiB page inside same 1 GiB leaf!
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
    assert!(
        stats["pmp"]["superpage_4k_span_clips"].as_u64().unwrap() >= 2,
        "expected PMP to clip 1 GiB superpage leaf to 4 KiB: {}",
        stats["pmp"]
    );
    assert!(
        stats["pmp"]["mini_tlb_4k_inserts"].as_u64().unwrap() >= 2,
        "expected PMP 4 KiB mini-TLB inserts: {}",
        stats["pmp"]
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
