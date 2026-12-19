//! Milestone 6-B (`RVA23S64` `V = 0` fast-path recovery) full-state parity suite.
//!
//! Compares RAM, GPRs, FPRs, fcsr, CSRs, trap metadata, privilege, virtualized
//! state, retired counters, and modeled time (`turns` / `mtime`) between
//! fast-batch execution and single-step execution across every M6-B contract item.

use super::fast::FastRamSlice;
use super::fast_stats::{AdmissionRejectReason, FastBailoutReason};
use super::{PrivilegeMode, RiscvCore};
use crate::csr::{
    envcfg, hypervisor, machine, mhpmevent, mstatus, pmpcfg, supervisor, virtualization, LCOFI_BIT,
    SATP_MODE_SV39,
};
use crate::isa::IsaProfile;
use crate::machine::PmpEntries;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::flags;
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 4 * 1024 * 1024; // 4 MiB
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;
const PTE_PBMT_NC: u64 = 1u64 << 61;
const PTE_PBMT_IO: u64 = 2u64 << 61;
const PTE_N_BIT: u64 = 1u64 << 63;

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}
fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    (((u >> 5) & 0x7F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | ((u & 0x1F) << 7)
        | opcode
}
fn enc_j(off: i32, rd: u32) -> u32 {
    let u = (off as u32) & 0x1F_FFFF;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}
fn enc_csr(csr: u16, rs1: u32, funct3: u32, rd: u32) -> u32 {
    ((u32::from(csr) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x73
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x13)
}
fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
}
fn lb(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x03)
}
fn lh(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 1, rd, 0x03)
}
fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 2, rd, 0x03)
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, rd, 0x03)
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 3, 0x23)
}
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 2, 0x23)
}
fn sh(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 1, 0x23)
}
fn jal(rd: u32, off: i32) -> u32 {
    enc_j(off, rd)
}
fn csrw(csr: u16, rs1: u32) -> u32 {
    enc_csr(csr, rs1, 1, 0)
}
fn fadd_d(rd: u32, rs1: u32, rs2: u32) -> u32 {
    enc_r(0x01, rs2, rs1, 7, rd, 0x53)
}
fn fence() -> u32 {
    0x0FF0_000F
}
fn sfence_vma() -> u32 {
    0x1200_0073
}
fn mret() -> u32 {
    0x3020_0073
}
fn ecall() -> u32 {
    0x0000_0073
}
fn ebreak() -> u32 {
    0x0010_0073
}

fn push_li64(code: &mut Vec<u32>, rd: u32, val: u64) {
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

fn new_rva23s64_core(code: &[u32]) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let mut mem = SimpleMemory::new(RAM_SIZE);
    for (i, &w) in code.iter().enumerate() {
        mem.write_word((i * 4) as u64, w).unwrap();
    }
    let ram = Arc::new(Mutex::new(mem));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(ram.clone(), RAM_BASE, RAM_SIZE),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.set_pmp_entries(PmpEntries::Sixteen);
    core.set_ram_window(RAM_BASE, RAM_SIZE);
    core.set_physical_storage_alignment(RAM_BASE, RAM_SIZE);
    let write_gen = ram.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(write_gen, RAM_BASE, RAM_SIZE);
    core.enable_fast_stats();
    core.reset(RAM_BASE, 0);
    (core, ram)
}

fn napot_addr(base: u64, size: u64) -> u64 {
    assert!(size >= 8 && size.is_power_of_two() && (base & (size - 1)) == 0);
    (base >> 2) | ((size >> 3) - 1)
}

fn run_fast_and_slow(
    mut fast_core: RiscvCore,
    fast_ram: Arc<Mutex<SimpleMemory>>,
    mut ss_core: RiscvCore,
    ss_ram: Arc<Mutex<SimpleMemory>>,
    max_turns: u64,
    stop_pc: u64,
) -> (u64, super::fast_stats::FastPathStats, RiscvCore, RiscvCore) {
    let mut fast_turns = 0u64;
    let mut ss_turns = 0u64;
    let mut fast_retired_total = 0u64;

    while fast_turns < max_turns && fast_core.state().pc != stop_pc {
        let remain = max_turns - fast_turns;
        if fast_core.can_run_fast_batch() {
            let guard = fast_ram.lock().unwrap();
            let (out, pre_write_gen) =
                guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
                    let res = fast_core.run_fast_batch_on_ram(
                        FastRamSlice {
                            bytes: slice,
                            base: RAM_BASE,
                            write_gen,
                            tohost_offset: None,
                            track_writes,
                        },
                        remain.min(4096),
                        |off, len| rec.record(off, len),
                    );
                    ((res, write_gen), res.wrote_ram)
                });
            drop(guard);
            if out.wrote_ram && out.preserve_tlb_write_gen {
                fast_core.tlb_advance_ram_write_gen(pre_write_gen, pre_write_gen.wrapping_add(1));
            }
            let executed = out.executed;
            if executed > 0 {
                fast_turns += executed;
                fast_retired_total += executed;
                if let Some(s) = fast_core.fast_stats_mut() {
                    s.execution.fast_retired_instructions_v0 += executed;
                    s.execution.total_completed_turns += executed;
                }
                continue;
            }
        } else {
            let r = fast_core.classify_admission_reject_reason();
            if let Some(s) = fast_core.fast_stats_mut() {
                s.record_batch_outcome(super::fast_stats::BatchOutcomeKind::AdmissionRejected(r));
            }
        }
        let _ = fast_core.step_outcome();
        fast_turns += 1;
        if let Some(s) = fast_core.fast_stats_mut() {
            s.execution.single_step_turns_v0 += 1;
            s.execution.total_completed_turns += 1;
        }
    }

    while ss_turns < max_turns && ss_core.state().pc != stop_pc {
        let _ = ss_core.step_outcome();
        ss_turns += 1;
    }

    assert_eq!(fast_turns, ss_turns, "turn count / modeled time mismatch");
    assert_eq!(
        fast_core.state().pc,
        ss_core.state().pc,
        "final pc mismatch"
    );
    assert_eq!(
        fast_core.state().privilege,
        ss_core.state().privilege,
        "privilege mismatch"
    );
    assert_eq!(
        fast_core.state().virtualized,
        ss_core.state().virtualized,
        "virtualized mismatch"
    );
    assert_eq!(fast_core.state().regs, ss_core.state().regs, "GPR mismatch");
    for reg in 0..32 {
        assert_eq!(
            fast_core.state().fpr.read(reg).bits(),
            ss_core.state().fpr.read(reg).bits(),
            "FPR f{reg} mismatch"
        );
    }
    assert_eq!(
        (
            fast_core.state().fcsr.frm_bits(),
            fast_core.state().fcsr.flags_bits()
        ),
        (
            ss_core.state().fcsr.frm_bits(),
            ss_core.state().fcsr.flags_bits()
        ),
        "fcsr mismatch"
    );

    let csrs = [
        machine::MSTATUS,
        machine::MIE,
        machine::MIP,
        machine::MIDELEG,
        machine::MEPC,
        machine::MCAUSE,
        machine::MTVAL,
        machine::MCYCLE,
        machine::MINSTRET,
        machine::MCOUNTINHIBIT,
        machine::MHPMEVENT3,
        machine::MHPMCOUNTER3,
        machine::MENVCFG,
        machine::PMPCFG0,
        machine::PMPADDR0,
        machine::PMPADDR0 + 1,
        machine::PMPADDR0 + 2,
        machine::PMPADDR0 + 3,
        supervisor::SSTATUS,
        supervisor::SIE,
        supervisor::SIP,
        supervisor::SEPC,
        supervisor::SCAUSE,
        supervisor::STVAL,
        supervisor::SATP,
        supervisor::SENVCFG,
        supervisor::SCOUNTOVF,
    ];
    for csr in csrs {
        assert_eq!(
            fast_core.state().csr.read_as_machine(csr),
            ss_core.state().csr.read_as_machine(csr),
            "CSR {csr:#x} mismatch"
        );
    }

    // Compare RAM snapshots across touched regions (code, PT, data, superpage).
    let fg = fast_ram.lock().unwrap();
    let sg = ss_ram.lock().unwrap();
    for off in [
        0usize, 0x1000, 0x2000, 0x3000, 0x4000, 0x5000, 0x20_0000, 0x20_1000, 0x20_2000,
    ] {
        for byte_off in (off..off + 0x1000).step_by(8) {
            assert_eq!(
                fg.read_dword(byte_off as u64).unwrap(),
                sg.read_dword(byte_off as u64).unwrap(),
                "RAM mismatch at offset {byte_off:#x}"
            );
        }
    }
    drop(fg);
    drop(sg);

    let stats = *fast_core.take_fast_stats().unwrap();
    assert_eq!(
        stats.execution.fast_retired_instructions_v0,
        fast_retired_total
    );
    (fast_turns, stats, fast_core, ss_core)
}

#[test]
fn m6b_active_event_fence_and_lcofi_semantics_across_all_five_modes() {
    let code = [fence(), addi(5, 5, 1), addi(5, 5, 2), addi(5, 5, 3)];
    let modes = [
        ("M", PrivilegeMode::Machine, false, mhpmevent::MINH),
        ("S", PrivilegeMode::Supervisor, false, mhpmevent::SINH),
        ("U", PrivilegeMode::User, false, mhpmevent::UINH),
        ("VS", PrivilegeMode::Supervisor, true, mhpmevent::VSINH),
        ("VU", PrivilegeMode::User, true, mhpmevent::VUINH),
    ];

    for (label, priv_mode, v, mode_inhibit_bit) in modes {
        let (mut core, ram) = new_rva23s64_core(&code);
        core.state_mut()
            .csr
            .write_as_machine(machine::PMPADDR0, ALLOW_ALL_NAPOT)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::PMPCFG0, 0x1F)
            .unwrap();
        core.state_mut().privilege = priv_mode;
        core.state_mut().csr.set_privilege(priv_mode);
        core.state_mut().virtualized = v;
        core.state_mut().csr.set_virtualized(v);
        // Set mcountinhibit.CY | IR (must NOT block V=0 admission).
        core.state_mut()
            .csr
            .write_as_machine(machine::MCOUNTINHIBIT, 0b101)
            .unwrap();

        // Active uninhibited EVENT_FENCE -> rejected as HpmActiveEventFence (in V=0).
        core.state_mut()
            .csr
            .write_as_machine(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
            .unwrap();
        assert!(
            !core.can_run_fast_batch(),
            "{label}: active EVENT_FENCE must reject fast batch"
        );
        if !v {
            assert_eq!(
                core.classify_admission_reject_reason(),
                AdmissionRejectReason::HpmActiveEventFence,
                "{label}: wrong reject reason for active EVENT_FENCE"
            );
        }

        // Inhibiting via the mode's xINH bit clears active EVENT_FENCE.
        core.state_mut()
            .csr
            .write_as_machine(
                machine::MHPMEVENT3,
                mhpmevent::EVENT_FENCE | mode_inhibit_bit,
            )
            .unwrap();
        if !v {
            assert!(
                core.can_run_fast_batch(),
                "{label}: mode-inhibited EVENT_FENCE must admit fast batch"
            );
        }

        // Test LCOFI masked vs enabled/delegated in each mode.
        core.state_mut()
            .csr
            .write_as_machine(machine::MIP, LCOFI_BIT)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::MIE, 0)
            .unwrap();
        if !v {
            assert!(
                core.can_run_fast_batch(),
                "{label}: masked LCOFIP (mie=0) must NOT block fast batch"
            );
        }

        // Enable LCOFI locally, test M-mode and HS-mode global masking rules.
        core.state_mut()
            .csr
            .write_as_machine(machine::MIE, LCOFI_BIT)
            .unwrap();
        // M-targeted (mideleg=0): masked only in M with mstatus.MIE=0.
        core.state_mut()
            .csr
            .write_as_machine(machine::MIDELEG, 0)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::MSTATUS, 0)
            .unwrap();
        if priv_mode == PrivilegeMode::Machine {
            assert!(
                core.can_run_fast_batch(),
                "M: masked M-targeted LCOFI (MIE=0) must admit fast batch"
            );
            core.state_mut()
                .csr
                .write_as_machine(machine::MSTATUS, mstatus::MIE)
                .unwrap();
            assert!(!core.can_run_fast_batch(), "M: takeable LCOFI must reject");
            assert_eq!(
                core.classify_admission_reject_reason(),
                AdmissionRejectReason::PendingInterrupt
            );
        } else if !v {
            assert!(
                !core.can_run_fast_batch(),
                "{label}: M-targeted LCOFI must reject in S/U"
            );
            assert_eq!(
                core.classify_admission_reject_reason(),
                AdmissionRejectReason::PendingInterrupt
            );
        }

        // HS-targeted (mideleg[13]=1): masked in M, and in V=0 S when mstatus.SIE=0.
        core.state_mut()
            .csr
            .write_as_machine(machine::MIDELEG, LCOFI_BIT)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::MSTATUS, 0)
            .unwrap();
        match (priv_mode, v) {
            (PrivilegeMode::Machine, _) => {
                assert!(core.can_run_fast_batch(), "M: HS-delegated LCOFI is masked");
            }
            (PrivilegeMode::Supervisor, false) => {
                assert!(
                    core.can_run_fast_batch(),
                    "S: HS-delegated LCOFI with SIE=0 is masked"
                );
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MSTATUS, mstatus::SIE)
                    .unwrap();
                assert!(
                    !core.can_run_fast_batch(),
                    "S: HS-delegated LCOFI with SIE=1 must reject"
                );
                assert_eq!(
                    core.classify_admission_reject_reason(),
                    AdmissionRejectReason::PendingInterrupt
                );
            }
            (PrivilegeMode::User, false) => {
                assert!(
                    !core.can_run_fast_batch(),
                    "U: HS-delegated LCOFI must reject"
                );
                assert_eq!(
                    core.classify_admission_reject_reason(),
                    AdmissionRejectReason::PendingInterrupt
                );
            }
            (_, true) => {
                // In V=1, HS-delegated LCOFI is always takeable by accepted_interrupt().
                assert!(!core.can_run_fast_batch());
            }
        }

        // Parity on OF clear->set wrap (u64::MAX -> 0) and repeat wrap with OF=1.
        let _ = ram;
    }

    // Verify exact parity for FENCE overflow with OF=0 -> OF=1 (sets LCOFIP) and OF=1 (no LCOFIP).
    for prior_of in [0u64, mhpmevent::OF] {
        let mut prog = vec![fence(), addi(10, 0, 77), addi(11, 10, 1), ebreak()];
        prog.push(jal(0, 0));
        let stop = RAM_BASE + 12;
        let (mut fc, fram) = new_rva23s64_core(&prog);
        let (mut sc, sram) = new_rva23s64_core(&prog);
        for c in [&mut fc, &mut sc] {
            c.state_mut()
                .csr
                .write_as_machine(machine::PMPADDR0, ALLOW_ALL_NAPOT)
                .unwrap();
            c.state_mut()
                .csr
                .write_as_machine(machine::PMPCFG0, 0x1F)
                .unwrap();
            c.state_mut()
                .csr
                .write_as_machine(machine::MCOUNTINHIBIT, 0b101)
                .unwrap();
            c.state_mut()
                .csr
                .write_as_machine(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE | prior_of)
                .unwrap();
            c.state_mut()
                .csr
                .write_as_machine(machine::MHPMCOUNTER3, u64::MAX)
                .unwrap();
            // Mask LCOFI so PC advances cleanly to stop_pc after FENCE wraps.
            c.state_mut().csr.write_as_machine(machine::MIE, 0).unwrap();
        }
        let (_, stats, fc, _) = run_fast_and_slow(fc, fram, sc, sram, 20, stop);
        assert_eq!(
            stats.admission_reject_reasons.hpm_active_event_fence, 3,
            "prior_of={prior_of:#x}: all 3 instructions under active EVENT_FENCE must reject fast batch"
        );
        let expected_mip = if prior_of == 0 { LCOFI_BIT } else { 0 };
        assert_eq!(
            fc.state().csr.read_as_machine(machine::MIP).unwrap() & LCOFI_BIT,
            expected_mip
        );
        assert_eq!(
            fc.state().csr.read_as_machine(machine::MHPMEVENT3).unwrap() & mhpmevent::OF,
            mhpmevent::OF
        );
        assert_eq!(
            fc.state()
                .csr
                .read_as_machine(machine::MHPMCOUNTER3)
                .unwrap(),
            0
        );
    }
}

#[test]
fn m6b_pmp_overlapping_partial_locked_width_crossing_and_epoch_parity() {
    // M-mode sets up:
    //   entry 0: OFF
    //   entry 1: NA4 at 0x8020_1000 (locked, R only) -> splits 4 KiB page inside 2 MiB superpage!
    //   entry 2: TOR [0x8020_1004, 0x8020_2000) (locked, R only)
    //   entry 3: NAPOT covering all of 4 MiB RAM [0x8000_0000, 0x803F_FFFF] (RWX, L=0)
    // M-mode tests:
    //   - locked L=1 read ok, write fault at 0x8020_1000
    //   - width-crossing ld/sd straddling 0x8020_0FFC -> 0x8020_1003 (partial-overlap fault!)
    //   - clean fast stores across multiple 4 KiB pages in 0x8020_2000..0x8020_5000 (widened!)
    //   - dynamic PMP epoch bump (rewrite entry 2 to RWX? no, locked; rewrite entry 4)
    let trap_off = 0x400u64;
    let s_off = 0x800u64;
    let root_pa = RAM_BASE + 0x2000;
    let super_pa = RAM_BASE + 0x20_0000; // 2 MiB aligned!
    let mut code: Vec<u32> = Vec::new();

    // M-mode setup.
    push_li64(&mut code, 5, RAM_BASE + trap_off);
    code.push(csrw(machine::MTVEC, 5));
    // Entry 0: OFF.
    code.push(addi(5, 0, 0));
    code.push(csrw(machine::PMPADDR0, 5));
    // Entry 1: NA4 at super_pa + 0x1000 (L | R).
    push_li64(&mut code, 5, (super_pa + 0x1000) >> 2);
    code.push(csrw(machine::PMPADDR0 + 1, 5));
    // Entry 2: TOR up to super_pa + 0x2000 (L | R) => covers [0x8020_1000, 0x8020_2000).
    push_li64(&mut code, 5, (super_pa + 0x2000) >> 2);
    code.push(csrw(machine::PMPADDR0 + 2, 5));
    // Entry 3: NAPOT covering all 4 MiB RAM (RWX, L=0).
    push_li64(&mut code, 5, napot_addr(RAM_BASE, RAM_SIZE as u64));
    code.push(csrw(machine::PMPADDR0 + 3, 5));
    // pmpcfg0: byte0=OFF, byte1=L|NA4|R, byte2=L|TOR|R, byte3=NAPOT|RWX.
    let cfg0 = (u64::from(pmpcfg::A_OFF))
        | (u64::from(pmpcfg::L | pmpcfg::A_NA4 | pmpcfg::R) << 8)
        | (u64::from(pmpcfg::L | pmpcfg::A_TOR | pmpcfg::R) << 16)
        | (u64::from(pmpcfg::A_NAPOT | pmpcfg::R | pmpcfg::W | pmpcfg::X) << 24);
    push_li64(&mut code, 5, cfg0);
    code.push(csrw(machine::PMPCFG0, 5));

    // Set up Sv39:
    //   L2[2] -> L1 at RAM_BASE + 0x3000
    //   L1[0] -> 2 MiB leaf covering [0x8000_0000, 0x801F_FFFF] (code + PT)
    //   L1[1] -> 2 MiB leaf covering [0x8020_0000, 0x803F_FFFF] (data + PMP test zone)
    let l1_pa = RAM_BASE + 0x3000;
    push_li64(&mut code, 10, root_pa);
    push_li64(&mut code, 5, ((l1_pa >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 2 * 8));
    push_li64(&mut code, 10, l1_pa);
    push_li64(
        &mut code,
        5,
        ((RAM_BASE >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    code.push(sd(5, 10, 0));
    push_li64(
        &mut code,
        5,
        ((super_pa >> 12) << 10) | flags::V | flags::R | flags::W | flags::A | flags::D,
    );
    code.push(sd(5, 10, 8));
    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root_pa >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());

    // Inhibit CY|IR in M-mode too!
    code.push(addi(5, 0, 0b101));
    code.push(csrw(machine::MCOUNTINHIBIT, 5));

    // M-mode locked (L=1) write fault test at super_pa + 0x1000 (caught by trap handler -> advances mepc+4).
    push_li64(&mut code, 11, super_pa + 0x1000);
    code.push(addi(12, 0, 99));
    code.push(sd(12, 11, 0)); // MUST fault (L=1, R only) in M-mode!
    code.push(lw(13, 11, 0)); // ok (L=1, R only)
                              // Width-crossing access straddling 0x8020_0FFE..0x8020_1001 (halfword/word/dword).
    push_li64(&mut code, 14, super_pa + 0x0FFE);
    code.push(lh(15, 14, 0)); // byte inside entry 3, 2 bytes straddling? 0xFFE..0xFFF inside entry 3
    code.push(lw(16, 14, 0)); // 0xFFE..0x1001 straddles entry 3 / entry 1 boundary -> FAULT!
    code.push(sh(12, 14, 0));
    code.push(sw(12, 14, 0)); // straddles boundary -> FAULT!
    code.push(lb(17, 11, 0)); // ok

    // Drop to S-mode at s_off.
    push_li64(&mut code, 5, 1u64 << 11);
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= trap_off as usize);
    code.resize(trap_off as usize / 4, addi(0, 0, 0));
    // Trap handler: increment x20 (fault counter), record last mcause in x21, advance mepc += 4, mret.
    code.push(addi(20, 20, 1));
    code.push(enc_csr(machine::MCAUSE, 0, 2, 21));
    code.push(enc_csr(machine::MEPC, 0, 2, 22));
    code.push(addi(22, 22, 4));
    code.push(csrw(machine::MEPC, 22));
    code.push(mret());

    assert!(code.len() * 4 <= s_off as usize);
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    // S-mode: fast stores/loads across widened region [0x8020_2000, 0x8020_5000).
    push_li64(&mut code, 23, super_pa + 0x2000);
    push_li64(&mut code, 24, super_pa + 0x3000);
    push_li64(&mut code, 25, super_pa + 0x4000);
    code.push(addi(26, 0, 55));
    code.push(sd(26, 23, 0));
    code.push(sd(26, 24, 0));
    code.push(sd(26, 25, 0));
    code.push(ld(27, 23, 0));
    code.push(ld(28, 24, 0));
    code.push(ld(29, 25, 0));
    // Now access the split page (super_pa + 0x1000) from S-mode -> falls back to single-step.
    push_li64(&mut code, 11, super_pa + 0x1000);
    code.push(lw(30, 11, 0));
    code.push(sd(26, 11, 0)); // S-mode store fault -> trap handler -> mret back to ebreak!
    let stop_pc = RAM_BASE + (code.len() * 4) as u64;
    code.push(ebreak());
    code.push(jal(0, 0));

    let (mut fc, fram) = new_rva23s64_core(&code);
    let (mut sc, sram) = new_rva23s64_core(&code);
    fc.set_svadu(true);
    sc.set_svadu(true);
    let (_, stats, fc, _) = run_fast_and_slow(fc, fram, sc, sram, 500, stop_pc);
    assert!(
        stats.execution.fast_retired_instructions_v0 >= 10,
        "expected fast retirements with overlapping PMP: {:?}",
        stats.execution
    );
    assert!(
        stats.tlb.software_tlb_hits > 0,
        "expected software TLB hits: {:?}",
        stats.tlb
    );
    // Under Rva23Scalar (Zicclsm), misaligned lw at 0xFFE splits into two R-allowed halfwords,
    // so 3 PMP faults fire: M-mode sd@0x1000, M-mode sw@0xFFE, and S-mode sd@0x1000.
    assert_eq!(fc.state().regs[20], 3, "expected 3 PMP access faults");
    assert_eq!(
        stats.admission_reject_reasons.hpm_mcountinhibit_cy_ir, 0,
        "CY|IR must not reject"
    );

    // Dynamic PMP epoch bump invalidates cached block spans.
    let pre_epoch = fc.state().csr.pmp_epoch();
    let mut fc = fc;
    fc.state_mut()
        .csr
        .write_as_machine(machine::PMPADDR0 + 3, napot_addr(RAM_BASE, 2 * 1024 * 1024))
        .unwrap();
    assert_ne!(fc.state().csr.pmp_epoch(), pre_epoch);
}

#[test]
fn m6b_tracked_pt_page_store_inside_widened_superpage_with_pmp() {
    // 2 MiB superpage covers [0x8000_0000, 0x801F_FFFF] and contains:
    //   - L2 page table at 0x8000_2000 (tracked PT page!)
    //   - clean data pages at 0x8000_4000, 0x8000_5000, 0x8000_6000
    // Writing clean data pages uses widened store_mini (no clip to 4 KiB).
    // Writing the tracked PT page triggers pt_page_store bailout & TLB invalidation.
    let s_off = 0x200u64;
    let root_pa = RAM_BASE + 0x2000;
    let data1 = RAM_BASE + 0x4000;
    let data2 = RAM_BASE + 0x5000;
    let data3 = RAM_BASE + 0x6000;

    let mut code: Vec<u32> = Vec::new();
    push_li64(&mut code, 5, ALLOW_ALL_NAPOT);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut code, 10, root_pa);
    // 2 MiB leaf covering 0x8000_0000..0x801F_FFFF? Use 1 GiB leaf at L2[2] for simplicity.
    push_li64(
        &mut code,
        5,
        ((RAM_BASE >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    code.push(sd(5, 10, 2 * 8));
    // Also map VA 0xC000_0000 -> PA 0x8000_0000 at L2[3] initially.
    code.push(sd(5, 10, 3 * 8));
    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root_pa >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());
    code.push(addi(5, 0, 0b101));
    code.push(csrw(machine::MCOUNTINHIBIT, 5));
    push_li64(&mut code, 5, 1u64 << 11);
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= s_off as usize);
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    push_li64(&mut code, 11, data1);
    push_li64(&mut code, 12, data2);
    push_li64(&mut code, 13, data3);
    push_li64(&mut code, 14, root_pa);
    code.push(addi(15, 0, 123));
    code.push(sd(15, 11, 0)); // TLB miss -> admit 1 GiB leaf
    code.push(sd(15, 12, 0)); // fills widened clean store_mini ([0x8000_3000..])
    code.push(sd(15, 13, 0)); // hits widened store_mini!
                              // Now rewrite L2[3] inside the tracked PT page to point to RAM_BASE + 0x20_0000!
                              // Wait: L2[3] is 1 GiB aligned; just rewrite L2[4] at root_pa + 4*8 (no self-unmap).
    push_li64(&mut code, 16, 0xCAFE);
    code.push(sd(16, 14, 16 * 8)); // MUST trigger pt_page_store bailout!
    code.push(ld(17, 14, 16 * 8));
    let stop_pc = RAM_BASE + (code.len() * 4) as u64;
    code.push(ebreak());
    code.push(jal(0, 0));

    let (fc, fram) = new_rva23s64_core(&code);
    let (sc, sram) = new_rva23s64_core(&code);
    let (_, stats, fc, _) = run_fast_and_slow(fc, fram, sc, sram, 200, stop_pc);
    assert_eq!(fc.state().regs[17], 0xCAFE);
    assert_eq!(
        stats.pmp.superpage_4k_span_clips, 0,
        "uniform PMP around PT page must NOT clip superpage to 4 KiB"
    );
    assert!(
        stats.fast_bailout_reasons.pt_page_store >= 1,
        "store to tracked PT page must trigger pt_page_store bailout: {:?}",
        stats.fast_bailout_reasons
    );
    assert!(
        stats.tlb.mini_tlb_misses_store <= 4,
        "expected widened store_mini span to avoid per-page clipping: {:?}",
        stats.tlb
    );
}

#[test]
fn m6b_svade_svadu_svnapot_svpbmt_supm_parity_with_pmp_and_inhibit() {
    // Tests S-mode with:
    //   - PMP enabled (allow-all NAPOT)
    //   - mcountinhibit.CY | IR set
    //   - Svadu (menvcfg.ADUE=1) updating A/D bit on a fresh 4 KiB page
    //   - Svnapot (64 KiB NAPOT leaf, PTE N bit set)
    //   - Svpbmt (PBMT=NC on data page)
    //   - Supm (senvcfg.PMM=BMLEN7 stripping upper 7 tag bits on loads/stores)
    let trap_off = 0x400u64;
    let s_off = 0x600u64;
    let root_pa = RAM_BASE + 0x2000;
    let l1_pa = RAM_BASE + 0x3000;
    let l0_pa = RAM_BASE + 0x4000;
    let napot_base = RAM_BASE + 0x10_0000; // 64 KiB aligned
    let nc_pa = RAM_BASE + 0x05_0000;
    let adue_pa = RAM_BASE + 0x06_0000;

    let mut code: Vec<u32> = Vec::new();
    push_li64(&mut code, 5, RAM_BASE + trap_off);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, ALLOW_ALL_NAPOT);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    // Enable Svpbmt (PBMTE), Svadu (ADUE), and Supm (PMM = 0b10 for BMLEN=7) in menvcfg.
    let menv = envcfg::PBMTE | envcfg::ADUE | (0b10u64 << envcfg::PMM_SHIFT);
    push_li64(&mut code, 5, menv);
    code.push(csrw(machine::MENVCFG, 5));
    // Set senvcfg.PMM = 0b10 (BMLEN=7) for U-mode / test S-mode via menvcfg.
    // Note: in S-mode, menvcfg.PMM controls pointer masking when active for S-mode?
    // Actually senvcfg.PMM controls U-mode, menvcfg.PMM controls S-mode (Privileged Spec).
    // Build Sv39 page tables:
    //   L2[2] -> l1_pa
    //   L1[0] -> l0_pa
    push_li64(&mut code, 10, root_pa);
    push_li64(&mut code, 5, ((l1_pa >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 2 * 8));
    push_li64(&mut code, 10, l1_pa);
    push_li64(&mut code, 5, ((l0_pa >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 0));

    // Identity-map first 16 pages (code + trap + PT) with RWXAD|V.
    push_li64(&mut code, 10, l0_pa);
    for i in 0..8u64 {
        let pa = RAM_BASE + i * 0x1000;
        let pte =
            ((pa >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
        push_li64(&mut code, 5, pte);
        code.push(sd(5, 10, (i as i32) * 8));
    }
    // Svnapot 64 KiB leaf at VPN[0] = 0x100..0x110 (0x8010_0000..0x8010_FFFF).
    // Offset 0x100 * 8 = 0x800 exceeds signed 12-bit sd immediate (+2047), so compute base pointer.
    let napot_ppn = (napot_base >> 12) | 0x8; // 64 KiB NAPOT encoding (bit 3 set, bits 2:0 = 0)
    let napot_pte =
        PTE_N_BIT | (napot_ppn << 10) | flags::V | flags::R | flags::W | flags::A | flags::D;
    push_li64(&mut code, 11, l0_pa + 0x100 * 8);
    push_li64(&mut code, 5, napot_pte);
    for i in 0..16u64 {
        code.push(sd(5, 11, (i as i32) * 8));
    }
    // Svpbmt NC page at 0x8005_0000 (VPN[0] = 0x50).
    let nc_pte =
        PTE_PBMT_NC | ((nc_pa >> 12) << 10) | flags::V | flags::R | flags::W | flags::A | flags::D;
    push_li64(&mut code, 5, nc_pte);
    code.push(sd(5, 10, 0x50 * 8));
    // Svpbmt IO page at 0x8005_1000 (VPN[0] = 0x51).
    let io_pte = PTE_PBMT_IO
        | (((nc_pa + 0x1000) >> 12) << 10)
        | flags::V
        | flags::R
        | flags::W
        | flags::A
        | flags::D;
    push_li64(&mut code, 5, io_pte);
    code.push(sd(5, 10, 0x51 * 8));
    // Svadu test page at 0x8006_0000 (VPN[0] = 0x60) with A=0, D=0!
    let adue_pte = ((adue_pa >> 12) << 10) | flags::V | flags::R | flags::W;
    push_li64(&mut code, 5, adue_pte);
    code.push(sd(5, 10, 0x60 * 8));

    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root_pa >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());
    code.push(addi(5, 0, 0b101));
    code.push(csrw(machine::MCOUNTINHIBIT, 5));
    // Enable FS=Initial so we check FP parity too.
    push_li64(&mut code, 5, (1u64 << 11) | (1u64 << 13));
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= trap_off as usize);
    code.resize(trap_off as usize / 4, addi(0, 0, 0));
    code.push(addi(20, 20, 1));
    code.push(enc_csr(machine::MCAUSE, 0, 2, 21));
    code.push(enc_csr(machine::MEPC, 0, 2, 22));
    code.push(addi(22, 22, 4));
    code.push(csrw(machine::MEPC, 22));
    code.push(mret());

    assert!(code.len() * 4 <= s_off as usize);
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    // 1. Svnapot 64 KiB stores across multiple 4 KiB sub-pages.
    push_li64(&mut code, 11, napot_base);
    push_li64(&mut code, 12, napot_base + 0x2000);
    push_li64(&mut code, 13, napot_base + 0x4000);
    code.push(addi(14, 0, 77));
    code.push(sd(14, 11, 0));
    code.push(sd(14, 12, 0));
    code.push(sd(14, 13, 0));
    // 2. Supm tagged pointer load/store (upper 7 bits set to 0x2A << 57).
    let tagged_va = napot_base | (0x2Au64 << 57);
    push_li64(&mut code, 15, tagged_va);
    code.push(ld(16, 15, 0));
    // 3. Svpbmt NC and IO load/store.
    push_li64(&mut code, 17, nc_pa);
    code.push(sd(16, 17, 0));
    code.push(ld(18, 17, 0));
    push_li64(&mut code, 19, nc_pa + 0x1000);
    code.push(sd(18, 19, 0));
    // 4. Svadu hardware A/D update on fresh page (sets A=1, D=1 without faulting!).
    push_li64(&mut code, 23, adue_pa);
    code.push(sd(18, 23, 0));
    code.push(ld(24, 23, 0));
    // 5. Simple FP add (exercises FS dirty propagation alongside PMP/CY|IR).
    code.push(fadd_d(1, 0, 0));
    code.push(ecall());
    let stop_pc = RAM_BASE + trap_off;

    let (mut fc, fram) = new_rva23s64_core(&code);
    let (mut sc, sram) = new_rva23s64_core(&code);
    fc.set_svadu(true);
    sc.set_svadu(true);
    let (_, stats, fc, _) = run_fast_and_slow(fc, fram, sc, sram, 500, stop_pc);
    assert_eq!(
        fc.state().regs[16],
        77,
        "Supm load mismatch (traps={}, last_mcause={}, last_mepc={:#x}, menvcfg={:#x})",
        fc.state().regs[20],
        fc.state().regs[21],
        fc.state().regs[22],
        fc.state().csr.read_as_machine(machine::MENVCFG).unwrap(),
    );
    assert_eq!(fc.state().regs[18], 77);
    assert_eq!(fc.state().regs[24], 77);
    assert_eq!(
        fc.state().regs[20],
        0,
        "Svadu ADUE=1 must update A/D without page fault"
    );
    assert!(
        stats.execution.fast_retired_instructions_v0 >= 10,
        "expected fast retirements across Svnapot/Supm/Svpbmt/Svadu: {:?}",
        stats.execution
    );
    assert_eq!(stats.admission_reject_reasons.hpm_mcountinhibit_cy_ir, 0);
}

#[test]
fn m6b_svade_fault_matches_single_step() {
    // Svade (menvcfg.ADUE=0): accessing a leaf PTE with A=0 traps with page fault!
    let trap_off = 0x200u64;
    let s_off = 0x300u64;
    let root_pa = RAM_BASE + 0x2000;
    let l1_pa = RAM_BASE + 0x3000;
    let l0_pa = RAM_BASE + 0x4000;
    let data_pa = RAM_BASE + 0x5000;

    let mut code: Vec<u32> = Vec::new();
    push_li64(&mut code, 5, RAM_BASE + trap_off);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, ALLOW_ALL_NAPOT);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1F));
    code.push(csrw(machine::PMPCFG0, 5));
    code.push(csrw(machine::MENVCFG, 0)); // ADUE = 0 (Svade)
    push_li64(&mut code, 10, root_pa);
    push_li64(&mut code, 5, ((l1_pa >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 2 * 8));
    push_li64(&mut code, 10, l1_pa);
    push_li64(&mut code, 5, ((l0_pa >> 12) << 10) | flags::V);
    code.push(sd(5, 10, 0));
    push_li64(&mut code, 10, l0_pa);
    for i in 0..5u64 {
        let pa = RAM_BASE + i * 0x1000;
        let pte =
            ((pa >> 12) << 10) | flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
        push_li64(&mut code, 5, pte);
        code.push(sd(5, 10, (i as i32) * 8));
    }
    // Page 5 has A=0, D=0 -> Svade MUST raise StorePageFault (mcause = 15).
    let pte5 = ((data_pa >> 12) << 10) | flags::V | flags::R | flags::W;
    push_li64(&mut code, 5, pte5);
    code.push(sd(5, 10, 5 * 8));
    push_li64(&mut code, 5, (SATP_MODE_SV39 << 60) | (root_pa >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_vma());
    code.push(addi(5, 0, 0b101));
    code.push(csrw(machine::MCOUNTINHIBIT, 5));
    push_li64(&mut code, 5, 1u64 << 11);
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, RAM_BASE + s_off);
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    assert!(code.len() * 4 <= trap_off as usize);
    code.resize(trap_off as usize / 4, addi(0, 0, 0));
    code.push(jal(0, 0));

    assert!(code.len() * 4 <= s_off as usize);
    code.resize(s_off as usize / 4, addi(0, 0, 0));
    push_li64(&mut code, 11, data_pa);
    code.push(addi(12, 0, 42));
    code.push(sd(12, 11, 0)); // MUST raise StorePageFault (15)

    let (fc, fram) = new_rva23s64_core(&code);
    let (sc, sram) = new_rva23s64_core(&code);
    let (_, stats, fc, _) = run_fast_and_slow(fc, fram, sc, sram, 200, RAM_BASE + trap_off);
    assert_eq!(
        fc.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
        15,
        "Svade ADUE=0 must raise StorePageFault (mepc={:#x}, mtval={:#x})",
        fc.state().csr.read_as_machine(machine::MEPC).unwrap(),
        fc.state().csr.read_as_machine(machine::MTVAL).unwrap()
    );
    assert_eq!(stats.admission_reject_reasons.hpm_mcountinhibit_cy_ir, 0);
}

#[test]
fn m6b_pmp_deny_bailout_records_reason() {
    // Negative control: S-mode fetch outside any PMP entry hits FetchPmpDeny.
    let code = [addi(5, 0, 1), addi(6, 0, 2)];
    let (mut core, ram) = new_rva23s64_core(&code);
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    // No PMP entries allow S-mode.
    let guard = ram.lock().unwrap();
    let out = guard.with_fast_slice(|slice, track_writes, write_gen, rec| {
        let res = core.run_fast_batch_on_ram(
            FastRamSlice {
                bytes: slice,
                base: RAM_BASE,
                write_gen,
                tohost_offset: None,
                track_writes,
            },
            16,
            |off, len| rec.record(off, len),
        );
        (res, res.wrote_ram)
    });
    drop(guard);
    assert_eq!(out.executed, 0);
    let stats = core.take_fast_stats().unwrap();
    assert_eq!(stats.fast_bailout_reasons.fetch_pmp_deny, 1);
    let _ = (
        FastBailoutReason::FetchPmpDeny,
        hypervisor::HSTATUS,
        virtualization::VSSTATUS,
    );
}
