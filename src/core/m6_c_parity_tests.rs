//! Milestone 6-C (`V = 1` Hypervisor / KVM two-stage fast-path enablement)
//! full-state parity suite.
//!
//! Compares the entire RAM buffer, GPRs, FPRs, fcsr, strict CSR `Result`s
//! (including trap/GPF metadata `scause`/`vscause`/`stval`/`vstval`/`htval`/
//! `htinst`/`mtval2`/`mtinst`), privilege, virtualization state (`V`), retired
//! counters, and modeled time between fast-batch execution and single-step
//! execution across every M6-C contract item.

use super::fast::{FastBatchOutcome, FastRamSlice};
use super::fast_stats::AdmissionRejectReason;
use super::{PrivilegeMode, RiscvCore};
use crate::csr::{
    envcfg, hypervisor, machine, mstatus, pmpcfg, stateen, supervisor, virtualization,
    HGATP_MODE_SV39X4, HGATP_MODE_SV57X4, SATP_MODE_SV39,
};
use crate::isa::IsaProfile;
use crate::machine::PmpEntries;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::mmu::pte::flags;
use crate::physical::{NativeRamBackend, ValidatedPhysicalAccess};
use std::sync::{Arc, Mutex};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 16 * 1024 * 1024; // 16 MiB
const ALLOW_ALL_NAPOT: u64 = (1u64 << 54) - 1;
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
fn enc_b(off: i32, rs2: u32, rs1: u32, funct3: u32) -> u32 {
    let u = (off as u32) & 0x1FFF;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((u >> 1) & 0xF) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}
fn enc_csr(csr: u16, rs1: u32, funct3: u32, rd: u32) -> u32 {
    ((u32::from(csr) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x73
}
fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 0, rd, 0x13)
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, rd, 0x03)
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, rs2, rs1, 3, 0x23)
}
fn bne(rs1: u32, rs2: u32, off: i32) -> u32 {
    enc_b(off, rs2, rs1, 1)
}
fn jal(rd: u32, off: i32) -> u32 {
    enc_j(off, rd)
}
fn csrr(rd: u32, csr: u16) -> u32 {
    enc_csr(csr, 0, 2, rd)
}
fn fadd_d(rd: u32, rs1: u32, rs2: u32) -> u32 {
    enc_r(0x01, rs2, rs1, 7, rd, 0x53)
}
fn sret() -> u32 {
    0x1020_0073
}
fn ecall() -> u32 {
    0x0000_0073
}
fn ebreak() -> u32 {
    0x0010_0073
}
fn hfence_vvma(rs1: u32, rs2: u32) -> u32 {
    (0b0010001 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
fn hfence_gvma(rs1: u32, rs2: u32) -> u32 {
    (0b0110001 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
fn hinval_vvma(rs1: u32, rs2: u32) -> u32 {
    (0b0010011 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
fn hinval_gvma(rs1: u32, rs2: u32) -> u32 {
    (0b0110011 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}
fn sfence_w_inval() -> u32 {
    0x1800_0073
}
fn sfence_inval_ir() -> u32 {
    0x1810_0073
}
fn cbo_zero(rs1: u32) -> u32 {
    (0x004 << 20) | (rs1 << 15) | (2 << 12) | 0x0F
}
const VSETVLI_T0_X0_E8_M1: u32 = 0x0000_72D7;

fn new_h_core(ram_size: usize) -> (RiscvCore, Arc<Mutex<SimpleMemory>>) {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    let typed: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = mem.clone();
    let fetch = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), RAM_BASE, ram_size),
    )));
    let data = Arc::new(Mutex::new(ValidatedPhysicalAccess::new(
        NativeRamBackend::new(mem.clone(), RAM_BASE, ram_size),
    )));
    let mut core = RiscvCore::new_with_physical_ports(typed.clone(), typed, fetch, data);
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    core.set_pmp_entries(PmpEntries::Sixteen);
    core.set_hypervisor(true).unwrap();
    core.set_sscofpmf(true).unwrap();
    core.set_ssstateen(true).unwrap();
    core.set_pointer_masking(true);
    core.set_svnapot(true);
    core.set_svinval(true).unwrap();
    core.set_svade(true);
    core.set_svadu(true);
    core.set_ram_window(RAM_BASE, ram_size);
    core.set_physical_storage_alignment(RAM_BASE, ram_size);
    let write_gen = mem.lock().unwrap().write_generation_counter();
    core.enable_native_ram_tlb(write_gen, RAM_BASE, ram_size);
    core.reset(RAM_BASE, 0);
    core.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
    core.state_mut()
        .csr
        .write_as_machine(machine::PMPADDR0, ALLOW_ALL_NAPOT)
        .unwrap();
    core.state_mut()
        .csr
        .write_as_machine(machine::PMPCFG0, 0x1F)
        .unwrap();
    (core, mem)
}

fn write_u64(mem: &Arc<Mutex<SimpleMemory>>, paddr: u64, val: u64) {
    let off = paddr - RAM_BASE;
    let mut g = mem.lock().unwrap();
    for (i, b) in val.to_le_bytes().into_iter().enumerate() {
        g.write_byte(off + i as u64, b).unwrap();
    }
}

fn read_u64(mem: &Arc<Mutex<SimpleMemory>>, paddr: u64) -> u64 {
    let off = paddr - RAM_BASE;
    let g = mem.lock().unwrap();
    let mut buf = [0u8; 8];
    for (i, slot) in buf.iter_mut().enumerate() {
        *slot = g.read_byte(off + i as u64).unwrap();
    }
    u64::from_le_bytes(buf)
}

fn write_words(mem: &Arc<Mutex<SimpleMemory>>, paddr: u64, words: &[u32]) {
    let off = paddr - RAM_BASE;
    let mut g = mem.lock().unwrap();
    for (i, w) in words.iter().enumerate() {
        g.write_word(off + (i as u64) * 4, *w).unwrap();
    }
}

fn make_pte(ppn: u64, perm: u64) -> u64 {
    (ppn << 10) | perm | flags::V
}

fn run_fast_batch_raw(
    core: &mut RiscvCore,
    mem: &Arc<Mutex<SimpleMemory>>,
    max_steps: u64,
) -> FastBatchOutcome {
    let (outcome, pre_gen) = mem
        .lock()
        .unwrap()
        .with_fast_slice(|slice, track, wgen, rec| {
            let out = core.run_fast_batch_on_ram(
                FastRamSlice {
                    bytes: slice,
                    base: RAM_BASE,
                    write_gen: wgen,
                    tohost_offset: None,
                    track_writes: track,
                },
                max_steps,
                |off, len| rec.record(off, len),
            );
            ((out, wgen), out.wrote_ram)
        });
    if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
        core.tlb_advance_ram_write_gen(pre_gen, pre_gen.wrapping_add(1));
    }
    outcome
}

fn run_step_fast(core: &mut RiscvCore, mem: &Arc<Mutex<SimpleMemory>>, max_steps: u64) -> u64 {
    if core.can_run_fast_batch() {
        let outcome = run_fast_batch_raw(core, mem, max_steps);
        if outcome.executed == 0 && core.take_fast_fp_retry() {
            let outcome2 = run_fast_batch_raw(core, mem, max_steps);
            if outcome2.executed > 0 {
                let v = core.state().virtualized;
                if let Some(s) = core.fast_stats_mut() {
                    s.record_fast_retired(outcome2.executed, v, max_steps);
                }
                return outcome2.executed;
            }
        }
        if outcome.executed > 0 {
            let v = core.state().virtualized;
            if let Some(s) = core.fast_stats_mut() {
                s.record_fast_retired(outcome.executed, v, max_steps);
            }
            return outcome.executed;
        }
    }
    let _ = core.step_outcome();
    1
}

fn assert_cores_equal(
    label: &str,
    fast: &RiscvCore,
    fram: &Arc<Mutex<SimpleMemory>>,
    ss: &RiscvCore,
    sram: &Arc<Mutex<SimpleMemory>>,
) {
    assert_eq!(fast.state().pc, ss.state().pc, "{label}: pc mismatch");
    assert_eq!(
        fast.state().privilege,
        ss.state().privilege,
        "{label}: privilege mismatch"
    );
    assert_eq!(
        fast.state().virtualized,
        ss.state().virtualized,
        "{label}: virtualized (V) mismatch"
    );
    assert_eq!(fast.state().regs, ss.state().regs, "{label}: GPR mismatch");
    for i in 0..32 {
        assert_eq!(
            fast.state().fpr.read(i).bits(),
            ss.state().fpr.read(i).bits(),
            "{label}: FPR f{i} mismatch"
        );
    }
    assert_eq!(
        fast.state().fcsr.read(),
        ss.state().fcsr.read(),
        "{label}: fcsr mismatch"
    );
    for csr in [
        machine::MSTATUS,
        machine::MCAUSE,
        machine::MTVAL,
        machine::MTVAL2,
        machine::MTINST,
        machine::MEPC,
        machine::MINSTRET,
        machine::MCYCLE,
        hypervisor::HSTATUS,
        hypervisor::HGATP,
        hypervisor::HIDELEG,
        hypervisor::HEDELEG,
        hypervisor::HVIP,
        hypervisor::HTIMEDELTA,
        hypervisor::HENVCFG,
        hypervisor::HTVAL,
        hypervisor::HTINST,
        virtualization::VSSTATUS,
        virtualization::VSCAUSE,
        virtualization::VSTVAL,
        virtualization::VSEPC,
        virtualization::VSATP,
        virtualization::VSTIMECMP,
        supervisor::SCAUSE,
        supervisor::STVAL,
        supervisor::SEPC,
    ] {
        let fv = fast.state().csr.read_as_machine(csr);
        let sv = ss.state().csr.read_as_machine(csr);
        assert_eq!(
            fv, sv,
            "{label}: CSR {csr:#x} Result mismatch ({fv:?} vs {sv:?})"
        );
    }
    fram.lock().unwrap().with_fast_slice(|fslice, _, _, _| {
        sram.lock().unwrap().with_fast_slice(|sslice, _, _, _| {
            assert_eq!(fslice.len(), sslice.len(), "{label}: RAM size mismatch");
            if fslice != sslice {
                let off = fslice
                    .iter()
                    .zip(sslice.iter())
                    .position(|(a, b)| a != b)
                    .unwrap();
                panic!(
                    "{label}: full RAM mismatch at offset {off:#x} (fast={:#x} vs ss={:#x})",
                    fslice[off], sslice[off]
                );
            }
            ((), false)
        });
        ((), false)
    });
}

/// Builds a 16 KiB-aligned Sv39x4 G-stage root table mapping `gpa_base` (2 MiB superpage)
/// -> `hpa_base` with `perm`.
fn install_gstage_2m(mem: &Arc<Mutex<SimpleMemory>>, root_pa: u64, gpa: u64, hpa: u64, perm: u64) {
    let l1_pa = root_pa + 0x4000;
    let vpn2 = (gpa >> 30) & 0x7FF;
    let vpn1 = (gpa >> 21) & 0x1FF;
    write_u64(mem, root_pa + vpn2 * 8, make_pte(l1_pa >> 12, 0));
    write_u64(
        mem,
        l1_pa + vpn1 * 8,
        make_pte(hpa >> 12, perm | flags::A | flags::D),
    );
}

/// Builds a 16 KiB-aligned Sv57x4 G-stage table hierarchy mapping `gpa` (2 MiB superpage)
/// -> `hpa` with `perm`.
fn install_gstage_sv57x4_2m(
    mem: &Arc<Mutex<SimpleMemory>>,
    l4_pa: u64,
    gpa: u64,
    hpa: u64,
    perm: u64,
) {
    let l3_pa = l4_pa + 0x4000;
    let l2_pa = l4_pa + 0x5000;
    let l1_pa = l4_pa + 0x6000;
    write_u64(
        mem,
        l4_pa + (((gpa >> 48) & 0x7FF) * 8),
        make_pte(l3_pa >> 12, 0),
    );
    write_u64(
        mem,
        l3_pa + (((gpa >> 39) & 0x1FF) * 8),
        make_pte(l2_pa >> 12, 0),
    );
    write_u64(
        mem,
        l2_pa + (((gpa >> 30) & 0x1FF) * 8),
        make_pte(l1_pa >> 12, 0),
    );
    write_u64(
        mem,
        l1_pa + (((gpa >> 21) & 0x1FF) * 8),
        make_pte(hpa >> 12, perm | flags::A | flags::D),
    );
}

/// Builds an Sv39 3-level VS-stage mapping for one 4 KiB page (`va -> gpa`) using
/// the three 4 KiB pages starting at `vs_root_hpa` (addressed as `vs_root_gpa` in PTEs).
fn install_vs_4k(
    mem: &Arc<Mutex<SimpleMemory>>,
    vs_root_hpa: u64,
    vs_root_gpa: u64,
    va: u64,
    gpa: u64,
    perm: u64,
    ad_bits: u64,
) {
    let l1_hpa = vs_root_hpa + 0x1000;
    let l0_hpa = vs_root_hpa + 0x2000;
    let l1_gpa = vs_root_gpa + 0x1000;
    let l0_gpa = vs_root_gpa + 0x2000;
    let vpn2 = (va >> 30) & 0x1FF;
    let vpn1 = (va >> 21) & 0x1FF;
    let vpn0 = (va >> 12) & 0x1FF;
    write_u64(mem, vs_root_hpa + vpn2 * 8, make_pte(l1_gpa >> 12, 0));
    write_u64(mem, l1_hpa + vpn1 * 8, make_pte(l0_gpa >> 12, 0));
    write_u64(mem, l0_hpa + vpn0 * 8, make_pte(gpa >> 12, perm | ad_bits));
}

fn enter_v1(core: &mut RiscvCore, priv_mode: PrivilegeMode, pc: u64, vsatp: u64, hgatp: u64) {
    core.state_mut()
        .csr
        .write_as_machine(hypervisor::HGATP, hgatp)
        .unwrap();
    core.state_mut()
        .csr
        .write_as_machine(virtualization::VSATP, vsatp)
        .unwrap();
    core.state_mut().privilege = priv_mode;
    core.state_mut().csr.set_privilege(priv_mode);
    core.state_mut().virtualized = true;
    core.state_mut().csr.set_virtualized(true);
    core.state_mut().pc = pc;
}

fn run_until_stop(
    fast: &mut RiscvCore,
    fram: &Arc<Mutex<SimpleMemory>>,
    ss: &mut RiscvCore,
    _sram: &Arc<Mutex<SimpleMemory>>,
    max_turns: u64,
    stop_fn: impl Fn(&RiscvCore) -> bool,
) -> u64 {
    let mut turns = 0u64;
    while turns < max_turns && !stop_fn(fast) {
        let step = run_step_fast(fast, fram, 64);
        for _ in 0..step {
            let _ = ss.step_outcome();
        }
        turns += step;
    }
    turns
}

#[test]
fn parity_all_four_vsatp_hgatp_combinations_and_pointer_mask_extension() {
    let g_root = RAM_BASE + 0x0010_0000; // 16 KiB aligned
    let vs_root_gpa = 0x0020_0000u64;
    let vs_root_hpa = RAM_BASE + 0x0020_0000;
    let code_gpa = 0x0020_4000u64;
    let data_gpa = 0x0020_5000u64;
    let code_hpa = RAM_BASE + 0x0020_4000;
    let data_hpa = RAM_BASE + 0x0020_5000;
    let high_gpa_base = 0x0100_0000_8000_0000u64; // bit 56 == 1!
    let high_data_gpa = 0x0100_0000_8000_1000u64;
    assert_ne!((high_data_gpa >> 56) & 1, 0, "bit 56 must be set");

    let prog = [
        sd(11, 10, 0),
        ld(12, 10, 0),
        addi(13, 13, 1),
        addi(14, 0, 8),
        bne(13, 14, -16),
        ebreak(),
    ];

    let hgatp_sv39x4 = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);
    let hgatp_sv57x4 = (HGATP_MODE_SV57X4 << 60) | (3u64 << 44) | (g_root >> 12);
    let vsatp_sv39 = (SATP_MODE_SV39 << 60) | (2u64 << 44) | (vs_root_gpa >> 12);
    let rwxu = flags::R | flags::W | flags::X | flags::U;

    let cases = [
        (
            "bare_bare",
            0u64,
            0u64,
            code_hpa,
            data_hpa,
            0xAA00_0000_0000_0000u64 | data_hpa,
            false,
            false,
        ),
        (
            "bare_sv39x4",
            0u64,
            hgatp_sv39x4,
            code_gpa,
            data_hpa,
            0xAA00_0000_0000_0000u64 | data_gpa,
            true,
            false,
        ),
        // Discriminating Bare + Sv57x4 test: bit 56 == 1 with PMLEN=7.
        // Zero-extension (data_vs_paged == false) produces 0x0100_0000_8000_1000 (valid);
        // sign-extension (data_translated == true) produces 0xFF00_0000_8000_1000 (faults!).
        (
            "bare_sv57x4_high_gpa",
            0u64,
            hgatp_sv57x4,
            high_gpa_base,
            RAM_BASE + 0x0020_1000,
            0xFE00_0000_0000_0000u64 | high_data_gpa,
            true,
            true,
        ),
        (
            "sv39_bare",
            vsatp_sv39,
            0u64,
            0xFFFF_FFFF_C000_0000u64,
            data_hpa,
            0x55FF_FFFF_C000_1000u64,
            true,
            false,
        ),
        (
            "sv39_sv39x4",
            vsatp_sv39,
            hgatp_sv39x4,
            0xFFFF_FFFF_C000_0000u64,
            data_hpa,
            0x55FF_FFFF_C000_1000u64,
            true,
            false,
        ),
    ];

    for (name, vsatp, hgatp, entry_pc, expected_data_hpa, tagged_ptr, expect_tlb_hits, is_sv57) in
        cases
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();

        for mem in [&fram, &sram] {
            if is_sv57 {
                write_words(mem, RAM_BASE + 0x0020_0000, &prog);
                install_gstage_sv57x4_2m(mem, g_root, high_gpa_base, RAM_BASE + 0x0020_0000, rwxu);
            } else {
                write_words(mem, code_hpa, &prog);
                if hgatp != 0 {
                    install_gstage_2m(mem, g_root, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
                }
            }
            if vsatp != 0 {
                let rwx = flags::R | flags::W | flags::X;
                let pte_root_addr = if hgatp != 0 { vs_root_gpa } else { vs_root_hpa };
                let code_target = if hgatp != 0 { code_gpa } else { code_hpa };
                let data_target = if hgatp != 0 { data_gpa } else { data_hpa };
                write_u64(
                    mem,
                    vs_root_hpa + (((entry_pc >> 30) & 0x1FF) * 8),
                    make_pte((pte_root_addr + 0x1000) >> 12, 0),
                );
                write_u64(
                    mem,
                    vs_root_hpa + 0x1000 + (((entry_pc >> 21) & 0x1FF) * 8),
                    make_pte((pte_root_addr + 0x2000) >> 12, 0),
                );
                write_u64(
                    mem,
                    vs_root_hpa + 0x2000 + (((entry_pc >> 12) & 0x1FF) * 8),
                    make_pte(code_target >> 12, rwx | flags::A | flags::D),
                );
                write_u64(
                    mem,
                    vs_root_hpa + 0x2000 + ((((entry_pc + 0x1000) >> 12) & 0x1FF) * 8),
                    make_pte(data_target >> 12, rwx | flags::A | flags::D),
                );
            }
            write_words(mem, RAM_BASE + 0x0040_0000, &[jal(0, 0)]);
        }

        let pmm7 = 2u64 << envcfg::PMM_SHIFT;
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(
                    machine::MENVCFG,
                    envcfg::ADUE | envcfg::PBMTE | envcfg::STCE | pmm7,
                )
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(hypervisor::HENVCFG, pmm7)
                .unwrap();
            let effective_vsatp = if vsatp != 0 && hgatp == 0 {
                (SATP_MODE_SV39 << 60) | (2u64 << 44) | (vs_root_hpa >> 12)
            } else {
                vsatp
            };
            enter_v1(
                core,
                PrivilegeMode::Supervisor,
                entry_pc,
                effective_vsatp,
                hgatp,
            );
            core.state_mut().regs[10] = tagged_ptr;
            core.state_mut().regs[11] = 0x1234_5678_9ABC_DEF0;
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0040_0000)
                .unwrap();
        }

        let stop_pc = RAM_BASE + 0x0040_0000;
        let turns = run_until_stop(&mut fast, &fram, &mut ss, &sram, 500, |c| {
            c.state().pc == stop_pc
        });
        assert_eq!(
            fast.state().pc,
            stop_pc,
            "{name}: did not reach trap handler in {turns} turns"
        );
        assert_eq!(
            fast.state().regs[12],
            0x1234_5678_9ABC_DEF0,
            "{name}: tagged load value mismatch"
        );
        assert_eq!(
            read_u64(&fram, expected_data_hpa),
            0x1234_5678_9ABC_DEF0,
            "{name}: target RAM not written"
        );
        assert_cores_equal(name, &fast, &fram, &ss, &sram);

        let stats = fast.take_fast_stats().unwrap();
        assert!(
            stats.execution.fast_retired_instructions_v1 >= 30,
            "{name}: expected nonzero V=1 fast retirements, got {}",
            stats.execution.fast_retired_instructions_v1
        );
        assert_eq!(
            stats.admission_reject_reasons.virtualized, 0,
            "{name}: Virtualized reject must be 0"
        );
        if expect_tlb_hits {
            assert!(
                stats.tlb.software_tlb_hits > 0,
                "{name}: expected software_tlb_hits > 0"
            );
        } else {
            assert_eq!(
                stats.tlb.software_tlb_hits, 0,
                "{name}: bare_bare must not touch software TLB"
            );
        }
    }
}

#[test]
fn parity_reused_vmid_asid_and_vs_vu_transitions_and_mprv_mpv_exclusion() {
    let g_root_a = RAM_BASE + 0x0010_0000;
    let g_root_b = RAM_BASE + 0x0012_0000;
    let code_gpa = 0x0020_0000u64;
    let code_a_hpa = RAM_BASE + 0x0020_0000;
    let code_b_hpa = RAM_BASE + 0x0040_0000;
    let data_a_hpa = RAM_BASE + 0x0020_1000;
    let data_b_hpa = RAM_BASE + 0x0040_1000;
    let rwxu = flags::R | flags::W | flags::X | flags::U;
    let rwx = flags::R | flags::W | flags::X;

    let prog = [ld(11, 10, 0), addi(12, 11, 1), sd(12, 10, 0), ecall()];

    let (mut fast, fram) = new_h_core(RAM_SIZE);
    let (mut ss, sram) = new_h_core(RAM_SIZE);
    fast.enable_fast_stats();

    for mem in [&fram, &sram] {
        write_words(mem, code_a_hpa, &prog);
        write_words(mem, code_b_hpa, &prog);
        write_u64(mem, data_a_hpa, 0x1111);
        write_u64(mem, data_b_hpa, 0x2222);
        install_gstage_2m(mem, g_root_a, code_gpa, code_a_hpa, rwxu);
        install_gstage_2m(mem, g_root_b, code_gpa, code_b_hpa, rwxu);
        write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
    }

    // Reused VMID=1 with two different hgatp roots.
    let hgatp_a = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root_a >> 12);
    let hgatp_b = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root_b >> 12);

    for (label, hgatp, priv_mode, expected_after) in [
        ("guest_a_vs", hgatp_a, PrivilegeMode::Supervisor, 0x1112u64),
        (
            "guest_b_vu_same_vmid",
            hgatp_b,
            PrivilegeMode::User,
            0x2223u64,
        ),
        (
            "guest_a_vu_reentered",
            hgatp_a,
            PrivilegeMode::User,
            0x1113u64,
        ),
    ] {
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, priv_mode, code_gpa, 0, hgatp);
            core.state_mut().regs[10] = code_gpa + 0x1000;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 50, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(
            fast.state().regs[12],
            expected_after,
            "{label}: wrong value (possible VMID alias!)"
        );
        assert_cores_equal(label, &fast, &fram, &ss, &sram);
    }

    // Confirm VS -> VU via sret preserves fast-path correctness.
    let sret_prog = [addi(5, 0, 1), sd(5, 10, 0), sret()];
    for mem in [&fram, &sram] {
        write_words(mem, code_a_hpa + 0x100, &sret_prog);
        write_words(mem, code_a_hpa + 0x200, &[addi(6, 0, 99), ecall()]);
    }
    for core in [&mut fast, &mut ss] {
        enter_v1(
            core,
            PrivilegeMode::Supervisor,
            code_gpa + 0x100,
            0,
            hgatp_a,
        );
        core.state_mut()
            .csr
            .write_as_machine(virtualization::VSSTATUS, 0)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(virtualization::VSEPC, code_gpa + 0x200)
            .unwrap();
        core.state_mut().regs[10] = code_gpa + 0x1000;
    }
    run_until_stop(&mut fast, &fram, &mut ss, &sram, 50, |c| {
        c.state().pc == RAM_BASE + 0x0060_0000
    });
    assert_eq!(fast.state().regs[6], 99);
    assert_cores_equal("vs_to_vu_sret", &fast, &fram, &ss, &sram);

    let stats = fast.take_fast_stats().unwrap();
    assert!(stats.execution.fast_retired_instructions_v1 >= 3);
    assert!(stats.tlb.software_tlb_hits > 0);

    // Reused VS-stage ASID=7 with TWO DIFFERENT vsatp roots (no hfence.vvma between switches!).
    {
        let (mut af, afram) = new_h_core(RAM_SIZE);
        let (mut ass, asram) = new_h_core(RAM_SIZE);
        af.enable_fast_stats();
        let vs_root_a_gpa = 0x0021_0000u64;
        let vs_root_b_gpa = 0x0021_4000u64;
        let vs_root_a_hpa = RAM_BASE + 0x0021_0000;
        let vs_root_b_hpa = RAM_BASE + 0x0021_4000;
        let va_code = 0x0040_0000u64;
        let va_data = 0x0040_1000u64;
        let code_a = 0x0022_0000u64;
        let data_page_a = 0x0022_1000u64;
        let data_page_b = 0x0022_2000u64;
        let loop_prog = [
            ld(11, 10, 0),
            addi(13, 13, 1),
            addi(14, 0, 8),
            bne(13, 14, -12),
            ebreak(),
        ];
        for mem in [&afram, &asram] {
            write_words(mem, RAM_BASE + code_a, &loop_prog);
            write_u64(mem, RAM_BASE + data_page_a, 0xAAAA_1111_0000_0001);
            write_u64(mem, RAM_BASE + data_page_b, 0xBBBB_2222_0000_0002);
            install_gstage_2m(mem, g_root_a, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
            install_vs_4k(
                mem,
                vs_root_a_hpa,
                vs_root_a_gpa,
                va_code,
                code_a,
                rwx,
                flags::A | flags::D,
            );
            write_u64(
                mem,
                vs_root_a_hpa + 0x2000 + (((va_data >> 12) & 0x1FF) * 8),
                make_pte(data_page_a >> 12, rwx | flags::A | flags::D),
            );
            install_vs_4k(
                mem,
                vs_root_b_hpa,
                vs_root_b_gpa,
                va_code,
                code_a,
                rwx,
                flags::A | flags::D,
            );
            write_u64(
                mem,
                vs_root_b_hpa + 0x2000 + (((va_data >> 12) & 0x1FF) * 8),
                make_pte(data_page_b >> 12, rwx | flags::A | flags::D),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        let vsatp_a = (SATP_MODE_SV39 << 60) | (7u64 << 44) | (vs_root_a_gpa >> 12);
        let vsatp_b = (SATP_MODE_SV39 << 60) | (7u64 << 44) | (vs_root_b_gpa >> 12);
        for (label, vsatp, expect) in [
            ("reused_asid_root_a", vsatp_a, 0xAAAA_1111_0000_0001u64),
            ("reused_asid_root_b", vsatp_b, 0xBBBB_2222_0000_0002u64),
            (
                "reused_asid_root_a_again",
                vsatp_a,
                0xAAAA_1111_0000_0001u64,
            ),
        ] {
            for core in [&mut af, &mut ass] {
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                    .unwrap();
                core.state_mut().regs[10] = va_data;
                core.state_mut().regs[13] = 0;
                enter_v1(core, PrivilegeMode::Supervisor, va_code, vsatp, hgatp_a);
            }
            run_until_stop(&mut af, &afram, &mut ass, &asram, 100, |c| {
                c.state().pc == RAM_BASE + 0x0060_0000
            });
            assert_eq!(af.state().regs[11], expect, "{label}: VS root/ASID alias!");
            assert_cores_equal(label, &af, &afram, &ass, &asram);
        }
        let astats = af.take_fast_stats().unwrap();
        assert!(astats.execution.fast_retired_instructions_v1 >= 60);
        assert!(astats.tlb.software_tlb_hits > 0);
    }

    // Negative control: M-mode MPRV=1, MPP=S, MPV=1 MUST be rejected.
    fast.enable_fast_stats();
    fast.state_mut().privilege = PrivilegeMode::Machine;
    fast.state_mut().csr.set_privilege(PrivilegeMode::Machine);
    fast.state_mut().virtualized = false;
    fast.state_mut().csr.set_virtualized(false);
    fast.state_mut()
        .csr
        .set_mstatus(mstatus::MPRV | (1 << mstatus::MPP_SHIFT) | mstatus::MPV);
    assert!(
        !fast.can_run_fast_batch(),
        "MPRV+MPV must be excluded from fast batch"
    );
    assert_eq!(
        fast.classify_admission_reject_reason(),
        AdmissionRejectReason::EffectiveDataVirtualizedMprvMpv
    );
}

#[test]
fn parity_fp_fs_matrix_dirtying_and_stateen_guards_with_warmed_cache() {
    let g_root = RAM_BASE + 0x0010_0000;
    let code_gpa = 0x0020_0000u64;
    let code_hpa = RAM_BASE + 0x0020_0000;
    let rwxu = flags::R | flags::W | flags::X | flags::U;
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);

    let all_states = [("off", 0u8), ("init", 1u8), ("clean", 2u8), ("dirty", 3u8)];

    // 1. Full 16/16 (mstatus.FS, vsstatus.FS) matrix with warmed block cache.
    let prog = [addi(1, 0, 1), fadd_d(1, 2, 3), addi(2, 0, 2), ebreak()];
    let (mut warm_fast, warm_fram) = new_h_core(RAM_SIZE);
    let (mut warm_ss, warm_sram) = new_h_core(RAM_SIZE);
    for mem in [&warm_fram, &warm_sram] {
        write_words(mem, code_hpa, &prog);
        install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
        write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
    }
    for core in [&mut warm_fast, &mut warm_ss] {
        core.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
        core.state_mut().pc = code_hpa;
    }
    run_step_fast(&mut warm_fast, &warm_fram, 16);
    for _ in 0..4 {
        let _ = warm_ss.step_outcome();
    }

    for (m_name, m_code) in all_states {
        for (vs_name, vs_code) in all_states {
            let m_fs = u64::from(m_code) << 13;
            let vs_fs = u64::from(vs_code) << 13;
            let should_succeed = m_code != 0 && vs_code != 0;
            let label = format!("fs_{m_name}_{vs_name}");
            for core in [&mut warm_fast, &mut warm_ss] {
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MINSTRET, 0)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MCYCLE, 0)
                    .unwrap();
                core.state_mut().csr.set_mstatus(m_fs);
                core.state_mut().csr.set_vsstatus(vs_fs);
                core.state_mut().regs[1] = 0;
                core.state_mut().regs[2] = 0;
                core.state_mut()
                    .fpr
                    .write(2, crate::fpu::Fpr::from_bits(1.5f64.to_bits()));
                core.state_mut()
                    .fpr
                    .write(3, crate::fpu::Fpr::from_bits(2.5f64.to_bits()));
                enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
            }
            run_until_stop(
                &mut warm_fast,
                &warm_fram,
                &mut warm_ss,
                &warm_sram,
                20,
                |c| c.state().pc == RAM_BASE + 0x0060_0000,
            );
            assert_cores_equal(&label, &warm_fast, &warm_fram, &warm_ss, &warm_sram);
            if should_succeed {
                assert_eq!(warm_fast.state().regs[2], 2, "{label}: FP op must succeed");
                assert_eq!(
                    warm_fast.state().csr.mstatus() & mstatus::FS,
                    mstatus::FS_DIRTY,
                    "{label}: mstatus.FS must be Dirty"
                );
                assert_eq!(
                    warm_fast.state().csr.vsstatus() & mstatus::FS,
                    mstatus::FS_DIRTY,
                    "{label}: vsstatus.FS must be Dirty"
                );
                assert_ne!(warm_fast.state().csr.mstatus() & mstatus::SD, 0);
                assert_ne!(warm_fast.state().csr.vsstatus() & mstatus::SD, 0);
            } else {
                assert_eq!(
                    warm_fast.state().regs[1],
                    1,
                    "{label}: prefix op before prohibited FP must retire"
                );
                assert_eq!(warm_fast.state().regs[2], 0);
                assert_eq!(
                    warm_fast
                        .state()
                        .csr
                        .read_as_machine(machine::MCAUSE)
                        .unwrap(),
                    2,
                    "{label}: must raise IllegalInstruction"
                );
            }
        }
    }

    // 2. Direct warmed FP-first block reuse across V=0 -> VS/VU transitions.
    let fp_first = [fadd_d(1, 2, 3), addi(2, 0, 2), ebreak()];
    for priv_mode in [PrivilegeMode::Supervisor, PrivilegeMode::User] {
        let mode_name = if priv_mode == PrivilegeMode::Supervisor {
            "vs"
        } else {
            "vu"
        };
        let (mut ff, ffram) = new_h_core(RAM_SIZE);
        write_words(&ffram, code_hpa, &fp_first);
        write_words(&ffram, code_hpa + 0x100, &[addi(0, 0, 0)]);
        install_gstage_2m(&ffram, g_root, code_gpa, code_hpa, rwxu);
        // Program hgatp/vsatp BEFORE warming in V=0 (matching real hypervisor V=0 -> V=1
        // transitions so HGATP/VSATP writes don't invalidate the warmed FP-first block!).
        ff.state_mut()
            .csr
            .write_as_machine(hypervisor::HGATP, hgatp)
            .unwrap();
        ff.state_mut()
            .csr
            .write_as_machine(virtualization::VSATP, 0)
            .unwrap();
        // Warm FP-first block in V=0 (mstatus.FS=Initial -> cached with fp_hint=true).
        // First fast call populates fp_hint and requests the one-shot FP retry.
        ff.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
        ff.state_mut().pc = code_hpa;
        let warm_out0 = run_fast_batch_raw(&mut ff, &ffram, 16);
        let warm_out = if warm_out0.executed == 0 && ff.take_fast_fp_retry() {
            run_fast_batch_raw(&mut ff, &ffram, 16)
        } else {
            warm_out0
        };
        assert!(warm_out.executed >= 2);
        // Also warm the 2 MiB G-stage TLB entry for code_gpa via the NOP at code_gpa + 0x100
        // without modifying hgatp/vsatp or the cached FP-first block at code_hpa.
        ff.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
        ff.state_mut().csr.set_vsstatus(mstatus::FS_INITIAL);
        ff.state_mut().privilege = priv_mode;
        ff.state_mut().csr.set_privilege(priv_mode);
        ff.state_mut().virtualized = true;
        ff.state_mut().csr.set_virtualized(true);
        ff.state_mut().pc = code_gpa + 0x100;
        let _ = ff.step_outcome();
        // Now transition directly to V=1 (VS or VU) and probe run_fast_batch_on_ram().
        for (m_name, m_code) in all_states {
            for (vs_name, vs_code) in all_states {
                let m_fs = u64::from(m_code) << 13;
                let vs_fs = u64::from(vs_code) << 13;
                ff.state_mut().csr.set_mstatus(m_fs);
                ff.state_mut().csr.set_vsstatus(vs_fs);
                ff.state_mut().regs[2] = 0;
                ff.state_mut()
                    .fpr
                    .write(1, crate::fpu::Fpr::from_bits(0.0f64.to_bits()));
                ff.state_mut()
                    .fpr
                    .write(2, crate::fpu::Fpr::from_bits(1.5f64.to_bits()));
                ff.state_mut()
                    .fpr
                    .write(3, crate::fpu::Fpr::from_bits(2.5f64.to_bits()));
                let pre_mstatus = ff.state().csr.mstatus();
                let pre_vsstatus = ff.state().csr.vsstatus();
                let pre_fcsr = ff.state().fcsr.read();
                ff.state_mut().privilege = priv_mode;
                ff.state_mut().csr.set_privilege(priv_mode);
                ff.state_mut().virtualized = true;
                ff.state_mut().csr.set_virtualized(true);
                ff.state_mut().pc = code_gpa;

                let out = run_fast_batch_raw(&mut ff, &ffram, 16);
                let retry = ff.take_fast_fp_retry();
                if m_code == 0 || vs_code == 0 {
                    assert_eq!(
                        out.executed, 0,
                        "fp_first/{mode_name}/{m_name}_{vs_name}: must retire 0"
                    );
                    assert!(
                        !retry,
                        "fp_first/{mode_name}/{m_name}_{vs_name}: must NOT set fp_retry when FS==Off"
                    );
                    assert_eq!(ff.state().pc, code_gpa);
                    assert_eq!(ff.state().regs[2], 0);
                    assert_eq!(ff.state().fpr.read(1).bits(), 0);
                    assert_eq!(ff.state().fcsr.read(), pre_fcsr);
                    assert_eq!(ff.state().csr.mstatus(), pre_mstatus);
                    assert_eq!(ff.state().csr.vsstatus(), pre_vsstatus);
                } else {
                    assert!(
                        out.executed >= 2,
                        "fp_first/{mode_name}/{m_name}_{vs_name}: expected fast FP retirements"
                    );
                    assert_eq!(ff.state().regs[2], 2);
                    assert_eq!(
                        ff.state().fpr.read(1).bits(),
                        4.0f64.to_bits(),
                        "fp_first/{mode_name}/{m_name}_{vs_name}: wrong FP sum"
                    );
                    assert_eq!(ff.state().csr.mstatus() & mstatus::FS, mstatus::FS_DIRTY);
                    assert_eq!(ff.state().csr.vsstatus() & mstatus::FS, mstatus::FS_DIRTY);
                    assert_ne!(ff.state().csr.mstatus() & mstatus::SD, 0);
                    assert_ne!(ff.state().csr.vsstatus() & mstatus::SD, 0);
                }
            }
        }
    }

    // 3. Cold FP retry in V=1: fresh core, first encounter of fadd.d retries in FP loop.
    let (mut cold_fast, cold_fram) = new_h_core(RAM_SIZE);
    let (mut cold_ss, cold_sram) = new_h_core(RAM_SIZE);
    cold_fast.enable_fast_stats();
    for mem in [&cold_fram, &cold_sram] {
        write_words(
            mem,
            code_hpa,
            &[addi(5, 0, 1), fadd_d(1, 2, 3), addi(2, 0, 7), ebreak()],
        );
        install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
        write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
    }
    for core in [&mut cold_fast, &mut cold_ss] {
        core.state_mut()
            .csr
            .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
            .unwrap();
        core.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
        core.state_mut().csr.set_vsstatus(mstatus::FS_INITIAL);
        core.state_mut()
            .fpr
            .write(2, crate::fpu::Fpr::from_bits(1.0f64.to_bits()));
        core.state_mut()
            .fpr
            .write(3, crate::fpu::Fpr::from_bits(3.0f64.to_bits()));
        enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
    }
    run_until_stop(
        &mut cold_fast,
        &cold_fram,
        &mut cold_ss,
        &cold_sram,
        20,
        |c| c.state().pc == RAM_BASE + 0x0060_0000,
    );
    assert_cores_equal(
        "cold_fp_retry_v1",
        &cold_fast,
        &cold_fram,
        &cold_ss,
        &cold_sram,
    );
    assert_eq!(
        cold_fast.state().csr.mstatus() & mstatus::FS,
        mstatus::FS_DIRTY
    );
    assert_eq!(
        cold_fast.state().csr.vsstatus() & mstatus::FS,
        mstatus::FS_DIRTY
    );
    assert!(
        cold_fast
            .take_fast_stats()
            .unwrap()
            .execution
            .fast_retired_instructions_v1
            >= 2
    );

    // 4. Full 16/16 host/guest (mstatus.VS, vsstatus.VS) vector-state matrix in V=1.
    let vec_prog = [addi(1, 0, 1), VSETVLI_T0_X0_E8_M1, addi(2, 0, 2), ebreak()];
    let (mut vf, vfram) = new_h_core(RAM_SIZE);
    let (mut vss, vsram) = new_h_core(RAM_SIZE);
    for mem in [&vfram, &vsram] {
        write_words(mem, code_hpa, &vec_prog);
        install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
        write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
    }
    for (m_name, m_code) in all_states {
        for (vs_name, vs_code) in all_states {
            let m_vs = u64::from(m_code) << mstatus::VS_SHIFT;
            let vs_vs = u64::from(vs_code) << mstatus::VS_SHIFT;
            let should_succeed = m_code != 0 && vs_code != 0;
            let label = format!("vs_vec_{m_name}_{vs_name}");
            for core in [&mut vf, &mut vss] {
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MINSTRET, 0)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MCYCLE, 0)
                    .unwrap();
                core.state_mut().csr.set_mstatus(m_vs);
                core.state_mut().csr.set_vsstatus(vs_vs);
                core.state_mut().regs[1] = 0;
                core.state_mut().regs[2] = 0;
                core.state_mut().regs[5] = 0;
                enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
            }
            run_until_stop(&mut vf, &vfram, &mut vss, &vsram, 20, |c| {
                c.state().pc == RAM_BASE + 0x0060_0000
            });
            assert_cores_equal(&label, &vf, &vfram, &vss, &vsram);
            assert_eq!(vf.state().regs[1], 1);
            if should_succeed {
                assert_eq!(vf.state().regs[2], 2, "{label}: vsetvli must succeed");
                assert_eq!(vf.state().csr.mstatus() & mstatus::VS, mstatus::VS_DIRTY);
                assert_eq!(vf.state().csr.vsstatus() & mstatus::VS, mstatus::VS_DIRTY);
                assert_ne!(vf.state().csr.mstatus() & mstatus::SD, 0);
                assert_ne!(vf.state().csr.vsstatus() & mstatus::SD, 0);
            } else {
                assert_eq!(vf.state().regs[2], 0);
                assert_eq!(
                    vf.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
                    2,
                    "{label}: must raise IllegalInstruction"
                );
            }
        }
    }

    // 5. cbo.zero full 64-byte cache-line check (denied & permitted in VS and VU)
    //    plus mstateen0 / hstateen0 / sstateen0 gating.
    let cb_data_gpa = code_gpa + 0x1000;
    let cb_data_hpa = code_hpa + 0x1000;
    for (label, priv_mode, menv, henv, senv, expect_cause) in [
        (
            "cbze_vs_denied",
            PrivilegeMode::Supervisor,
            envcfg::CBZE,
            0u64,
            0u64,
            Some(22u64),
        ),
        (
            "cbze_vs_allowed",
            PrivilegeMode::Supervisor,
            envcfg::CBZE,
            envcfg::CBZE,
            0u64,
            None,
        ),
        (
            "cbze_vu_denied_senvcfg",
            PrivilegeMode::User,
            envcfg::CBZE,
            envcfg::CBZE,
            0u64,
            Some(22u64),
        ),
        (
            "cbze_vu_allowed",
            PrivilegeMode::User,
            envcfg::CBZE,
            envcfg::CBZE,
            envcfg::CBZE,
            None,
        ),
    ] {
        let (mut cb_fast, cb_fram) = new_h_core(RAM_SIZE);
        let (mut cb_ss, cb_sram) = new_h_core(RAM_SIZE);
        for mem in [&cb_fram, &cb_sram] {
            write_words(
                mem,
                code_hpa,
                &[addi(1, 0, 5), cbo_zero(10), addi(2, 0, 9), ebreak()],
            );
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
            for off in (0..64u64).step_by(8) {
                write_u64(mem, cb_data_hpa + off, 0xA5A5_5A5A_1122_3344);
            }
        }
        for core in [&mut cb_fast, &mut cb_ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::MENVCFG, menv)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(hypervisor::HENVCFG, henv)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(supervisor::SENVCFG, senv)
                .unwrap();
            enter_v1(core, priv_mode, code_gpa, 0, hgatp);
            core.state_mut().regs[10] = cb_data_gpa + 16; // unaligned within 64-byte line
        }
        run_until_stop(&mut cb_fast, &cb_fram, &mut cb_ss, &cb_sram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(label, &cb_fast, &cb_fram, &cb_ss, &cb_sram);
        assert_eq!(cb_fast.state().regs[1], 5);
        if let Some(cause) = expect_cause {
            assert_eq!(cb_fast.state().regs[2], 0);
            assert_eq!(
                cb_fast
                    .state()
                    .csr
                    .read_as_machine(machine::MCAUSE)
                    .unwrap(),
                cause
            );
            for off in (0..64u64).step_by(8) {
                assert_eq!(
                    read_u64(&cb_fram, cb_data_hpa + off),
                    0xA5A5_5A5A_1122_3344,
                    "{label}: denied cbo.zero must leave cache line intact at +{off}"
                );
            }
        } else {
            assert_eq!(cb_fast.state().regs[2], 9);
            for off in (0..64u64).step_by(8) {
                assert_eq!(
                    read_u64(&cb_fram, cb_data_hpa + off),
                    0,
                    "{label}: permitted cbo.zero must zero full 64-byte line at +{off}"
                );
            }
        }
    }

    // mstateen0 / hstateen0 / sstateen0 gating in V=1 (built-in ENVCFG/SE0 + custom C bit in VU).
    for (label, csr_addr, mstate, hstate, expect_cause) in [
        (
            "mstateen_envcfg_deny",
            supervisor::SENVCFG,
            0u64,
            0u64,
            Some(2u64),
        ),
        (
            "hstateen_envcfg_deny",
            supervisor::SENVCFG,
            stateen::ENVCFG,
            0u64,
            Some(22u64),
        ),
        (
            "stateen_envcfg_allow",
            supervisor::SENVCFG,
            stateen::ENVCFG,
            stateen::ENVCFG,
            None,
        ),
        (
            "mstateen_se0_deny",
            supervisor::SSTATEEN0,
            0u64,
            0u64,
            Some(2u64),
        ),
        (
            "hstateen_se0_deny",
            supervisor::SSTATEEN0,
            stateen::SE0,
            0u64,
            Some(22u64),
        ),
        (
            "stateen_se0_allow",
            supervisor::SSTATEEN0,
            stateen::SE0,
            stateen::SE0,
            None,
        ),
    ] {
        let (mut sf, sfram) = new_h_core(RAM_SIZE);
        let (mut sss, ssram) = new_h_core(RAM_SIZE);
        for mem in [&sfram, &ssram] {
            write_words(
                mem,
                code_hpa,
                &[addi(1, 0, 3), csrr(6, csr_addr), addi(2, 0, 8), ebreak()],
            );
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut sf, &mut sss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::MSTATEEN0, mstate)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(hypervisor::HSTATEEN0, hstate)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        }
        run_until_stop(&mut sf, &sfram, &mut sss, &ssram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(label, &sf, &sfram, &sss, &ssram);
        assert_eq!(sf.state().regs[1], 3);
        if let Some(cause) = expect_cause {
            assert_eq!(sf.state().regs[2], 0);
            assert_eq!(
                sf.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
                cause
            );
        } else {
            assert_eq!(sf.state().regs[2], 8);
        }
    }

    // sstateen0.C gating in VU-mode via a minimal custom unprivileged CSR 0x800.
    {
        use crate::ext::{
            ContextStatusClass, CsrAccessContext, CsrRange, CsrWriteOutcome, ExtensionClass,
            ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost,
            ExtensionId, ExtensionInstruction, ExtensionState, IsaExtension, TransactionBudget,
        };
        use std::any::Any;

        #[derive(Debug, Clone)]
        struct DummyState;
        impl ExtensionState for DummyState {
            fn as_any(&self) -> &dyn Any {
                self
            }
            fn as_any_mut(&mut self) -> &mut dyn Any {
                self
            }
            fn clone_box(&self) -> Box<dyn ExtensionState> {
                Box::new(self.clone())
            }
        }
        #[derive(Debug)]
        struct CustomUCosr(ExtensionDescriptor);
        impl IsaExtension for CustomUCosr {
            fn descriptor(&self) -> &ExtensionDescriptor {
                &self.0
            }
            fn init_state(&self) -> Box<dyn ExtensionState> {
                Box::new(DummyState)
            }
            fn inspect_csr(
                &self,
                _state: &dyn ExtensionState,
                _addr: u16,
                _ctx: CsrAccessContext,
            ) -> Result<u64, crate::csr::CsrError> {
                Ok(0x5EED)
            }
            fn read_csr(
                &self,
                state: &mut dyn ExtensionState,
                addr: u16,
                ctx: CsrAccessContext,
            ) -> Result<u64, crate::csr::CsrError> {
                self.inspect_csr(state, addr, ctx)
            }
            fn write_csr(
                &self,
                _state: &mut dyn ExtensionState,
                _addr: u16,
                value: u64,
                _ctx: CsrAccessContext,
            ) -> Result<CsrWriteOutcome, crate::csr::CsrError> {
                Ok(CsrWriteOutcome {
                    new_value: value,
                    side_effects: Default::default(),
                })
            }
            fn execute(
                &self,
                _instruction: ExtensionInstruction,
                _host: &mut dyn ExtensionHost,
            ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
                Err(ExtensionExecError::illegal_instruction())
            }
        }
        const CUSTOM_U_CSR: u16 = 0x800;
        let ext = Arc::new(CustomUCosr(ExtensionDescriptor {
            id: ExtensionId::new("custom.m6c_stateen_c", "1.0"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: vec![CsrRange::single(CUSTOM_U_CSR)],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        }));
        for (label, mstate, hstate, sstate, expect_cause) in [
            ("mstateen_c_vu_deny", 0u64, 0u64, 0u64, Some(2u64)),
            ("hstateen_c_vu_deny", stateen::C, 0u64, 0u64, Some(22u64)),
            (
                "sstateen_c_vu_deny",
                stateen::C,
                stateen::C,
                0u64,
                Some(2u64),
            ),
            (
                "sstateen_c_vu_allow",
                stateen::C,
                stateen::C,
                stateen::C,
                None,
            ),
        ] {
            let (mut uf, ufram) = new_h_core(RAM_SIZE);
            let (mut uss, usram) = new_h_core(RAM_SIZE);
            for core in [&mut uf, &mut uss] {
                core.set_extensions(vec![ext.clone()], crate::ext::CompositionRoute::Bounded)
                    .unwrap();
            }
            for mem in [&ufram, &usram] {
                write_words(
                    mem,
                    code_hpa,
                    &[
                        addi(1, 0, 4),
                        csrr(6, CUSTOM_U_CSR),
                        addi(2, 0, 7),
                        ebreak(),
                    ],
                );
                install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
                write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
            }
            for core in [&mut uf, &mut uss] {
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(machine::MSTATEEN0, mstate)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(hypervisor::HSTATEEN0, hstate)
                    .unwrap();
                core.state_mut()
                    .csr
                    .write_as_machine(supervisor::SSTATEEN0, sstate)
                    .unwrap();
                enter_v1(core, PrivilegeMode::User, code_gpa, 0, hgatp);
            }
            run_until_stop(&mut uf, &ufram, &mut uss, &usram, 20, |c| {
                c.state().pc == RAM_BASE + 0x0060_0000
            });
            assert_cores_equal(label, &uf, &ufram, &uss, &usram);
            assert_eq!(uf.state().regs[1], 4);
            if let Some(cause) = expect_cause {
                assert_eq!(uf.state().regs[2], 0);
                assert_eq!(
                    uf.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
                    cause
                );
            } else {
                assert_eq!(uf.state().regs[2], 7);
                assert_eq!(uf.state().regs[6], 0x5EED);
            }
        }
    }
}

#[test]
fn parity_svade_svadu_implicit_pte_gstage_alias_writes_and_svnapot() {
    let g_root = RAM_BASE + 0x0010_0000;
    let vs_root_gpa = 0x0020_0000u64;
    let vs_root_hpa = RAM_BASE + 0x0020_0000;
    let code_va = 0x0000_0000_0040_0000u64;
    let data_va = 0x0000_0000_0040_1000u64;
    let code_gpa = 0x0020_4000u64;
    let data_gpa = 0x0020_5000u64;
    let code_hpa = RAM_BASE + 0x0020_4000;
    let data_hpa = RAM_BASE + 0x0020_5000;
    let rwx = flags::R | flags::W | flags::X;
    let rwxu = flags::R | flags::W | flags::X | flags::U;
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);
    let vsatp = (SATP_MODE_SV39 << 60) | (1u64 << 44) | (vs_root_gpa >> 12);

    // 1. Svade vs Svadu on VS leaf with A=0/D=0 (warmed fast guest loop BEFORE hitting PTE).
    for (name, henv_adue, expect_fault) in [
        ("svade_vs_fault", 0u64, true),
        ("svadu_vs_update", envcfg::ADUE, false),
    ] {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let prog = [
            // Warm loop: retires fast in V=1 before hitting the A=0/D=0 data PTE.
            addi(1, 1, 1),
            addi(2, 0, 8),
            bne(1, 2, -8),
            sd(11, 10, 0),
            ld(12, 10, 0),
            ebreak(),
        ];
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &prog);
            install_gstage_2m(mem, g_root, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
            install_vs_4k(
                mem,
                vs_root_hpa,
                vs_root_gpa,
                code_va,
                code_gpa,
                rwx,
                flags::A | flags::D,
            );
            // Data leaf at l0[1] with A=0, D=0!
            write_u64(
                mem,
                vs_root_hpa + 0x2000 + (((data_va >> 12) & 0x1FF) * 8),
                make_pte(data_gpa >> 12, rwx),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::MENVCFG, envcfg::ADUE)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(hypervisor::HENVCFG, henv_adue)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_va, vsatp, hgatp);
            core.state_mut().regs[10] = data_va;
            core.state_mut().regs[11] = 0xCAFE_BABE;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(name, &fast, &fram, &ss, &sram);
        let stats = fast.take_fast_stats().unwrap();
        assert!(
            stats.execution.fast_retired_instructions_v1 >= 20,
            "{name}: expected warmed V=1 fast retirements >= 20, got {}",
            stats.execution.fast_retired_instructions_v1
        );
        assert!(
            stats.tlb.software_tlb_hits > 0,
            "{name}: expected software_tlb_hits > 0"
        );
        if expect_fault {
            assert_eq!(
                fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
                15,
                "{name}: must raise StorePageFault"
            );
        } else {
            assert_eq!(
                fast.state().regs[12],
                0xCAFE_BABE,
                "{name}: store/load must succeed after Svadu"
            );
            let updated_pte = read_u64(
                &fram,
                vs_root_hpa + 0x2000 + (((data_va >> 12) & 0x1FF) * 8),
            );
            assert_eq!(
                updated_pte & (flags::A | flags::D),
                flags::A | flags::D,
                "{name}: BOTH A and D bits must be set on Svadu store (got {updated_pte:#x})"
            );
        }
    }

    // 2. Implicit VS-stage PTE G-stage translation fault (tinst == 0x3000) when G-stage lacks A bit and ADUE=0.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &[addi(1, 0, 1), ebreak()]);
            let l1_pa = g_root + 0x4000;
            let vs_pt_gpa = 0x0020_0000u64;
            write_u64(
                mem,
                g_root + ((vs_pt_gpa >> 30) * 8),
                make_pte(l1_pa >> 12, 0),
            );
            write_u64(
                mem,
                l1_pa + (((vs_pt_gpa >> 21) & 0x1FF) * 8),
                make_pte((RAM_BASE + vs_pt_gpa) >> 12, rwxu),
            );
            install_vs_4k(
                mem,
                vs_root_hpa,
                vs_root_gpa,
                code_va,
                code_gpa,
                rwxu,
                flags::A | flags::D,
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::MENVCFG, 0)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_va, vsatp, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 10, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("implicit_vs_pte_gpf", &fast, &fram, &ss, &sram);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            20
        );
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MTINST).unwrap(),
            0x3000
        );
    }

    // 3. Physical-alias store inside a genuine 2 MiB VS superpage modifying its active VS L0 PTE.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let vs_l1_hpa = vs_root_hpa + 0x1000;
        let vs_l0_hpa = vs_root_hpa + 0x2000;
        let va_code = 0x0080_0000u64;
        let va_data = 0x0080_1000u64;
        let alias_va_2m = 0x0040_0000u64; // 2 MiB VS superpage -> GPA 0x0020_0000
        let data_pte_off = ((va_data >> 12) & 0x1FF) * 8;
        let prog = [
            // Warm loop: 8 * 4 = 32 instructions (warms 4 KiB data_va load AND 2 MiB alias_va_2m store).
            ld(11, 10, 0),
            sd(11, 15, 0),
            addi(16, 16, 1),
            bne(16, 17, -12),
            // Alias store invalidating active VS L0 leaf PTE for va_data:
            sd(13, 12, 0),
            // Subsequent load MUST fault (cause 13), NOT hit stale TLB:
            ld(14, 10, 0),
            ebreak(),
        ];
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &prog);
            write_u64(mem, data_hpa, 0x5555_AAAA_1234_5678);
            install_gstage_2m(mem, g_root, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
            install_vs_4k(
                mem,
                vs_root_hpa,
                vs_root_gpa,
                va_code,
                code_gpa,
                rwx,
                flags::A | flags::D,
            );
            write_u64(
                mem,
                vs_l0_hpa + data_pte_off,
                make_pte(data_gpa >> 12, rwx | flags::A | flags::D),
            );
            // Install genuine 2 MiB VS superpage leaf at l1[VPN1(0x0040_0000)=2] -> 0x0020_0000!
            write_u64(
                mem,
                vs_l1_hpa + (((alias_va_2m >> 21) & 0x1FF) * 8),
                make_pte(
                    0x0020_0000u64 >> 12,
                    flags::R | flags::W | flags::A | flags::D,
                ),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, va_code, vsatp, hgatp);
            core.state_mut().regs[10] = va_data;
            core.state_mut().regs[15] = alias_va_2m + 0x6000; // non-PT offset inside 2 MiB superpage
            core.state_mut().regs[16] = 0;
            core.state_mut().regs[17] = 8;
            core.state_mut().regs[12] = alias_va_2m + 0x2000 + data_pte_off; // active vs_l0 PTE!
            core.state_mut().regs[13] = 0; // clear V bit
        }
        // Phase 1: warm the 4 KiB load + 2 MiB non-PT store loop (exact 32 instructions,
        // stepping on initial cold TLB misses and retiring the rest fast).
        let alias_store_pc = va_code + 16;
        let mut warm_steps = 0u64;
        while warm_steps < 32 && fast.state().pc != alias_store_pc {
            let n = run_step_fast(&mut fast, &fram, 32 - warm_steps);
            for _ in 0..n {
                let _ = ss.step_outcome();
            }
            warm_steps += n;
        }
        assert_eq!(fast.state().pc, alias_store_pc);
        assert_eq!(warm_steps, 32);
        assert_cores_equal("vs_pt_alias_warm", &fast, &fram, &ss, &sram);
        let warm_v1 = fast
            .fast_stats_mut()
            .unwrap()
            .execution
            .fast_retired_instructions_v1;
        assert!(
            warm_v1 >= 20,
            "VS PT-alias warm loop must retire fast, got {warm_v1}"
        );
        // Phase 2: alias store invalidating active VS L0 leaf must stop before the next load!
        let alias_out = run_fast_batch_raw(&mut fast, &fram, 16);
        assert_eq!(
            alias_out.executed, 1,
            "VS PT-alias store must bail right after storing to active VS PT page"
        );
        assert!(alias_out.wrote_ram && !alias_out.preserve_tlb_write_gen);
        let _ = ss.step_outcome();
        // Phase 3: subsequent load raises LoadPageFault (cause 13).
        let _ = fast.step_outcome();
        let _ = ss.step_outcome();
        assert_cores_equal("vs_pt_alias_invalidation", &fast, &fram, &ss, &sram);
        assert_eq!(fast.state().regs[11], 0x5555_AAAA_1234_5678);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            13
        );
        let stats = fast.take_fast_stats().unwrap();
        assert!(stats.execution.fast_retired_instructions_v1 >= 20);
        assert!(stats.tlb.software_tlb_hits > 0);
    }

    // 4. G-stage PT-alias store fixture: Bare + Sv39x4 2 MiB G-stage superpage containing its own
    //    active G-stage L1 page. Warmed normal store + alias store invalidating G-stage L1 leaf
    //    must stop before the next instruction and raise InstructionGuestPageFault (cause 20).
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let g_l1_gpa = 0x0020_0000u64;
        let g_l1_hpa = RAM_BASE + 0x0020_0000;
        let g_code_gpa = 0x0020_4000u64;
        let g_code_hpa = RAM_BASE + 0x0020_4000;
        let g_data_gpa = 0x0020_5000u64;
        let g_l1_leaf_off = ((g_code_gpa >> 21) & 0x1FF) * 8; // = 8
        let prog = [
            // Warm loop: 8 * 3 = 24 instructions storing into non-PT g_data_gpa.
            sd(11, 10, 0),
            addi(16, 16, 1),
            bne(16, 17, -8),
            // Alias store writing 0 to active G-stage L1 leaf PTE at g_l1_gpa + 8:
            sd(13, 12, 0),
            // Next instruction MUST NOT retire -> InstructionGuestPageFault (cause 20)!
            addi(14, 0, 99),
            ebreak(),
        ];
        for mem in [&fram, &sram] {
            write_words(mem, g_code_hpa, &prog);
            write_u64(
                mem,
                g_root + ((g_code_gpa >> 30) * 8),
                make_pte(g_l1_hpa >> 12, 0),
            );
            write_u64(
                mem,
                g_l1_hpa + g_l1_leaf_off,
                make_pte(g_l1_hpa >> 12, rwxu | flags::A | flags::D),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, g_code_gpa, 0, hgatp);
            core.state_mut().regs[10] = g_data_gpa;
            core.state_mut().regs[11] = 0x7777_8888_9999_AAAA;
            core.state_mut().regs[16] = 0;
            core.state_mut().regs[17] = 8;
            core.state_mut().regs[12] = g_l1_gpa + g_l1_leaf_off;
            core.state_mut().regs[13] = 0;
        }
        // Phase 1: warm the 2 MiB G-stage store loop (exact 24 instructions,
        // stepping on initial cold TLB misses and retiring the rest fast).
        let alias_store_pc = g_code_gpa + 12;
        let mut warm_steps = 0u64;
        while warm_steps < 24 && fast.state().pc != alias_store_pc {
            let n = run_step_fast(&mut fast, &fram, 24 - warm_steps);
            for _ in 0..n {
                let _ = ss.step_outcome();
            }
            warm_steps += n;
        }
        assert_eq!(fast.state().pc, alias_store_pc);
        assert_eq!(warm_steps, 24);
        assert_cores_equal("gstage_pt_alias_warm", &fast, &fram, &ss, &sram);
        let warm_v1 = fast
            .fast_stats_mut()
            .unwrap()
            .execution
            .fast_retired_instructions_v1;
        assert!(
            warm_v1 >= 15,
            "G-stage PT-alias warm loop must retire fast, got {warm_v1}"
        );
        let alias_out = run_fast_batch_raw(&mut fast, &fram, 16);
        assert_eq!(
            alias_out.executed, 1,
            "G-stage PT-alias store must stop before next instruction"
        );
        assert!(alias_out.wrote_ram && !alias_out.preserve_tlb_write_gen);
        let _ = ss.step_outcome();
        let _ = fast.step_outcome();
        let _ = ss.step_outcome();
        assert_cores_equal("gstage_pt_alias_invalidation", &fast, &fram, &ss, &sram);
        assert_eq!(fast.state().regs[14], 0);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            20,
            "expected InstructionGuestPageFault (cause 20)"
        );
        let stats = fast.take_fast_stats().unwrap();
        assert!(stats.execution.fast_retired_instructions_v1 >= 15);
        assert!(stats.tlb.software_tlb_hits > 0);
    }

    // 5. Svnapot 64 KiB leaf in G-stage with positive V=1 fast retirements and TLB hits.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let l1_pa = g_root + 0x4000;
        let l0_pa = g_root + 0x8000;
        let napot_gpa = 0x0030_0000u64;
        let napot_hpa = RAM_BASE + 0x0030_0000;
        let napot_ppn = (napot_hpa >> 12) | 0b1000;
        for mem in [&fram, &sram] {
            write_words(
                mem,
                napot_hpa,
                &[addi(1, 1, 1), addi(2, 0, 12), bne(1, 2, -8), ebreak()],
            );
            write_u64(
                mem,
                g_root + ((napot_gpa >> 30) * 8),
                make_pte(l1_pa >> 12, 0),
            );
            write_u64(
                mem,
                l1_pa + (((napot_gpa >> 21) & 0x1FF) * 8),
                make_pte(l0_pa >> 12, 0),
            );
            let l0_base_idx = (napot_gpa >> 12) & 0x1FF;
            for i in 0..16u64 {
                write_u64(
                    mem,
                    l0_pa + (l0_base_idx + i) * 8,
                    PTE_N_BIT | make_pte(napot_ppn, rwxu | flags::A | flags::D),
                );
            }
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, napot_gpa, 0, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("svnapot_gstage_v1", &fast, &fram, &ss, &sram);
        let stats = fast.take_fast_stats().unwrap();
        assert!(stats.execution.fast_retired_instructions_v1 >= 30);
        assert!(stats.tlb.software_tlb_hits > 0);
    }
}

#[test]
fn parity_pmp_gstage_denial_hfence_and_ram_gen_invalidation() {
    let g_root = RAM_BASE + 0x0010_0000;
    let code_gpa = 0x0020_0000u64;
    let code_hpa = RAM_BASE + 0x0020_0000;
    let denied_hpa = RAM_BASE + 0x0021_0000;
    let rwx = flags::R | flags::W | flags::X;
    let rwxu = flags::R | flags::W | flags::X | flags::U;
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);

    // 1. PMP denies final G-stage HPA in VS-mode -> LoadAccessFault (cause 5), exact parity.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &[ld(11, 10, 0), ebreak()]);
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        let napot_4k = (denied_hpa >> 2) | 0x1FF;
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::PMPADDR0, napot_4k)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::PMPADDR0 + 1, ALLOW_ALL_NAPOT)
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(
                    machine::PMPCFG0,
                    u64::from(pmpcfg::A_NAPOT) | (0x1Fu64 << 8),
                )
                .unwrap();
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
            core.state_mut().regs[10] = code_gpa + 0x1_0000;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("pmp_gstage_deny", &fast, &fram, &ss, &sram);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            5
        );
    }

    // 2. External RAM write (ram_gen bump) invalidates an actively cached V=1 guest block.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let make_loop = |val: i32| {
            [
                addi(1, 0, val),
                addi(2, 2, 1),
                addi(3, 0, 8),
                bne(2, 3, -8),
                ecall(),
            ]
        };
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &make_loop(10));
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut().regs[2] = 0;
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(fast.state().regs[1], 10);
        // External write mutating code_hpa bumps write_gen.
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &make_loop(77));
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut().regs[2] = 0;
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("ram_gen_bump_v1", &fast, &fram, &ss, &sram);
        assert_eq!(fast.state().regs[1], 77);
        let stats = fast.take_fast_stats().unwrap();
        assert!(stats.execution.fast_retired_instructions_v1 >= 40);
        assert!(stats.fast_blocks_built > 0);
        assert!(
            stats.block_cache_invalidations.write_gen_mismatch > 0,
            "expected write_gen_mismatch invalidation on external RAM mutation"
        );
    }

    // 3. hfence.vvma, hfence.gvma, hinval.vvma, hinval.gvma live TLB-invalidation parity.
    //    Keep the mapping and SimpleMemory::write_generation completely unchanged (zero RAM
    //    stores during both the no-fence control and the live fence phase) so only the
    //    fence/inval instruction itself can invalidate the resident SoftwareTlb entry.
    for (label, fence_seq) in [
        ("hfence_vvma", vec![hfence_vvma(0, 0), ebreak()]),
        ("hfence_gvma", vec![hfence_gvma(0, 0), ebreak()]),
        (
            "hinval_vvma",
            vec![
                sfence_w_inval(),
                hinval_vvma(0, 0),
                sfence_inval_ir(),
                ebreak(),
            ],
        ),
        (
            "hinval_gvma",
            vec![
                sfence_w_inval(),
                hinval_gvma(0, 0),
                sfence_inval_ir(),
                ebreak(),
            ],
        ),
    ] {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let vs_root_gpa = 0x0021_0000u64;
        let vs_root_hpa = RAM_BASE + 0x0021_0000;
        let va_code = 0x0040_0000u64;
        let va_data = 0x0040_1000u64;
        let data_a_gpa = 0x0022_0000u64;
        let data_a_hpa = RAM_BASE + 0x0022_0000;
        let hs_nop_hpa = RAM_BASE + 0x0050_0000;
        let hs_fence_hpa = RAM_BASE + 0x0050_1000;
        let vsatp = (SATP_MODE_SV39 << 60) | (5u64 << 44) | (vs_root_gpa >> 12);
        let guest_prog = [
            ld(11, 10, 0),
            addi(13, 13, 1),
            addi(14, 0, 8),
            bne(13, 14, -12),
            ebreak(),
        ];
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &guest_prog);
            write_words(mem, hs_nop_hpa, &[addi(0, 0, 0), ebreak()]);
            write_words(mem, hs_fence_hpa, &fence_seq);
            write_u64(mem, data_a_hpa, 0x1111_AAAA_0000_0001);
            install_gstage_2m(mem, g_root, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
            install_vs_4k(
                mem,
                vs_root_hpa,
                vs_root_gpa,
                va_code,
                code_gpa,
                rwx,
                flags::A | flags::D,
            );
            write_u64(
                mem,
                vs_root_hpa + 0x2000 + (((va_data >> 12) & 0x1FF) * 8),
                make_pte(data_a_gpa >> 12, rwx | flags::A | flags::D),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        let write_gen = fram.lock().unwrap().write_generation_counter();
        let gen_after_setup = write_gen.load(std::sync::atomic::Ordering::Acquire);

        // Phase 1: Enter V=1 and warm resident SoftwareTlb entries.
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            core.state_mut().regs[10] = va_data;
            core.state_mut().regs[13] = 0;
            enter_v1(core, PrivilegeMode::Supervisor, va_code, vsatp, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(
            fast.state().regs[11],
            0x1111_AAAA_0000_0001,
            "{label}: warm load"
        );
        assert_cores_equal(&format!("{label}_warm"), &fast, &fram, &ss, &sram);
        assert_eq!(
            write_gen.load(std::sync::atomic::Ordering::Acquire),
            gen_after_setup,
            "{label}: warm phase must not write RAM"
        );
        fast.sync_tlb_stats_into_fast_stats();
        let warm = fast.fast_stats_mut().unwrap().clone();
        assert!(
            warm.tlb.software_tlb_admissions > 0,
            "{label}: expected SoftwareTlb admissions during warm phase"
        );
        assert!(
            warm.execution.fast_retired_instructions_v1 >= 24,
            "{label}: expected warmed V=1 fast retirements"
        );

        // Phase 2 (no-fence control): Exit to HS-mode, run a NOP (no fence, zero RAM writes),
        // re-enter V=1, and prove the resident SoftwareTlb entry is retained.
        for core in [&mut fast, &mut ss] {
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut()
                .csr
                .set_privilege(PrivilegeMode::Supervisor);
            core.state_mut().virtualized = false;
            core.state_mut().csr.set_virtualized(false);
            core.state_mut().pc = hs_nop_hpa;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(&format!("{label}_after_nop"), &fast, &fram, &ss, &sram);
        for core in [&mut fast, &mut ss] {
            // Re-enter V=1 without rewriting VSATP/HGATP (those CSR writes bump
            // tlb_vs_epoch/tlb_hgatp_epoch even when the value is unchanged).
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut()
                .csr
                .set_privilege(PrivilegeMode::Supervisor);
            core.state_mut().virtualized = true;
            core.state_mut().csr.set_virtualized(true);
            core.state_mut().regs[10] = va_data;
            core.state_mut().regs[11] = 0;
            core.state_mut().regs[13] = 0;
            core.state_mut().pc = va_code;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(
            fast.state().regs[11],
            0x1111_AAAA_0000_0001,
            "{label}: no-fence control load"
        );
        assert_cores_equal(&format!("{label}_nop_control"), &fast, &fram, &ss, &sram);
        assert_eq!(
            write_gen.load(std::sync::atomic::Ordering::Acquire),
            gen_after_setup,
            "{label}: no-fence control must not write RAM"
        );
        fast.sync_tlb_stats_into_fast_stats();
        let ctrl = fast.fast_stats_mut().unwrap().clone();
        assert_eq!(
            ctrl.tlb.software_tlb_misses, warm.tlb.software_tlb_misses,
            "{label}: no-fence control must not miss SoftwareTlb"
        );
        assert_eq!(
            ctrl.tlb.software_tlb_invalidations, warm.tlb.software_tlb_invalidations,
            "{label}: no-fence control must not invalidate SoftwareTlb"
        );
        assert!(
            ctrl.tlb.software_tlb_hits > warm.tlb.software_tlb_hits,
            "{label}: no-fence control must hit retained SoftwareTlb entry"
        );
        assert!(
            ctrl.execution.fast_retired_instructions_v1
                >= warm.execution.fast_retired_instructions_v1 + 24,
            "{label}: no-fence control must retire V=1 instructions fast"
        );

        // Phase 3 (live fence path): Exit to HS-mode, execute the target fence/inval with
        // zero RAM writes, re-enter V=1, and prove the fence itself invalidated the TLB.
        for core in [&mut fast, &mut ss] {
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut()
                .csr
                .set_privilege(PrivilegeMode::Supervisor);
            core.state_mut().virtualized = false;
            core.state_mut().csr.set_virtualized(false);
            core.state_mut().pc = hs_fence_hpa;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(&format!("{label}_after_fence"), &fast, &fram, &ss, &sram);
        assert_eq!(
            write_gen.load(std::sync::atomic::Ordering::Acquire),
            gen_after_setup,
            "{label}: fence phase must not write RAM"
        );
        for core in [&mut fast, &mut ss] {
            // Re-enter V=1 without rewriting VSATP/HGATP so only the fence/inval
            // instruction executed in HS-mode can invalidate SoftwareTlb entries.
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut()
                .csr
                .set_privilege(PrivilegeMode::Supervisor);
            core.state_mut().virtualized = true;
            core.state_mut().csr.set_virtualized(true);
            core.state_mut().regs[10] = va_data;
            core.state_mut().regs[11] = 0;
            core.state_mut().regs[13] = 0;
            core.state_mut().pc = va_code;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 100, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(
            fast.state().regs[11],
            0x1111_AAAA_0000_0001,
            "{label}: post-fence load"
        );
        assert_cores_equal(&format!("{label}_reentered"), &fast, &fram, &ss, &sram);
        assert_eq!(
            write_gen.load(std::sync::atomic::Ordering::Acquire),
            gen_after_setup,
            "{label}: post-fence re-entry must not write RAM"
        );
        let stats = fast.take_fast_stats().unwrap();
        assert!(
            stats.tlb.software_tlb_invalidations > ctrl.tlb.software_tlb_invalidations,
            "{label}: fence must increment software_tlb_invalidations with write_generation unchanged"
        );
        assert!(
            stats.tlb.software_tlb_misses > ctrl.tlb.software_tlb_misses,
            "{label}: re-entered guest access after fence must miss SoftwareTlb"
        );
        assert!(
            stats.execution.fast_retired_instructions_v1
                >= ctrl.execution.fast_retired_instructions_v1 + 24,
            "{label}: post-fence guest loop must retire V=1 instructions fast"
        );
    }
}
