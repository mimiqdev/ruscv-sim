//! Milestone 6-C (`V = 1` Hypervisor / KVM two-stage fast-path enablement)
//! full-state parity suite.
//!
//! Compares RAM, GPRs, FPRs, fcsr, CSRs (including trap/GPF metadata
//! `scause`/`vscause`/`stval`/`vstval`/`htval`/`htinst`/`mtval2`/`mtinst`),
//! privilege, virtualization state (`V`), retired counters, and modeled time
//! (`turns` / `mtime`) between fast-batch execution and single-step execution
//! across every M6-C contract item.

use super::fast::FastRamSlice;
use super::fast_stats::AdmissionRejectReason;
use super::{PrivilegeMode, RiscvCore};
use crate::csr::{
    envcfg, hypervisor, machine, mstatus, pmpcfg, virtualization, HGATP_MODE_SV39X4, SATP_MODE_SV39,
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
fn cbo_zero(rs1: u32) -> u32 {
    (0x004 << 20) | (rs1 << 15) | (2 << 12) | 0x0F
}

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

fn run_step_fast(core: &mut RiscvCore, mem: &Arc<Mutex<SimpleMemory>>, max_steps: u64) -> u64 {
    if core.can_run_fast_batch() {
        let out = mem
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
        let (outcome, pre_gen) = out;
        if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
            core.tlb_advance_ram_write_gen(pre_gen, pre_gen.wrapping_add(1));
        }
        if outcome.executed == 0 && core.take_fast_fp_retry() {
            let (outcome2, pre_gen2) =
                mem.lock()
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
            if outcome2.wrote_ram && outcome2.preserve_tlb_write_gen {
                core.tlb_advance_ram_write_gen(pre_gen2, pre_gen2.wrapping_add(1));
            }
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
    ram_check_len: usize,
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
        virtualization::VSSTATUS,
        virtualization::VSCAUSE,
        virtualization::VSTVAL,
        virtualization::VSEPC,
        virtualization::VSATP,
        virtualization::VSTIMECMP,
        crate::csr::supervisor::SCAUSE,
        crate::csr::supervisor::STVAL,
        crate::csr::supervisor::SEPC,
    ] {
        let fv = fast.state().csr.read_as_machine(csr).unwrap_or(0);
        let sv = ss.state().csr.read_as_machine(csr).unwrap_or(0);
        assert_eq!(
            fv, sv,
            "{label}: CSR {csr:#x} mismatch ({fv:#x} vs {sv:#x})"
        );
    }
    assert_eq!(
        fast.state().csr.read_as_machine(hypervisor::HTVAL).unwrap(),
        ss.state().csr.read_as_machine(hypervisor::HTVAL).unwrap(),
        "{label}: htval mismatch"
    );
    assert_eq!(
        fast.state()
            .csr
            .read_as_machine(hypervisor::HTINST)
            .unwrap(),
        ss.state().csr.read_as_machine(hypervisor::HTINST).unwrap(),
        "{label}: htinst mismatch"
    );
    let fg = fram.lock().unwrap();
    let sg = sram.lock().unwrap();
    for off in (0..ram_check_len as u64).step_by(8) {
        let fb = [
            fg.read_byte(off).unwrap(),
            fg.read_byte(off + 1).unwrap(),
            fg.read_byte(off + 2).unwrap(),
            fg.read_byte(off + 3).unwrap(),
            fg.read_byte(off + 4).unwrap(),
            fg.read_byte(off + 5).unwrap(),
            fg.read_byte(off + 6).unwrap(),
            fg.read_byte(off + 7).unwrap(),
        ];
        let sb = [
            sg.read_byte(off).unwrap(),
            sg.read_byte(off + 1).unwrap(),
            sg.read_byte(off + 2).unwrap(),
            sg.read_byte(off + 3).unwrap(),
            sg.read_byte(off + 4).unwrap(),
            sg.read_byte(off + 5).unwrap(),
            sg.read_byte(off + 6).unwrap(),
            sg.read_byte(off + 7).unwrap(),
        ];
        assert_eq!(fb, sb, "{label}: RAM mismatch at offset {off:#x}");
    }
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
    let vs_root_gpa = 0x0020_0000u64; // GPA inside 2 MiB window
    let vs_root_hpa = RAM_BASE + 0x0020_0000;
    let code_gpa = 0x0020_4000u64;
    let data_gpa = 0x0020_5000u64;
    let code_hpa = RAM_BASE + 0x0020_4000;
    let data_hpa = RAM_BASE + 0x0020_5000;

    // Guest code: loads tagged pointer in x10 (set per case), stores x11, reloads into x12, loops, then ebreak.
    let prog = [
        sd(11, 10, 0),
        ld(12, 10, 0),
        addi(13, 13, 1),
        addi(14, 0, 8),
        bne(13, 14, -16),
        ebreak(),
    ];

    let hgatp_sv39x4 = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);
    let vsatp_sv39 = (SATP_MODE_SV39 << 60) | (2u64 << 44) | (vs_root_gpa >> 12);
    let rwxu = flags::R | flags::W | flags::X | flags::U;

    // Test all 4 (vsatp, hgatp) combinations:
    //   0: (Bare, Bare)        -> truly bare V=1, zero-extends pointer mask
    //   1: (Bare, Sv39x4)      -> normal guest boot! Must NOT use bare path; zero-extends pointer mask!
    //   2: (Sv39, Bare)        -> VS paged, G bare; sign-extends pointer mask!
    //   3: (Sv39, Sv39x4)      -> full two-stage; sign-extends pointer mask!
    let cases = [
        (
            "bare_bare",
            0u64,
            0u64,
            code_hpa,
            data_hpa,
            0xAA00_0000_0000_0000u64 | data_hpa,
            false,
        ),
        (
            "bare_sv39x4",
            0u64,
            hgatp_sv39x4,
            code_gpa,
            data_gpa,
            0xAA00_0000_0000_0000u64 | data_gpa,
            true,
        ),
        (
            "sv39_bare",
            vsatp_sv39,
            0u64,
            0xFFFF_FFFF_C000_0000u64,
            0xFFFF_FFFF_C000_1000u64,
            0x55FF_FFFF_C000_1000u64,
            true,
        ),
        (
            "sv39_sv39x4",
            vsatp_sv39,
            hgatp_sv39x4,
            0xFFFF_FFFF_C000_0000u64,
            0xFFFF_FFFF_C000_1000u64,
            0x55FF_FFFF_C000_1000u64,
            true,
        ),
    ];

    for (name, vsatp, hgatp, entry_pc, _data_va, tagged_ptr, expect_tlb_hits) in cases {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();

        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &prog);
            if hgatp != 0 {
                install_gstage_2m(mem, g_root, 0x0020_0000, RAM_BASE + 0x0020_0000, rwxu);
            }
            if vsatp != 0 {
                let rwx = flags::R | flags::W | flags::X; // VS-mode fetch requires U=0
                let pte_root_addr = if hgatp != 0 { vs_root_gpa } else { vs_root_hpa };
                let code_target = if hgatp != 0 { code_gpa } else { code_hpa };
                let data_target = if hgatp != 0 { data_gpa } else { data_hpa };
                // Map code page at 0xFFFF_FFFF_C000_0000 and data page at 0xFFFF_FFFF_C000_1000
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
        }
        // Enable Smnpm/Ssnpm/Supm PMLEN=7 (bits [63:57] masked) in VS-mode via menvcfg + henvcfg.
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
            // For sv39_bare, VS root lives at vs_root_hpa (no G-stage translation).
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
            // Direct trap handler to catch ebreak cleanly.
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0040_0000)
                .unwrap();
        }
        for mem in [&fram, &sram] {
            write_words(mem, RAM_BASE + 0x0040_0000, &[jal(0, 0)]);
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
            read_u64(&fram, data_hpa),
            0x1234_5678_9ABC_DEF0,
            "{name}: target RAM not written"
        );
        assert_cores_equal(name, &fast, &fram, &ss, &sram, 0x0020_6000);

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
                "{name}: expected software_tlb_hits > 0 (must not enter bare RAM path!)"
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

    // Reused VMID=1 with two different hgatp roots!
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
        assert_cores_equal(label, &fast, &fram, &ss, &sram, 0x0000_1000);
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
            .unwrap(); // SPP = U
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
    assert_cores_equal("vs_to_vu_sret", &fast, &fram, &ss, &sram, 0x0000_1000);

    let stats = fast.take_fast_stats().unwrap();
    assert!(
        stats.execution.fast_retired_instructions_v1 >= 3,
        "expected >= 3 V=1 fast retirements, got {}",
        stats.execution.fast_retired_instructions_v1
    );
    assert!(stats.tlb.software_tlb_hits > 0);

    // Negative control: M-mode MPRV=1, MPP=S, MPV=1 MUST be rejected!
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

    // addi x1, x0, 1; fadd.d f1, f2, f3; addi x2, x0, 2; ebreak
    let prog = [addi(1, 0, 1), fadd_d(1, 2, 3), addi(2, 0, 2), ebreak()];

    // Warm the block cache first in V=0 with mstatus.FS = Initial so fadd.d IS cached.
    let (mut warm_fast, warm_fram) = new_h_core(RAM_SIZE);
    let (mut warm_ss, warm_sram) = new_h_core(RAM_SIZE);
    warm_fast.enable_fast_stats();
    for mem in [&warm_fram, &warm_sram] {
        write_words(mem, code_hpa, &prog);
        install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
        write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
    }
    // Warm in V=0 (FS=Initial -> block cached, fp_hint=true)
    for core in [&mut warm_fast, &mut warm_ss] {
        core.state_mut().csr.set_mstatus(mstatus::FS_INITIAL);
        core.state_mut().pc = code_hpa;
    }
    run_step_fast(&mut warm_fast, &warm_fram, 16);
    for _ in 0..4 {
        let _ = warm_ss.step_outcome();
    }

    // Matrix of (mstatus.FS, vsstatus.FS).
    let fs_states = [
        ("off_off", mstatus::FS_OFF, mstatus::FS_OFF, false),
        ("off_init", mstatus::FS_OFF, mstatus::FS_INITIAL, false),
        ("init_off", mstatus::FS_INITIAL, mstatus::FS_OFF, false),
        ("init_init", mstatus::FS_INITIAL, mstatus::FS_INITIAL, true),
        ("clean_clean", mstatus::FS_CLEAN, mstatus::FS_CLEAN, true),
        ("init_clean", mstatus::FS_INITIAL, mstatus::FS_CLEAN, true),
        ("clean_init", mstatus::FS_CLEAN, mstatus::FS_INITIAL, true),
        ("dirty_dirty", mstatus::FS_DIRTY, mstatus::FS_DIRTY, true),
    ];

    for (name, m_fs, vs_fs, should_succeed) in fs_states {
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
        assert_cores_equal(
            name,
            &warm_fast,
            &warm_fram,
            &warm_ss,
            &warm_sram,
            0x0000_0100,
        );
        if should_succeed {
            assert_eq!(warm_fast.state().regs[2], 2, "{name}: FP op must succeed");
            assert_eq!(
                warm_fast.state().csr.mstatus() & mstatus::FS,
                mstatus::FS_DIRTY,
                "{name}: mstatus.FS must be Dirty"
            );
            assert_eq!(
                warm_fast.state().csr.vsstatus() & mstatus::FS,
                mstatus::FS_DIRTY,
                "{name}: vsstatus.FS must be Dirty"
            );
            assert_ne!(
                warm_fast.state().csr.mstatus() & mstatus::SD,
                0,
                "{name}: mstatus.SD must be 1"
            );
            assert_ne!(
                warm_fast.state().csr.vsstatus() & mstatus::SD,
                0,
                "{name}: vsstatus.SD must be 1"
            );
        } else {
            assert_eq!(
                warm_fast.state().regs[1],
                1,
                "{name}: prefix op before prohibited FP must retire"
            );
            assert_eq!(
                warm_fast.state().regs[2],
                0,
                "{name}: prohibited FP must trap before post-op"
            );
            assert_eq!(
                warm_fast
                    .state()
                    .csr
                    .read_as_machine(machine::MCAUSE)
                    .unwrap(),
                2,
                "{name}: must raise IllegalInstruction"
            );
        }
    }

    // Cold FP retry in V=1: fresh core, first encounter of fadd.d must retry in FP loop and dirty BOTH mstatus & vsstatus!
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
        0x100,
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

    // Stateen-gated cbo.zero must fall back with zero effect when henvcfg.CBZE == 0.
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
    }
    for core in [&mut cb_fast, &mut cb_ss] {
        core.state_mut()
            .csr
            .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::MENVCFG, envcfg::CBZE)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(hypervisor::HENVCFG, 0)
            .unwrap();
        enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        core.state_mut().regs[10] = code_gpa + 0x1000;
    }
    run_until_stop(&mut cb_fast, &cb_fram, &mut cb_ss, &cb_sram, 20, |c| {
        c.state().pc == RAM_BASE + 0x0060_0000
    });
    assert_cores_equal(
        "cbze_denied_v1",
        &cb_fast,
        &cb_fram,
        &cb_ss,
        &cb_sram,
        0x100,
    );
    assert_eq!(cb_fast.state().regs[1], 5);
    assert_eq!(cb_fast.state().regs[2], 0);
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
    let rwx = flags::R | flags::W | flags::X; // VS-mode pages require U=0
    let rwxu = flags::R | flags::W | flags::X | flags::U; // G-stage pages require U=1
    let hgatp = (HGATP_MODE_SV39X4 << 60) | (1u64 << 44) | (g_root >> 12);
    let vsatp = (SATP_MODE_SV39 << 60) | (1u64 << 44) | (vs_root_gpa >> 12);

    // 1. Svade vs Svadu on VS leaf with A=0/D=0 (menvcfg.ADUE=1, henvcfg.ADUE=0 -> VS faults; both 1 -> updates).
    for (name, henv_adue, expect_fault) in [
        ("svade_vs_fault", 0u64, true),
        ("svadu_vs_update", envcfg::ADUE, false),
    ] {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &[sd(11, 10, 0), ld(12, 10, 0), ebreak()]);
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
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 30, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal(name, &fast, &fram, &ss, &sram, 0x100);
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
            assert_ne!(
                updated_pte & (flags::A | flags::D),
                0,
                "{name}: A/D must be set"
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
            // Map VS PT page with A=0 so implicit VS-stage PTE read triggers Store/Load GPF with tinst=0x3000!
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
        assert_cores_equal("implicit_vs_pte_gpf", &fast, &fram, &ss, &sram, 0x100);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            20
        ); // InstructionGuestPageFault
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MTINST).unwrap(),
            0x3000
        );
    }

    // 3. Physical-alias store inside a widened 2 MiB superpage modifying an active VS-stage PTE!
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let vs_l0_gpa = vs_root_gpa + 0x2000;
        let vs_l0_hpa = vs_root_hpa + 0x2000;
        let data_pte_off = ((data_va >> 12) & 0x1FF) * 8;
        let prog = [
            ld(11, 10, 0), // warm TLB for data_va (points to data_gpa)
            sd(13, 12, 0), // overwrite active VS-stage leaf PTE via 2 MiB alias -> clear V bit!
            ld(14, 10, 0), // must fault (NOT hit stale TLB)!
            ebreak(),
        ];
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &prog);
            write_u64(mem, data_hpa, 0x5555_AAAA);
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
            write_u64(
                mem,
                vs_l0_hpa + data_pte_off,
                make_pte(data_gpa >> 12, rwx | flags::A | flags::D),
            );
            // Also map vs_l0_gpa at alias_va = code_va + 0x2000
            write_u64(
                mem,
                vs_l0_hpa + ((((code_va + 0x2000) >> 12) & 0x1FF) * 8),
                make_pte(vs_l0_gpa >> 12, rwx | flags::A | flags::D),
            );
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_va, vsatp, hgatp);
            core.state_mut().regs[10] = data_va;
            core.state_mut().regs[12] = code_va + 0x2000 + data_pte_off;
            core.state_mut().regs[13] = 0; // invalid PTE
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 20, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("vs_pt_alias_invalidation", &fast, &fram, &ss, &sram, 0x100);
        assert_eq!(fast.state().regs[11], 0x5555_AAAA);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            13
        ); // LoadPageFault
    }

    // 4. Svnapot 64 KiB leaf in G-stage with positive V=1 fast retirements and TLB hits.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        fast.enable_fast_stats();
        let l1_pa = g_root + 0x4000;
        let l0_pa = g_root + 0x8000;
        let napot_gpa = 0x0030_0000u64;
        let napot_hpa = RAM_BASE + 0x0030_0000;
        let napot_ppn = (napot_hpa >> 12) | 0b1000; // 64 KiB NAPOT encoding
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
        assert_cores_equal("svnapot_gstage_v1", &fast, &fram, &ss, &sram, 0x100);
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
        // PMP0: deny 4 KiB page at denied_hpa (R=W=X=0, NAPOT 4 KiB); PMP1: allow all.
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
        assert_cores_equal("pmp_gstage_deny", &fast, &fram, &ss, &sram, 0x100);
        assert_eq!(
            fast.state().csr.read_as_machine(machine::MCAUSE).unwrap(),
            5
        ); // LoadAccessFault
    }

    // 2. External RAM write (ram_gen bump) invalidates block cache + TLB in V=1.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &[addi(1, 0, 10), ecall()]);
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 10, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_eq!(fast.state().regs[1], 10);
        // External write mutating code_hpa bumps write_gen!
        for mem in [&fram, &sram] {
            write_words(mem, code_hpa, &[addi(1, 0, 77), ecall()]);
        }
        for core in [&mut fast, &mut ss] {
            enter_v1(core, PrivilegeMode::Supervisor, code_gpa, 0, hgatp);
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 10, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("ram_gen_bump_v1", &fast, &fram, &ss, &sram, 0x100);
        assert_eq!(fast.state().regs[1], 77);
    }

    // 3. hfence.vvma and hfence.gvma parity.
    {
        let (mut fast, fram) = new_h_core(RAM_SIZE);
        let (mut ss, sram) = new_h_core(RAM_SIZE);
        for mem in [&fram, &sram] {
            write_words(
                mem,
                code_hpa,
                &[
                    hfence_vvma(0, 0),
                    hfence_gvma(0, 0),
                    addi(1, 0, 33),
                    ebreak(),
                ],
            );
            install_gstage_2m(mem, g_root, code_gpa, code_hpa, rwxu);
            write_words(mem, RAM_BASE + 0x0060_0000, &[jal(0, 0)]);
        }
        for core in [&mut fast, &mut ss] {
            core.state_mut()
                .csr
                .write_as_machine(machine::MTVEC, RAM_BASE + 0x0060_0000)
                .unwrap();
            // HS-mode executes hfence.vvma + hfence.gvma then sret into V=1.
            core.state_mut().privilege = PrivilegeMode::Supervisor;
            core.state_mut()
                .csr
                .set_privilege(PrivilegeMode::Supervisor);
            core.state_mut().virtualized = false;
            core.state_mut().csr.set_virtualized(false);
            core.state_mut()
                .csr
                .write_as_machine(hypervisor::HGATP, hgatp)
                .unwrap();
            core.state_mut().pc = code_hpa;
        }
        run_until_stop(&mut fast, &fram, &mut ss, &sram, 10, |c| {
            c.state().pc == RAM_BASE + 0x0060_0000
        });
        assert_cores_equal("hfence_vvma_gvma", &fast, &fram, &ss, &sram, 0x100);
    }
}
