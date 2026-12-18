#![allow(dead_code)]
mod common;

use common::public_elf::{self as elf, addi, lui, ori, sd, slli, BASE, TOHOST};
use ruscv_sim::core::CoreState;
use ruscv_sim::csr::{
    envcfg, hstatus, hypervisor, machine, mhpmevent, mstatus, stateen, supervisor, virtualization,
    MISA_H_BIT,
};
use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::{load_and_run_image_with_config_and_rx, RiscVSimulator};
use ruscv_sim::ext::{
    CompositionRoute, ContextStatusClass, ExtensionClass, ExtensionConfigError,
    ExtensionDescriptor, ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId,
    ExtensionInstruction, ExtensionRegistry, IsaExtension, TransactionBudget,
};
use ruscv_sim::isa::{IsaProfile, MaxPagingMode, PmpEntries};
use ruscv_sim::machine::{Machine, MachineConfig, PlatformKind};
use ruscv_sim::mmu::pte::flags;
use ruscv_sim::{Transport, ZeroDelayRam};
use std::process::Command;
use std::sync::Arc;

#[test]
fn public_ad_builders_reject_enabling_capabilities_outside_rva23s64() {
    let isa = IsaProfile::Rva23U64;
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &[0; 4096]).unwrap());
    for (svade, svadu) in [(true, false), (false, true)] {
        let mut config = MachineConfig::new(PlatformKind::Flat)
            .with_svade(svade)
            .with_svadu(svadu);
        config.isa = isa;
        let error = Machine::new(config)
            .install(image.clone())
            .expect_err("Machine accepted an A/D capability on a legacy preset");
        assert!(error.to_string().contains("requires rva23s64"));
        let Err(error) = RiscVSimulator::new_with_ad_capabilities(4096, isa, svade, svadu) else {
            panic!("flat simulator accepted Svade={svade}, Svadu={svadu} on {isa:?}");
        };
        assert!(error.to_string().contains("requires rva23s64"));
    }
    assert!(RiscVSimulator::new_with_ad_capabilities(4096, isa, false, false).is_ok());
}

fn csrr(rd: u8, csr: u16) -> u32 {
    (u32::from(csr) << 20) | (0b010 << 12) | (u32::from(rd) << 7) | 0x73
}

fn csrw(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b001 << 12) | 0x73
}

fn csrs(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b010 << 12) | 0x73
}

fn csrc(csr: u16, rs1: u8) -> u32 {
    (u32::from(csr) << 20) | (u32::from(rs1) << 15) | (0b011 << 12) | 0x73
}

fn add(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x33
}

fn and_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    add(rd, rs1, rs2) | (0b111 << 12)
}

fn or_reg(rd: u8, rs1: u8, rs2: u8) -> u32 {
    add(rd, rs1, rs2) | (0b110 << 12)
}

fn sh2add(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (0b001_0000 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b100 << 12)
        | (u32::from(rd) << 7)
        | 0x33
}

fn czero_eqz(rd: u8, rs1: u8, rs2: u8) -> u32 {
    (0b000_0111 << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b101 << 12)
        | (u32::from(rd) << 7)
        | 0x33
}

fn srli(rd: u8, rs1: u8, shamt: u8) -> u32 {
    (u32::from(shamt & 63) << 20)
        | (u32::from(rs1) << 15)
        | (0b101 << 12)
        | (u32::from(rd) << 7)
        | 0x13
}

fn ld(rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (0b011 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn lw(rd: u8, rs1: u8, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20)
        | (u32::from(rs1) << 15)
        | (0b010 << 12)
        | (u32::from(rd) << 7)
        | 0x03
}

fn sw(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let imm12 = (imm as u32) & 0xfff;
    ((imm12 >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (0b010 << 12)
        | ((imm12 & 0x1f) << 7)
        | 0x23
}

fn beq(rs1: u8, rs2: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3f) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (((imm >> 1) & 0xf) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63
}

fn bne(rs1: u8, rs2: u8, offset: i32) -> u32 {
    beq(rs1, rs2, offset) | (1 << 12)
}

fn jal(rd: u8, offset: i32) -> u32 {
    let imm = offset as u32;
    (((imm >> 20) & 1) << 31)
        | (((imm >> 1) & 0x3ff) << 21)
        | (((imm >> 11) & 1) << 20)
        | (((imm >> 12) & 0xff) << 12)
        | (u32::from(rd) << 7)
        | 0x6f
}

fn mret() -> u32 {
    0x3020_0073
}

fn sret() -> u32 {
    0x1020_0073
}

fn ecall() -> u32 {
    0x0000_0073
}

fn sfence_w_inval() -> u32 {
    0x1800_0073
}

fn sinval_vma(rs1: u8, rs2: u8) -> u32 {
    0x1600_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn sfence_inval_ir() -> u32 {
    0x1810_0073
}

fn hinval_vvma(rs1: u8, rs2: u8) -> u32 {
    0x2600_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn hinval_gvma(rs1: u8, rs2: u8) -> u32 {
    0x6600_0073 | (u32::from(rs2) << 20) | (u32::from(rs1) << 15)
}

fn hlv_w(rd: u8, rs1: u8) -> u32 {
    (0x34 << 25) | (u32::from(rs1) << 15) | (4 << 12) | (u32::from(rd) << 7) | 0x73
}

fn hsv_w(rs2: u8, rs1: u8) -> u32 {
    (0x35 << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | (4 << 12) | 0x73
}

fn cbo_zero(rs1: u8) -> u32 {
    (0x004 << 20) | (u32::from(rs1) << 15) | (0b010 << 12) | 0x0F
}

fn vsetvli(rd: u8, rs1: u8, vtypei: u32) -> u32 {
    ((vtypei & 0x7ff) << 20) | (u32::from(rs1) << 15) | (0b111 << 12) | (u32::from(rd) << 7) | 0x57
}

fn vmv_v_x(vd: u8, rs1: u8) -> u32 {
    (0b010_111 << 26)
        | (1 << 25)
        | (u32::from(rs1) << 15)
        | (0b100 << 12)
        | (u32::from(vd) << 7)
        | 0x57
}

fn vbrev_v(vd: u8, vs2: u8) -> u32 {
    (0b010010 << 26)
        | (1 << 25)
        | (u32::from(vs2) << 20)
        | (0b01010 << 15)
        | (0b010 << 12)
        | (u32::from(vd) << 7)
        | 0x57
}

fn vfmv_f_s(rd: u8, vs2: u8) -> u32 {
    (0b010000 << 26)
        | (1 << 25)
        | (u32::from(vs2) << 20)
        | (0b001 << 12)
        | (u32::from(rd) << 7)
        | 0x57
}

fn vfwcvt_f_f_v(vd: u8, vs2: u8) -> u32 {
    (0b010010 << 26)
        | (1 << 25)
        | (u32::from(vs2) << 20)
        | (0b01100 << 15)
        | (0b001 << 12)
        | (u32::from(vd) << 7)
        | 0x57
}

fn vmv_x_s(rd: u8, vs2: u8) -> u32 {
    (0b010000 << 26)
        | (1 << 25)
        | (u32::from(vs2) << 20)
        | (0b010 << 12)
        | (u32::from(rd) << 7)
        | 0x57
}

fn fmv_w_x(rd: u8, rs1: u8) -> u32 {
    (0b1111000 << 25) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x53
}

fn fmv_x_w(rd: u8, rs1: u8) -> u32 {
    (0b1110000 << 25) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x53
}

fn push_li64(code: &mut Vec<u32>, rd: u8, val: u64) {
    let lo12 = (val as i64) << 52 >> 52;
    let hi = val.wrapping_sub(lo12 as u64);
    let hi32 = (hi >> 32) as u32;
    let mid20 = ((hi >> 12) & 0xf_ffff) as u32;
    let hi_lo12 = ((hi >> 20) << 20) >> 52;
    let _ = hi_lo12;
    if hi == 0 {
        code.push(addi(rd, 0, lo12 as i32));
        return;
    }
    if ((val as i64) << 32 >> 32) as u64 == val {
        let upper = ((val.wrapping_sub(lo12 as u64) >> 12) & 0xf_ffff) as u32;
        code.push(lui(rd, upper));
        if lo12 != 0 {
            code.push(addi(rd, rd, lo12 as i32));
        }
        return;
    }
    let _ = (hi32, mid20);
    // Load arbitrary 64-bit constant cleanly via 11-bit chunks.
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

fn push_halt_tohost(code: &mut Vec<u32>, payload: u64) {
    push_li64(code, 30, TOHOST);
    push_li64(code, 31, payload);
    code.push(sd(31, 30, 0));
    code.push(jal(0, 0));
}

const FAIL_BRANCH_PLACEHOLDER: u32 = 0xDEAD_1063;

fn push_fail_if_ne(code: &mut Vec<u32>, rs1: u8, rs2: u8) {
    let _ = FAIL_BRANCH_PLACEHOLDER;
    // Tag unresolved bne with rd-less placeholder by marking bits [11:7] = 0 and using bne(..., 0).
    code.push(bne(rs1, rs2, 0));
}

fn patch_fail_branches(code: &mut [u32], fail_idx: usize) {
    for (idx, word) in code.iter_mut().enumerate() {
        if idx < fail_idx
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

#[test]
fn rva23s64_preset_capabilities_and_legacy_profiles_preserved() {
    let sim = RiscVSimulator::new_with_isa(0x4000, IsaProfile::Rva23S64);
    assert_eq!(sim.max_paging_mode(), MaxPagingMode::Sv57);
    assert_eq!(sim.pmp_entries(), PmpEntries::Sixteen);
    assert!(sim.pointer_masking());
    assert!(sim.svinval());
    assert!(sim.svnapot());
    assert!(sim.svade());
    assert!(!sim.svadu());
    assert!(sim.ssstateen());
    assert!(sim.sscofpmf());
    assert!(sim.hypervisor());
    assert_eq!(
        sim.read_csr_as_machine(machine::MISA).unwrap(),
        0x8000_0000_0034_11AD
    );
    // At reset, satp/vsatp/hgatp MUST start Bare.
    assert_eq!(sim.read_csr_as_machine(supervisor::SATP).unwrap(), 0);
    assert_eq!(sim.read_csr_as_machine(virtualization::VSATP).unwrap(), 0);
    assert_eq!(sim.read_csr_as_machine(hypervisor::HGATP).unwrap(), 0);

    // Legacy profiles preserve exact pre-existing defaults.
    for (isa, exp_paging, exp_pm) in [
        (IsaProfile::Rv64ima, MaxPagingMode::Sv39, false),
        (IsaProfile::Rv64imac, MaxPagingMode::Sv39, false),
        (IsaProfile::Rv64imafd, MaxPagingMode::Sv39, false),
        (IsaProfile::Rv64imafdc, MaxPagingMode::Sv39, false),
        (IsaProfile::Rva23Scalar, MaxPagingMode::Sv57, false),
        (IsaProfile::Rva23U64, MaxPagingMode::Sv57, true),
    ] {
        let s = RiscVSimulator::new_with_isa(0x4000, isa);
        assert_eq!(s.max_paging_mode(), exp_paging, "{isa:?}");
        assert_eq!(s.pmp_entries(), PmpEntries::Disabled, "{isa:?}");
        assert_eq!(s.pointer_masking(), exp_pm, "{isa:?}");
        assert!(!s.svinval(), "{isa:?}");
        assert!(!s.svnapot(), "{isa:?}");
        assert!(!s.svade(), "{isa:?}");
        assert!(!s.svadu(), "{isa:?}");
        assert!(!s.ssstateen(), "{isa:?}");
        assert!(!s.sscofpmf(), "{isa:?}");
        assert!(!s.hypervisor(), "{isa:?}");
    }

    // MachineConfig overrides apply cleanly on top of IsaProfile::Rva23S64.
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv48)
        .with_pmp_entries(PmpEntries::Disabled)
        .with_pointer_masking(false)
        .with_svinval(false)
        .with_svnapot(false)
        .with_ssstateen(false)
        .with_sscofpmf(false)
        .with_hypervisor(false);
    cfg.isa = IsaProfile::Rva23S64;
    let m = Machine::new(cfg);
    m.install(Arc::new(
        LoadImage::from_raw_binary(BASE, BASE, &[0u8; 4096]).unwrap(),
    ))
    .unwrap();
    let snap = m.inspect().unwrap().hart;
    assert_eq!(snap.csr.max_paging_mode(), MaxPagingMode::Sv48);
    assert_eq!(snap.csr.pmp_entries(), PmpEntries::Disabled);
    assert!(!snap.csr.pointer_masking());
    assert!(!snap.csr.svinval());
    assert!(!snap.csr.svnapot());
    assert!(!snap.csr.ssstateen());
    assert!(!snap.csr.sscofpmf());
    assert!(!snap.csr.hypervisor());
    assert_eq!(
        snap.csr.read_as_machine(machine::MISA).unwrap() & MISA_H_BIT,
        0
    );

    // Forged RVV replacement is rejected on Rva23S64 just like Rva23U64, while with_rvv(256)
    // preserves all mandatory RVA23 vector sub-extensions (Zvbb + Zvfhmin).
    let plain_rvv_256 = ruscv_sim::ext::rvv_extension(256).unwrap();
    let err = ExtensionRegistry::build(
        IsaProfile::Rva23S64,
        CompositionRoute::Bounded,
        vec![plain_rvv_256],
    )
    .expect_err("plain RVV without Zvbb/Zvfhmin must be rejected on Rva23S64");
    assert!(matches!(
        err,
        ExtensionConfigError::DuplicateExtensionId(_)
            | ExtensionConfigError::DuplicateVectorVsExtension { .. }
            | ExtensionConfigError::EncodingConflict { .. }
    ));

    #[derive(Debug)]
    struct FakeRvvExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for FakeRvvExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _inst: ExtensionInstruction,
            _host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            unreachable!()
        }
    }
    let fake_rvv: Arc<dyn IsaExtension> = Arc::new(FakeRvvExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("rvv", "other"),
            class: ExtensionClass::Custom,
            encodings: Vec::new(),
            csrs: Vec::new(),
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let fake_reg = ExtensionRegistry::build(
        IsaProfile::Rva23S64,
        CompositionRoute::Bounded,
        vec![fake_rvv],
    )
    .unwrap();
    assert!(fake_reg.has_vector_vs());

    // Exact forged `rvv@1.0` custom extension must be rejected (cannot displace built-in RVV).
    let forged_rvv_v1: Arc<dyn IsaExtension> = Arc::new(FakeRvvExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("rvv", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rva23S64,
            CompositionRoute::Bounded,
            vec![forged_rvv_v1],
        ),
        Err(ruscv_sim::ext::ExtensionConfigError::DuplicateExtensionId(
            _
        ))
    ));

    // Convenience constructors must honor Rva23S64's default capabilities (H, Svinval, Ssstateen, Sscofpmf).
    assert!(ruscv_sim::ext::oracle::is_base_csr_occupied(
        IsaProfile::Rva23S64,
        0x600
    ));
    let default_s64_reg =
        ExtensionRegistry::build(IsaProfile::Rva23S64, CompositionRoute::Bounded, vec![]).unwrap();
    assert!(default_s64_reg.hypervisor());
    assert_eq!(default_s64_reg.composed_misa(), 0x8000_0000_0034_11AD);

    // `with_rvv_128()` must also preserve mandatory RVA23 vector features without DuplicateExtensionId.
    let mut rvv128_cfg = MachineConfig::new(PlatformKind::Native);
    rvv128_cfg.isa = IsaProfile::Rva23S64;
    let rvv128_cfg = rvv128_cfg.with_rvv_128();
    let reg_128 = ExtensionRegistry::build(
        rvv128_cfg.isa,
        CompositionRoute::Bounded,
        rvv128_cfg.extensions,
    )
    .unwrap();
    assert_eq!(reg_128.composed_misa(), 0x8000_0000_0034_11AD);

    let mut vlen_cfg = MachineConfig::new(PlatformKind::Native);
    vlen_cfg.isa = IsaProfile::Rva23S64;
    let vlen_cfg = vlen_cfg.with_rvv(256).unwrap();
    let reg_256 =
        ExtensionRegistry::build(vlen_cfg.isa, CompositionRoute::Bounded, vlen_cfg.extensions)
            .unwrap();
    assert!(reg_256.hypervisor());
    assert_eq!(reg_256.composed_misa(), 0x8000_0000_0034_11AD);
    let claims: usize = reg_256
        .extensions()
        .iter()
        .filter(|e| e.descriptor().id == ExtensionId::new("rvv", "1.0"))
        .map(|e| e.descriptor().encodings.len())
        .sum();
    assert_eq!(claims, 386);

    // Profile switching must preserve explicit capability overrides even when an override
    // coincides with an intermediate preset's default.
    let mut core = ruscv_sim::core::RiscvCore::new_with_memory(0x10_0000);
    core.set_hypervisor(true).unwrap();
    core.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    assert!(core.hypervisor());
    core.set_isa_profile(IsaProfile::Rva23U64).unwrap();
    assert!(
        core.hypervisor(),
        "explicit set_hypervisor(true) must survive Rva23S64 -> Rva23U64 switch"
    );

    let mut core_off = ruscv_sim::core::RiscvCore::new_with_memory(0x10_0000);
    core_off.set_hypervisor(false).unwrap();
    core_off.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    assert!(
        !core_off.hypervisor(),
        "explicit set_hypervisor(false) must survive switch into Rva23S64"
    );

    let mut core_default = ruscv_sim::core::RiscvCore::new_with_memory(0x10_0000);
    core_default.set_isa_profile(IsaProfile::Rva23S64).unwrap();
    assert!(core_default.hypervisor());
    core_default.set_isa_profile(IsaProfile::Rva23U64).unwrap();
    assert!(
        !core_default.hypervisor(),
        "unoverridden capability must follow each preset's default"
    );

    // Explicit `compose_isa_with_paging` must record paging override provenance across
    // same-profile recomposition, prior paging setter replacement, and profile switches.
    let mut core_paging = ruscv_sim::core::RiscvCore::new_with_memory(0x10_0000);
    core_paging
        .compose_isa_with_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv48,
            vec![],
            CompositionRoute::Bounded,
        )
        .unwrap();
    assert_eq!(core_paging.max_paging_mode(), MaxPagingMode::Sv48);
    core_paging
        .compose_isa(IsaProfile::Rva23S64, vec![], CompositionRoute::Bounded)
        .unwrap();
    assert_eq!(
        core_paging.max_paging_mode(),
        MaxPagingMode::Sv48,
        "explicit compose_isa_with_paging(Sv48) must survive same-profile compose_isa"
    );
    core_paging.set_isa_profile(IsaProfile::Rva23U64).unwrap();
    assert_eq!(
        core_paging.max_paging_mode(),
        MaxPagingMode::Sv48,
        "explicit compose_isa_with_paging(Sv48) must survive profile switch to Rva23U64"
    );

    let mut core_paging_replace = ruscv_sim::core::RiscvCore::new_with_memory(0x10_0000);
    core_paging_replace
        .set_max_paging_mode(MaxPagingMode::Sv39)
        .unwrap();
    core_paging_replace
        .compose_isa_with_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv48,
            vec![],
            CompositionRoute::Bounded,
        )
        .unwrap();
    core_paging_replace
        .compose_isa(IsaProfile::Rva23S64, vec![], CompositionRoute::Bounded)
        .unwrap();
    assert_eq!(
        core_paging_replace.max_paging_mode(),
        MaxPagingMode::Sv48,
        "compose_isa_with_paging(Sv48) must supersede prior set_max_paging_mode(Sv39)"
    );

    // Public transaction-bound and encoding-collision helpers must honor Rva23S64 defaults
    // (and registry hypervisor state when supplied) while preserving explicit overrides.
    let reg_s64 =
        ExtensionRegistry::build(IsaProfile::Rva23S64, CompositionRoute::Bounded, vec![]).unwrap();
    let reg_s64_no_h = ExtensionRegistry::build_with_all_capabilities(
        IsaProfile::Rva23S64,
        MaxPagingMode::Sv57,
        true,
        true,
        true,
        false,
        CompositionRoute::Bounded,
        vec![],
    )
    .unwrap();
    assert_eq!(
        ruscv_sim::ext::oracle::worst_case_fetch_transactions_for_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
        ),
        ruscv_sim::ext::oracle::worst_case_fetch_transactions_for_paging_and_hypervisor(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            true,
        )
    );
    assert_eq!(
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_for_composition_with_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            Some(&reg_s64),
        ),
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            true,
            Some(&reg_s64),
        )
    );
    assert_eq!(
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_for_composition_with_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            Some(&reg_s64_no_h),
        ),
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_for_composition_with_paging_and_hypervisor(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            false,
            Some(&reg_s64_no_h),
        )
    );
    assert_eq!(
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_with_resumable_and_paging(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            true,
        ),
        ruscv_sim::ext::oracle::bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
            IsaProfile::Rva23S64,
            MaxPagingMode::Sv57,
            true,
            true,
        )
    );
    for word in [0x1600_0073u32, 0x2200_0073u32, 0x2600_0073u32] {
        let claim = ruscv_sim::ext::EncodingClaim::new_32(u32::MAX, word);
        assert_eq!(
            ruscv_sim::ext::oracle::find_base_encoding_collision(IsaProfile::Rva23S64, claim),
            ruscv_sim::ext::oracle::find_base_encoding_collision_with_capabilities(
                IsaProfile::Rva23S64,
                true,
                true,
                claim,
            )
        );
    }
}

fn build_rva23s64_full_elf() -> Vec<u8> {
    // RAM span: 0x8000_0000 .. 0x8020_0000 (2 MiB).
    // Layout:
    //   0x8000_0000: code
    //   0x8000_1000: tohost
    //   0x8001_0000: S-mode Sv57 root PT (4 KiB)
    //   0x8001_1000: S-mode Sv57 L3 PT (4 KiB)
    //   0x8001_2000: S-mode Sv57 L2 PT (4 KiB)
    //   0x8001_3000: S-mode Sv57 L1 PT (4 KiB)
    //   0x8001_4000: S-mode Sv57 L0 PT (4 KiB, Svnapot 64 KiB)
    //   0x8002_0000: 64 KiB aligned backing block (for Svnapot)
    //   0x8004_0000: G-stage Sv48x4 root PT (16 KiB)
    //   0x8004_4000: VS-stage Sv48 root PT (4 KiB)
    //   0x8004_5000: VS-stage Sv48 L2 PT (4 KiB)
    //   0x8004_6000: VS-stage Sv48 L1 PT (4 KiB)
    //   0x8004_7000: VS-stage Sv48 L0 PT (4 KiB)
    //   0x8005_0000: Guest data page (GPA 0x8005_0000 -> HPA 0x8005_0000)
    //   0x8006_0000: Unmapped GPA (for Shtvala GPF tests)
    //   0x8007_0000: Misaligned data scratch
    let s_root = BASE + 0x1_0000;
    let s_l3 = BASE + 0x1_1000;
    let s_l2 = BASE + 0x1_2000;
    let s_l1 = BASE + 0x1_3000;
    let s_l0 = BASE + 0x1_4000;
    let napot_pa = BASE + 0x2_0000;
    let g_root = BASE + 0x4_0000;
    let vs_root = BASE + 0x4_4000;
    let vs_l2 = BASE + 0x4_5000;
    let vs_l1 = BASE + 0x4_6000;
    let vs_l0 = BASE + 0x4_7000;
    let g_data_pa = BASE + 0x5_0000;
    let unmapped_gpa = BASE + 0x6_0000;
    let scratch_pa = BASE + 0x7_0000;

    let mut code: Vec<u32> = Vec::new();
    // [0] jump to main
    code.push(jal(0, 0));

    // M-mode trap handler at [1]:
    //   Handles ECALL from S/VS (causes 9 / 10): sets MPP=M and advances mepc + 4.
    //   Any unexpected M-mode trap jumps to fail.
    let m_trap_idx = code.len();
    code.push(csrr(28, machine::MCAUSE));
    code.push(addi(29, 0, 9));
    let m_beq_s = code.len();
    code.push(beq(28, 29, 0));
    code.push(addi(29, 0, 10));
    let m_beq_vs = code.len();
    code.push(beq(28, 29, 0));
    push_fail_if_ne(code.as_mut(), 28, 0); // unconditional fail if non-zero, or fail below
    code.push(jal(0, 0)); // patched to fail
    let m_ecall_ret_idx = code.len();
    push_li64(&mut code, 29, mstatus::MPV);
    code.push(csrc(machine::MSTATUS, 29));
    push_li64(&mut code, 29, 3 << mstatus::MPP_SHIFT);
    code.push(csrs(machine::MSTATUS, 29));
    code.push(csrr(28, machine::MEPC));
    code.push(addi(28, 28, 4));
    code.push(csrw(machine::MEPC, 28));
    code.push(mret());

    // HS-mode trap handler: logs last scause (s10), stval (s11), htval (s8), htinst (s9), hstatus (s7),
    // and counts HS traps in s6. For ECALL from VU/VS (causes 8/10), elevates via M-mode ECALL? No:
    // if s5 != 0, returns to address in s5 (e.g. exit out of V=1); else advances sepc + 4 and sret!
    let hs_trap_idx = code.len();
    code.push(addi(22, 22, 1)); // s6 (x22) += 1
    code.push(csrr(26, supervisor::SCAUSE)); // s10 (x26)
    code.push(csrr(27, supervisor::STVAL)); // s11 (x27)
    code.push(csrr(24, hypervisor::HTVAL)); // s8 (x24)
    code.push(csrr(25, hypervisor::HTINST)); // s9 (x25)
    code.push(csrr(23, hypervisor::HSTATUS)); // s7 (x23)
    let hs_beq_exit = code.len();
    code.push(beq(21, 0, 0)); // if s5 (x21) == 0 -> advance sepc+4 and sret
                              // s5 != 0: return to s5 with SPV=0
    push_li64(&mut code, 28, hstatus::SPV);
    code.push(csrc(hypervisor::HSTATUS, 28));
    push_li64(&mut code, 28, mstatus::SPP);
    code.push(csrs(supervisor::SSTATUS, 28));
    code.push(csrw(supervisor::SEPC, 21));
    code.push(addi(21, 0, 0));
    code.push(sret());
    let hs_step_idx = code.len();
    code.push(csrr(28, supervisor::SEPC));
    code.push(addi(28, 28, 4));
    code.push(csrw(supervisor::SEPC, 28));
    code.push(sret());

    // VS-mode trap handler (4-byte aligned, runs with VSTVEC Vectored mode=1):
    // Vector table at vs_vec_idx:
    //   slot 0 (offset 0): synchronous exceptions -> jump to vs_sync_handler
    //   slot 1 (offset 4): VSSI (cause 1) -> jump to vs_vssi_handler
    let vs_vec_idx = code.len();
    let vs_vec_jal_sync = code.len();
    code.push(jal(0, 0));
    let vs_vec_jal_vssi = code.len();
    code.push(jal(0, 0));

    let vs_sync_idx = code.len();
    code.push(addi(18, 18, 1)); // s2 (x18) += 1
                                // Inside V=1 (VS-mode), supervisor CSR addresses transparently access VS* state.
    code.push(csrr(19, supervisor::SCAUSE)); // s3 (x19) <- vscause
    code.push(csrr(20, supervisor::STVAL)); // s4 (x20) <- vstval
    code.push(csrr(28, supervisor::SEPC));
    code.push(addi(28, 28, 4));
    code.push(csrw(supervisor::SEPC, 28));
    code.push(sret());

    let vs_vssi_idx = code.len();
    code.push(addi(9, 9, 1)); // s1 (x9) += 1
    code.push(csrr(19, supervisor::SCAUSE)); // s3 (x19) <- vscause
                                             // Clear VSIP.SSIP via supervisor::SIP (clears HVIP.VSSIP when hideleg[2]=1)
    code.push(addi(28, 0, 2));
    code.push(csrc(supervisor::SIP, 28));
    code.push(sret());

    // Main test entry
    let main_idx = code.len();

    // 1. Check misa == 0x8000_0000_0034_11AD
    code.push(csrr(5, machine::MISA));
    push_li64(&mut code, 6, 0x8000_0000_0034_11AD);
    push_fail_if_ne(&mut code, 5, 6);

    // Install mtvec, stvec, vstvec (Shvstvecd: probe mode 0, 1, and WARL reject mode 3).
    push_li64(&mut code, 5, BASE + (m_trap_idx as u64) * 4);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, BASE + (hs_trap_idx as u64) * 4);
    code.push(csrw(supervisor::STVEC, 5));
    let vs_vec_addr = BASE + (vs_vec_idx as u64) * 4;
    push_li64(&mut code, 5, vs_vec_addr | 3); // reserved mode 3 -> keeps old mode 0
    code.push(csrw(virtualization::VSTVEC, 5));
    code.push(csrr(6, virtualization::VSTVEC));
    push_li64(&mut code, 7, vs_vec_addr);
    push_fail_if_ne(&mut code, 6, 7);
    push_li64(&mut code, 5, vs_vec_addr | 1); // Vectored mode 1
    code.push(csrw(virtualization::VSTVEC, 5));
    code.push(csrr(6, virtualization::VSTVEC));
    push_fail_if_ne(&mut code, 6, 5);

    // 2. RVA23 scalar (Zba sh2add, Zicond czero.eqz, Zicclsm misaligned load/store)
    code.push(addi(5, 0, 3));
    code.push(addi(6, 0, 1));
    code.push(sh2add(7, 5, 6)); // 1 + (3 << 2) = 13
    code.push(addi(8, 0, 13));
    push_fail_if_ne(&mut code, 7, 8);
    code.push(czero_eqz(7, 8, 0)); // 0
    push_fail_if_ne(&mut code, 7, 0);
    push_li64(&mut code, 5, scratch_pa + 1);
    push_li64(&mut code, 6, 0x1234_5678);
    code.push(sw(6, 5, 0));
    code.push(lw(7, 5, 0));
    push_fail_if_ne(&mut code, 7, 6);

    // 3. RVV 1.0 + Zvbb (vbrev.v) + Zvfhmin (vfwcvt.f.f.v) + vlenb=16
    push_li64(&mut code, 5, mstatus::VS_INITIAL | mstatus::FS_INITIAL);
    code.push(csrs(machine::MSTATUS, 5));
    code.push(csrr(5, 0xC22)); // vlenb
    code.push(addi(6, 0, 16));
    push_fail_if_ne(&mut code, 5, 6);
    code.push(vsetvli(5, 0, 0x0D0)); // e32, m1, ta, ma, vl=VLMAX
    push_li64(&mut code, 5, 0x8000_0003); // non-palindromic: bit-reversed 32-bit is 0xC000_0001
    code.push(vmv_v_x(1, 5));
    code.push(vbrev_v(2, 1));
    code.push(vmv_x_s(6, 2));
    push_li64(&mut code, 7, 0xC000_0001u32 as i32 as i64 as u64);
    push_fail_if_ne(&mut code, 6, 7);
    // Zvfhmin: convert 1.0h (0x3C00) -> 1.0f (0x3F80_0000)
    code.push(vsetvli(5, 0, 0x0C8)); // e16, m1, ta, ma, vl=VLMAX
    push_li64(&mut code, 5, 0x3C00);
    code.push(vmv_v_x(3, 5));
    code.push(vfwcvt_f_f_v(4, 3));
    code.push(vsetvli(5, 0, 0x0D0)); // e32 for extracting widened element 0
    code.push(vfmv_f_s(1, 4));
    code.push(fmv_x_w(6, 1));
    push_li64(&mut code, 7, 0x3F80_0000);
    push_fail_if_ne(&mut code, 6, 7);

    // 4. PMP(16): configure pmpaddr0 = TOR all RAM, pmpcfg0 = RWX | TOR (0x0F).
    push_li64(&mut code, 5, (BASE + 0x20_0000) >> 2);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(csrr(6, machine::PMPADDR0));
    push_fail_if_ne(&mut code, 6, 5);
    code.push(addi(5, 0, 0x0F));
    code.push(csrw(machine::PMPCFG0, 5));
    // Verify PMP entry 15 is writable too.
    push_li64(&mut code, 5, 0x12345);
    code.push(csrw(machine::PMPADDR15, 5));
    code.push(csrr(6, machine::PMPADDR15));
    push_fail_if_ne(&mut code, 6, 5);
    code.push(csrw(machine::PMPADDR15, 0));

    // 5. Smstateen/Ssstateen + Sscofpmf + Shcounterenw
    push_li64(&mut code, 5, stateen::SE0 | stateen::ENVCFG);
    code.push(csrw(machine::MSTATEEN0, 5));
    code.push(csrw(hypervisor::HSTATEEN0, 5));
    push_li64(&mut code, 5, 0xFFFF_FFFF);
    code.push(csrw(machine::MCOUNTEREN, 5));
    code.push(csrw(supervisor::SCOUNTEREN, 5));
    code.push(csrw(hypervisor::HCOUNTEREN, 5));
    code.push(csrr(6, hypervisor::HCOUNTEREN));
    push_fail_if_ne(&mut code, 6, 5);
    // Sscofpmf: mhpmevent3 EVENT_FENCE(1) | VSINH | VUINH -> counts in HS, inhibited in VS.
    code.push(csrw(machine::MCOUNTINHIBIT, 0));
    push_li64(&mut code, 5, 1 | mhpmevent::VSINH | mhpmevent::VUINH);
    code.push(csrw(machine::MHPMEVENT3, 5));
    code.push(csrw(machine::MHPMCOUNTER3, 0));

    // 6. Supm + Sv57 + Svnapot in S-mode (V=0)
    // Enable menvcfg: PMM=2 (PMLEN=7) | CBZE | CBCFE | CBIE=3 | STCE | PBMTE
    push_li64(
        &mut code,
        5,
        (2u64 << envcfg::PMM_SHIFT)
            | envcfg::CBZE
            | envcfg::CBCFE
            | (3u64 << envcfg::CBIE_SHIFT)
            | envcfg::STCE
            | envcfg::PBMTE,
    );
    code.push(csrw(machine::MENVCFG, 5));
    code.push(csrw(hypervisor::HENVCFG, 5));
    // Build Sv57 identity + Svnapot 64 KiB page mapping at napot_pa (VA 0x8002_0000..0x8003_0000):
    //   s_root[0] -> s_l3 (VA 0x8000_0000 has VPN[4]=0, VPN[3]=0, VPN[2]=2, VPN[1]=0, VPN[0]=0x20..0x2F)
    push_li64(&mut code, 5, s_root);
    push_li64(&mut code, 6, ((s_l3 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    push_li64(&mut code, 5, s_l3);
    push_li64(&mut code, 6, ((s_l2 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    // s_l2[2] -> 1 GiB leaf for code/data at 0x8000_0000? Let's use s_l1 so 0x8002_0000 uses Svnapot!
    push_li64(&mut code, 5, s_l2);
    push_li64(&mut code, 6, ((s_l1 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 2 * 8));
    // s_l1[0] -> s_l0 (for VA 0x8000_0000..0x801F_FFFF), and s_l1[1..] can be unused.
    push_li64(&mut code, 5, s_l1);
    push_li64(&mut code, 6, ((s_l0 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    // Map code & tohost (0x8000_0000..0x8000_8000) in s_l0[0..8]
    push_li64(&mut code, 5, s_l0);
    let rwxad = flags::V | flags::R | flags::W | flags::X | flags::A | flags::D;
    for p in 0..8i32 {
        let pa = BASE + (p as u64) * 0x1000;
        push_li64(&mut code, 6, ((pa >> 12) << 10) | rwxad);
        code.push(sd(6, 5, p * 8));
    }
    // Map s_l0[0x20..0x30] as Svnapot 64 KiB leaf to napot_pa | ppn[3:0]=0b1000 | N=1
    let napot_pte = (((napot_pa >> 12) | flags::NAPOT_64K_PPN_LOW) << 10) | rwxad | flags::N;
    push_li64(&mut code, 6, napot_pte);
    for vpn0 in 0x20..0x30i32 {
        code.push(sd(6, 5, vpn0 * 8));
    }
    // Write marker 0xCAFE_BABE_1234_5678 at napot_pa + 0x3008 (covered by Svnapot VA 0x8002_3008)
    push_li64(&mut code, 5, napot_pa + 0x3008);
    push_li64(&mut code, 6, 0xCAFE_BABE_1234_5678);
    code.push(sd(6, 5, 0));

    // Enter HS-mode via MRET (MPP=S, MPV=0, satp=Sv57)
    push_li64(&mut code, 5, (10u64 << 60) | (s_root >> 12));
    code.push(csrw(supervisor::SATP, 5));
    code.push(sfence_w_inval());
    code.push(sinval_vma(0, 0));
    code.push(sfence_inval_ir());
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 5));
    let hs_entry_patch = code.len();
    code.extend(std::iter::repeat_n(0x0000_0013, 10));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    let hs_entry_idx = code.len();
    // In HS-mode under Sv57 + Supm + Svinval + Svnapot + Sscofpmf:
    // Read Svnapot VA 0x8002_3008 with Supm tag (0xAA << 57) -> sign-extended by Supm!
    push_li64(&mut code, 5, (0xAAu64 << 57) | (napot_pa + 0x3008));
    code.push(ld(6, 5, 0));
    push_li64(&mut code, 7, 0xCAFE_BABE_1234_5678);
    push_fail_if_ne(&mut code, 6, 7);
    // Execute fence in HS-mode -> increments mhpmcounter3 to 1 (observed later via hpmcounter3!).
    code.push(0x0ff0_000f);
    code.push(csrr(6, 0xC03)); // hpmcounter3 == 1
    code.push(addi(7, 0, 1));
    push_fail_if_ne(&mut code, 6, 7);
    // Disable Sv57 satp before two-stage guest tests.
    code.push(csrw(supervisor::SATP, 0));
    code.push(sfence_w_inval());
    code.push(sinval_vma(0, 0));
    code.push(sfence_inval_ir());
    // Return to M-mode to install two-stage Sv48 + Sv48x4 tables and delegate traps.
    code.push(ecall());

    // Back in M-mode:
    // Setup G-stage Sv48x4 (g_root, 16 KiB) + VS-stage Sv48 (vs_root):
    //   Sv48x4 root VPN[3] for 0x8000_0000..0x8007_FFFF: 0x8000_0000 >> 39 = 0!
    //   Wait: use 1 GiB/512 GiB? In Sv48x4, level 3 is 512 GiB! Let's map 0x8000_0000..0x8006_0000 via
    //   a G-stage 4 KiB or 2 MiB leaf, or 512 GiB? Wait: 16 KiB root has 2048 entries;
    //   if g_root[0] is a 512 GiB leaf, that maps 0x0..0x80_0000_0000! We want unmapped_gpa (0x8006_0000)
    //   unmapped so Shtvala faults! So let's make g_root[0] point to a 4 KiB L2 table at g_root+0x4000?
    //   Actually, let's use Sv48x4 with 2 MiB leaf? Or 4 KiB leaves at g_l0?
    //   Wait: 0x8000_0000..0x8006_0000 are all in the SAME 2 MiB region! So using L0 4 KiB pages lets us
    //   map 0x8000_0000..0x8000_2000 (code), 0x8005_0000 (data), and leave 0x8006_0000 unmapped!
    //   Addresses:
    //     g_root  = BASE + 0x4_0000 (16 KiB)
    //     g_l2    = BASE + 0x4_8000 (4 KiB)
    //     g_l1    = BASE + 0x4_9000 (4 KiB)
    //     g_l0    = BASE + 0x4_A000 (4 KiB)
    let g_l2 = BASE + 0x4_8000;
    let g_l1 = BASE + 0x4_9000;
    let g_l0 = BASE + 0x4_A000;
    let g_rwxuad = rwxad | flags::U;

    // G-stage Sv48x4: VPN3(0x8000_0000)=0, VPN2(0x8000_0000)=2, VPN1(0x8000_0000)=0
    push_li64(&mut code, 5, g_root);
    push_li64(&mut code, 6, ((g_l2 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    push_li64(&mut code, 5, g_l2);
    push_li64(&mut code, 6, ((g_l1 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 2 * 8));
    push_li64(&mut code, 5, g_l1);
    push_li64(&mut code, 6, ((g_l0 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    // Map code pages in g_l0[0..8] (32 KiB covers entire test binary!)
    push_li64(&mut code, 5, g_l0);
    for p in 0..8i32 {
        let pa = BASE + (p as u64) * 0x1000;
        push_li64(&mut code, 6, ((pa >> 12) << 10) | g_rwxuad);
        code.push(sd(6, 5, p * 8));
    }
    // Map g_data_pa (0x8005_0000 -> vpn0 = 0x50) in g_l0[0x50]
    push_li64(&mut code, 6, ((g_data_pa >> 12) << 10) | g_rwxuad);
    code.push(sd(6, 5, 0x50 * 8));
    // Map VS-stage PT pages (0x8004_4000..0x8004_7000 -> vpn0 = 0x44..0x47) in g_l0[0x44..=0x47]
    for p in 0x44..=0x47i32 {
        let pa = BASE + (p as u64) * 0x1000;
        push_li64(&mut code, 6, ((pa >> 12) << 10) | g_rwxuad);
        code.push(sd(6, 5, p * 8));
    }
    // Leave 0x8006_0000 (vpn0 = 0x60) UNMAPPED in G-stage!

    // VS-stage Sv48 (vs_root -> vs_l2 -> vs_l1 -> vs_l0):
    push_li64(&mut code, 5, vs_root);
    push_li64(&mut code, 6, ((vs_l2 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    push_li64(&mut code, 5, vs_l2);
    push_li64(&mut code, 6, ((vs_l1 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 2 * 8));
    push_li64(&mut code, 5, vs_l1);
    push_li64(&mut code, 6, ((vs_l0 >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 0));
    // Map VS code pages [0..8] + g_data_pa [0x50] + unmapped_gpa [0x60] (valid in VS, unmapped in G!)
    push_li64(&mut code, 5, vs_l0);
    for p in 0..8i32 {
        let gpa = BASE + (p as u64) * 0x1000;
        push_li64(&mut code, 6, ((gpa >> 12) << 10) | rwxad);
        code.push(sd(6, 5, p * 8));
    }
    push_li64(&mut code, 6, ((g_data_pa >> 12) << 10) | rwxad);
    code.push(sd(6, 5, 0x50 * 8));
    push_li64(&mut code, 6, ((unmapped_gpa >> 12) << 10) | rwxad);
    code.push(sd(6, 5, 0x60 * 8));
    // Also map VA 0x8006_1000 (vs_l0[0x61]) as V|X|A|D (no R/W) for VS-stage LoadPageFault (Shvstvala)!
    push_li64(
        &mut code,
        6,
        ((g_data_pa >> 12) << 10) | flags::V | flags::X | flags::A | flags::D,
    );
    code.push(sd(6, 5, 0x61 * 8));
    // Also map VA 0x8006_2000 via vs_l1[1] -> non-leaf PTE pointing to unmapped_gpa (implicit PTE walk GPF)!
    push_li64(&mut code, 5, vs_l1);
    push_li64(&mut code, 6, ((unmapped_gpa >> 12) << 10) | flags::V);
    code.push(sd(6, 5, 8)); // vpn1=1 -> VA 0x8020_0000..

    // Enable hgatp = Sv48x4 (mode=9, vmid=3), vsatp = Sv48 (mode=9).
    push_li64(&mut code, 5, (9u64 << 60) | (3u64 << 44) | (g_root >> 12));
    code.push(csrw(hypervisor::HGATP, 5));
    push_li64(&mut code, 5, (9u64 << 60) | (vs_root >> 12));
    code.push(csrw(virtualization::VSATP, 5));
    code.push(hinval_vvma(0, 0));
    code.push(hinval_gvma(0, 0));

    // Delegate faults (2, 6, 13, 21, 23) via medeleg; delegate (2, 6, 13) to VS via hedeleg.
    // Delegate VSSI (bit 2) to VS via hideleg.
    push_li64(
        &mut code,
        5,
        (1 << 2) | (1 << 6) | (1 << 13) | (1 << 21) | (1 << 23),
    );
    code.push(csrw(machine::MEDELEG, 5));
    push_li64(&mut code, 5, (1 << 2) | (1 << 6) | (1 << 13));
    code.push(csrw(hypervisor::HEDELEG, 5));
    code.push(addi(5, 0, 1 << 2));
    code.push(csrw(machine::MIE, 5));
    code.push(csrw(hypervisor::HIDELEG, 5));

    // Enter HS-mode first to test hlv.w / hsv.w on two-stage Sv48 + Sv48x4!
    push_li64(&mut code, 5, 1 << mstatus::MPP_SHIFT);
    code.push(csrw(machine::MSTATUS, 5));
    let hs_hlv_patch = code.len();
    code.extend(std::iter::repeat_n(0x0000_0013, 10));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    let hs_hlv_idx = code.len();
    // Set hstatus.SPVP = 1 (VS)
    push_li64(&mut code, 5, hstatus::SPVP);
    code.push(csrs(hypervisor::HSTATUS, 5));
    push_li64(&mut code, 5, g_data_pa + 16);
    push_li64(&mut code, 6, 0x5A5A_1234);
    code.push(hsv_w(6, 5));
    code.push(hlv_w(7, 5));
    push_fail_if_ne(&mut code, 7, 6);
    // Test Shtvala via hlv.w to unmapped_gpa -> traps LoadGuestPageFault (21) to HS with htval = unmapped_gpa >> 2!
    code.push(addi(21, 0, 0)); // s5 = 0 (step over faulting instr)
    code.push(addi(22, 0, 0)); // s6 = 0
    push_li64(&mut code, 5, unmapped_gpa + 0x10);
    code.push(hlv_w(7, 5));
    code.push(addi(6, 0, 21));
    push_fail_if_ne(&mut code, 26, 6); // s10 == 21
    push_li64(&mut code, 6, (unmapped_gpa + 0x10) >> 2);
    push_fail_if_ne(&mut code, 24, 6); // s8 (htval) == gpa >> 2

    // Return to M-mode, then enter VS-mode (MPP=S, MPV=1) with vsstatus.SIE=1 and HVIP.VSSI=1!
    code.push(ecall());

    code.push(addi(9, 0, 0)); // s1 = 0 (VSSI count)
    code.push(addi(18, 0, 0)); // s2 = 0 (VS sync trap count)
    push_li64(&mut code, 5, mstatus::SIE);
    code.push(csrw(virtualization::VSSTATUS, 5));
    code.push(addi(5, 0, 1 << 2));
    code.push(csrw(hypervisor::HVIP, 5)); // trigger delegated VSSI into vstvec Vectored slot 1!
    push_li64(&mut code, 5, mstatus::MPV | (1 << mstatus::MPP_SHIFT));
    code.push(csrw(machine::MSTATUS, 5));
    let vs_entry_patch = code.len();
    code.extend(std::iter::repeat_n(0x0000_0013, 10));
    code.push(csrw(machine::MEPC, 5));
    code.push(mret());

    let vs_entry_idx = code.len();
    // 1. VSSI must have fired immediately into vs_vssi_idx (s1 == 1, s3 == (1<<63)|1).
    code.push(addi(6, 0, 1));
    push_fail_if_ne(&mut code, 9, 6);
    push_li64(&mut code, 6, (1u64 << 63) | 1);
    push_fail_if_ne(&mut code, 19, 6);

    // 2. Shcounterenw: reading hpmcounter3 in VS-mode works (== 1) and fence is inhibited by VSINH!
    code.push(0x0ff0_000f); // fence (suppressed by VSINH=1)
    code.push(csrr(6, 0xC03));
    code.push(addi(7, 0, 1));
    push_fail_if_ne(&mut code, 6, 7);

    // 3. Two-stage Sv48+Sv48x4 load/store in VS-mode:
    push_li64(&mut code, 5, g_data_pa + 32);
    push_li64(&mut code, 6, 0xDEAD_BEEF_1122_3344);
    code.push(sd(6, 5, 0));
    code.push(ld(7, 5, 0));
    push_fail_if_ne(&mut code, 7, 6);

    // 4. Shvstvala in VS-mode (delegated via hedeleg -> vs_sync_idx):
    // 4a. IllegalInstruction (cause 2, vstval = 0xFFFF_FFFF)
    code.push(0xFFFF_FFFF);
    code.push(addi(6, 0, 2));
    push_fail_if_ne(&mut code, 19, 6);
    push_li64(&mut code, 6, 0xFFFF_FFFF);
    push_fail_if_ne(&mut code, 20, 6);
    // 4b. LoadPageFault on VA 0x8006_1018 (cause 13, vstval = 0x8006_1018)
    push_li64(&mut code, 5, BASE + 0x6_1018);
    code.push(lw(6, 5, 0));
    code.push(addi(6, 0, 13));
    push_fail_if_ne(&mut code, 19, 6);
    push_li64(&mut code, 6, BASE + 0x6_1018);
    push_fail_if_ne(&mut code, 20, 6);
    // 4c. Misaligned AMO on VA 0x8005_0002 (cause 6, vstval = 0x8005_0002)
    push_li64(&mut code, 5, g_data_pa + 2);
    code.push((6u32 << 20) | (5 << 15) | (0b010 << 12) | (7 << 7) | 0x2F); // amoadd.w
    code.push(addi(6, 0, 6));
    push_fail_if_ne(&mut code, 19, 6);
    push_li64(&mut code, 6, g_data_pa + 2);
    push_fail_if_ne(&mut code, 20, 6);

    // 5. Shtvala in VS-mode (traps to HS-mode because hedeleg[21,23]=0, medeleg[21,23]=1):
    // 5a. cbo.zero on unmapped_gpa + 0x24 -> StoreGuestPageFault (23), htval = (unmapped_gpa+0x24)>>2
    //     Verify immediately before 5b overwrites HS trap registers s8/s9/s10!
    push_li64(&mut code, 5, unmapped_gpa + 0x24);
    code.push(cbo_zero(5));
    code.push(addi(6, 0, 23));
    push_fail_if_ne(&mut code, 26, 6);
    push_li64(&mut code, 6, (unmapped_gpa + 0x24) >> 2);
    push_fail_if_ne(&mut code, 24, 6);
    push_fail_if_ne(&mut code, 25, 0);
    // 5b. Implicit VS-stage PTE walk read GPF at VA 0x8020_0008 -> LoadGuestPageFault (21), htval = unmapped_gpa>>2, htinst = 0x3000
    push_li64(&mut code, 5, BASE + 0x20_0008);
    code.push(ld(6, 5, 0));
    // Exit VS-mode via EcallVs (cause 10 -> M-mode!)
    code.push(ecall());

    // Back in M-mode: verify HS-mode captured cbo.zero & implicit VS PTE walk GPF!
    // Last HS trap (from 5b) is in s10=21, s8=(unmapped_gpa>>2), s9=0x3000, s6 >= 3.
    code.push(addi(6, 0, 21));
    push_fail_if_ne(&mut code, 26, 6);
    push_li64(&mut code, 6, unmapped_gpa >> 2);
    push_fail_if_ne(&mut code, 24, 6);
    push_li64(&mut code, 6, 0x3000);
    push_fail_if_ne(&mut code, 25, 6);

    push_halt_tohost(&mut code, 1);

    let fail_idx = code.len();
    push_halt_tohost(&mut code, 3);

    // Patch jump/branch/constant targets.
    code[0] = jal(0, (main_idx as i32) * 4);
    code[m_beq_s] = beq(28, 29, ((m_ecall_ret_idx - m_beq_s) as i32) * 4);
    code[m_beq_vs] = beq(28, 29, ((m_ecall_ret_idx - m_beq_vs) as i32) * 4);
    code[m_ecall_ret_idx - 1] = jal(0, ((fail_idx - (m_ecall_ret_idx - 1)) as i32) * 4);
    code[hs_beq_exit] = beq(21, 0, ((hs_step_idx - hs_beq_exit) as i32) * 4);
    code[vs_vec_jal_sync] = jal(0, ((vs_sync_idx - vs_vec_jal_sync) as i32) * 4);
    code[vs_vec_jal_vssi] = jal(0, ((vs_vssi_idx - vs_vec_jal_vssi) as i32) * 4);

    // Patch 10-word li placeholders for hs_entry_idx, hs_hlv_idx, vs_entry_idx:
    let patch_li = |code: &mut [u32], patch_idx: usize, target_idx: usize| {
        let addr = BASE + (target_idx as u64) * 4;
        let mut tmp = Vec::new();
        push_li64(&mut tmp, 5, addr);
        assert!(
            tmp.len() <= 10,
            "target address fits in <= 10 words: {addr:#x}"
        );
        while tmp.len() < 10 {
            tmp.push(0x0000_0013);
        }
        code[patch_idx..patch_idx + 10].copy_from_slice(&tmp);
    };
    patch_li(&mut code, hs_entry_patch, hs_entry_idx);
    patch_li(&mut code, hs_hlv_patch, hs_hlv_idx);
    patch_li(&mut code, vs_entry_patch, vs_entry_idx);

    patch_fail_branches(&mut code, fail_idx);
    elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x10_0000)
}

#[test]
fn rva23s64_public_elf_full_profile_native_tlm_and_fast_parity() {
    let elf_bytes = build_rva23s64_full_elf();
    let image = Arc::new(LoadImage::parse(&elf_bytes).unwrap());

    // 1. Native fast-batch transport
    let tmp_dir = tempfile::tempdir().unwrap();
    let log_path = tmp_dir.path().join("rva23s64_commits.log");
    let mut step_cfg = MachineConfig::new(PlatformKind::Native);
    step_cfg.isa = IsaProfile::Rva23S64;
    let step_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        step_cfg,
        Some(200_000),
        None,
        Some(log_path.clone()),
        false,
        None,
        None,
    )
    .unwrap();
    if step_res.exit_code != 0 {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<_> = log.lines().rev().take(40).collect();
        for l in tail.into_iter().rev() {
            eprintln!("LOG: {l}");
        }
    }
    assert_eq!(
        step_res.exit_code, 0,
        "native step failed: {:?}",
        step_res.error
    );

    let mut fast_cfg = MachineConfig::new(PlatformKind::Native);
    fast_cfg.isa = IsaProfile::Rva23S64;
    let fast_res = load_and_run_image_with_config_and_rx(
        image.clone(),
        fast_cfg,
        Some(200_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        fast_res.exit_code, 0,
        "native fast failed: {:?}",
        fast_res.error
    );
    assert_eq!(
        fast_res.cycles, step_res.cycles,
        "fast-batch and single-step cycle counts must match on Rva23S64"
    );
    assert_eq!(fast_res.final_pc, step_res.final_pc);

    // 3. TLM transport
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native);
    tlm_cfg.isa = IsaProfile::Rva23S64;
    tlm_cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    let tlm_res = load_and_run_image_with_config_and_rx(
        image,
        tlm_cfg,
        Some(200_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(tlm_res.exit_code, 0, "TLM failed: {:?}", tlm_res.error);
    assert_eq!(tlm_res.cycles, step_res.cycles);
    assert_eq!(tlm_res.final_pc, step_res.final_pc);
}

fn build_ad_elf(svadu: bool, hardware_updates: bool) -> Vec<u8> {
    let root = BASE + 0x3000;
    let data_offset = 0x4000;
    let mut code = Vec::new();
    push_li64(&mut code, 5, BASE + 0x200);
    code.push(csrw(machine::MTVEC, 5));
    push_li64(&mut code, 5, u64::MAX);
    code.push(csrw(machine::PMPADDR0, 5));
    code.push(addi(5, 0, 0x1f));
    code.push(csrw(machine::PMPCFG0, 5));
    push_li64(&mut code, 5, envcfg::ADUE);
    code.push(csrr(6, machine::MENVCFG));
    push_fail_if_ne(&mut code, 6, 0); // ADUE resets to zero even with Svadu.
    code.push(csrw(machine::MENVCFG, 5));
    code.push(csrr(6, machine::MENVCFG));
    push_fail_if_ne(&mut code, 6, if svadu { 5 } else { 0 });

    // Three 1 GiB leaves point at BASE: A=1/D=0, identity RWXAD, and A=0/D=0.
    push_li64(&mut code, 10, root);
    for (slot, perm) in [
        (1, flags::R | flags::W | flags::A),
        (2, flags::R | flags::W | flags::X | flags::A | flags::D),
        (3, flags::R | flags::W),
    ] {
        push_li64(&mut code, 5, ((BASE >> 12) << 10) | perm | flags::V);
        code.push(sd(5, 10, slot * 8));
    }
    push_li64(&mut code, 5, (8 << 60) | (root >> 12));
    code.push(csrw(supervisor::SATP, 5));
    push_li64(&mut code, 5, 1 << 11); // MPP = S
    code.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code, 5, BASE + 0x300);
    code.extend([csrw(machine::MEPC, 5), mret()]);
    assert!(code.len() < 0x200 / 4);

    code.resize(0x200 / 4, 0);
    code.extend([
        csrr(8, machine::MCAUSE),
        csrr(5, machine::MEPC),
        addi(5, 5, 4),
        csrw(machine::MEPC, 5),
        mret(),
    ]);

    code.resize(0x300 / 4, 0);
    push_li64(&mut code, 11, 0xc000_0000 + data_offset);
    push_li64(&mut code, 12, 0x4000_0000 + data_offset);
    push_li64(&mut code, 13, BASE + data_offset);
    code.extend([addi(7, 0, 37), sd(7, 13, 0), ld(6, 11, 0)]);
    code.push(addi(9, 0, if hardware_updates { 0 } else { 13 }));
    push_fail_if_ne(&mut code, 8, 9);
    code.extend([addi(8, 0, 0), ld(6, 12, 0), ld(6, 12, 0)]);
    push_fail_if_ne(&mut code, 6, 7);
    code.extend([addi(7, 0, 59), sd(7, 12, 0)]);
    code.push(addi(9, 0, if hardware_updates { 0 } else { 15 }));
    push_fail_if_ne(&mut code, 8, 9);
    code.extend([
        ld(6, 13, 0),
        addi(9, 0, if hardware_updates { 59 } else { 37 }),
    ]);
    push_fail_if_ne(&mut code, 6, 9);
    for (slot, flag) in [(1, flags::D), (3, flags::A)] {
        code.extend([
            ld(6, 10, slot * 8),
            addi(9, 0, flag as i32),
            and_reg(6, 6, 9),
        ]);
        push_fail_if_ne(&mut code, 6, if hardware_updates { 9 } else { 0 });
    }
    push_halt_tohost(&mut code, 1);
    let fail = code.len();
    push_halt_tohost(&mut code, 3);
    patch_fail_branches(&mut code, fail);
    elf::elf_with_signature(&code, 0, BASE, Some(TOHOST), None, 0x1_0000)
}

#[test]
fn rva23s64_ad_public_elf_cli_and_fast_step_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ad.elf");
    for (svade, svadu, flags) in [
        (true, false, &[][..]),
        (true, true, &["--svadu"][..]),
        (false, false, &["--svade=false", "--svadu=false"][..]),
    ] {
        let bytes = build_ad_elf(svadu, svadu || !svade);
        std::fs::write(&path, &bytes).unwrap();
        let run = Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
            .args([
                "run",
                path.to_str().unwrap(),
                "--isa",
                "rva23s64",
                "--max-cycles",
                "1000",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{flags:?}: {}\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );

        let image = Arc::new(LoadImage::parse(&bytes).unwrap());
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_svade(svade)
            .with_svadu(svadu);
        cfg.isa = IsaProfile::Rva23S64;
        let run = |log| {
            load_and_run_image_with_config_and_rx(
                image.clone(),
                cfg.clone(),
                Some(1000),
                None,
                log,
                false,
                None,
                None,
            )
            .unwrap()
        };
        let fast = run(None);
        let step = run(Some(tmp.path().join("ad-commits.log")));
        assert_eq!((fast.exit_code, step.exit_code), (0, 0), "{flags:?}");
        assert_eq!(
            (fast.cycles, fast.final_pc),
            (step.cycles, step.final_pc),
            "{flags:?}"
        );
    }
}

#[test]
fn rva23s64_cross_isa_set_hart_state_sanitization() {
    let image = Arc::new(LoadImage::from_raw_binary(BASE, BASE, &[0u8; 4096]).unwrap());

    // Build populated Rva23S64 CoreState.
    let mut src_cfg = MachineConfig::new(PlatformKind::Native).with_svadu(true);
    src_cfg.isa = IsaProfile::Rva23S64;
    let src_machine = Machine::new(src_cfg);
    src_machine.install(image.clone()).unwrap();
    let _ = src_machine
        .write_csr_as_machine(supervisor::SATP, (10u64 << 60) | 0x10)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(virtualization::VSATP, (10u64 << 60) | 0x20)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(hypervisor::HGATP, (10u64 << 60) | (5u64 << 44) | 0x30)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(
            machine::MENVCFG,
            (2u64 << envcfg::PMM_SHIFT) | envcfg::PBMTE | envcfg::ADUE,
        )
        .unwrap();
    src_machine
        .write_csr_as_machine(hypervisor::HENVCFG, envcfg::ADUE)
        .unwrap()
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(machine::MSTATEEN0, stateen::SE0 | stateen::ENVCFG)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(hypervisor::HSTATEEN0, stateen::ENVCFG)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(machine::PMPADDR0, 0x1234)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(machine::MHPMEVENT3, 1 | mhpmevent::VSINH | mhpmevent::VUINH)
        .unwrap();
    let _ = src_machine
        .write_csr_as_machine(
            machine::MSTATUS,
            mstatus::MPV | mstatus::GVA | mstatus::VS_DIRTY,
        )
        .unwrap();
    let mut imported: CoreState = src_machine.inspect().unwrap().hart;
    for csr in [machine::MENVCFG, hypervisor::HENVCFG] {
        assert_eq!(
            imported.csr.read_as_machine(csr).unwrap() & envcfg::ADUE,
            envcfg::ADUE
        );
    }
    imported.privilege = ruscv_sim::core::PrivilegeMode::Supervisor;
    imported.virtualized = true;
    imported.sync_csr_mode();

    // Import into the same preset without Svadu: neither ADUE bit survives.
    let mut svade_cfg = MachineConfig::new(PlatformKind::Native);
    svade_cfg.isa = IsaProfile::Rva23S64;
    let svade_machine = Machine::new(svade_cfg);
    svade_machine.install(image.clone()).unwrap();
    svade_machine.set_hart_state(imported.clone()).unwrap();
    for csr in [machine::MENVCFG, hypervisor::HENVCFG] {
        assert_eq!(
            svade_machine.read_csr_as_machine(csr).unwrap().unwrap() & envcfg::ADUE,
            0
        );
    }

    // 1. Import onto Rva23U64: strips H/Sha/PMP/Svinval/Svnapot/Ssstateen/Sscofpmf, keeps Sv57/Supm/VS.
    let mut u64_cfg = MachineConfig::new(PlatformKind::Native);
    u64_cfg.isa = IsaProfile::Rva23U64;
    let u64_machine = Machine::new(u64_cfg);
    u64_machine.install(image.clone()).unwrap();
    u64_machine.set_hart_state(imported.clone()).unwrap();
    let after_u64 = u64_machine.inspect().unwrap().hart;
    assert!(!after_u64.virtualized);
    assert!(!after_u64.csr.hypervisor());
    assert_eq!(
        after_u64.csr.read_as_machine(supervisor::SATP).unwrap() >> 60,
        10
    );
    assert_eq!(
        after_u64.csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        2u64 << envcfg::PMM_SHIFT
    );
    assert_ne!(
        after_u64.csr.read_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        0
    );
    assert_eq!(
        after_u64.csr.read_as_machine(machine::MSTATUS).unwrap() & (mstatus::MPV | mstatus::GVA),
        0
    );
    assert_eq!(after_u64.csr.read_as_machine(machine::PMPADDR0).unwrap(), 0);

    // 2. Import onto Rv64imafdc: strips everything including VS, PMM, and Sv57 satp -> Bare.
    let imafdc_machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    imafdc_machine.install(image.clone()).unwrap();
    imafdc_machine.set_hart_state(imported.clone()).unwrap();
    let after_imafdc = imafdc_machine.inspect().unwrap().hart;
    assert!(!after_imafdc.virtualized);
    assert_eq!(
        after_imafdc.csr.read_as_machine(supervisor::SATP).unwrap(),
        0
    );
    assert_eq!(
        after_imafdc.csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        after_imafdc.csr.read_as_machine(machine::MSTATUS).unwrap() & mstatus::VS,
        0
    );

    // 3. Import onto Rva23S64 with --max-paging sv39 and --pointer-masking=false:
    // sanitizes Sv57 satp/vsatp/hgatp to Bare and clears PMM while keeping H/PMP/Sscofpmf.
    let mut s64_downgraded = MachineConfig::new(PlatformKind::Native)
        .with_max_paging_mode(MaxPagingMode::Sv39)
        .with_pointer_masking(false);
    s64_downgraded.isa = IsaProfile::Rva23S64;
    let downgraded_machine = Machine::new(s64_downgraded);
    downgraded_machine.install(image).unwrap();
    downgraded_machine.set_hart_state(imported).unwrap();
    let after_down = downgraded_machine.inspect().unwrap().hart;
    assert!(after_down.virtualized);
    assert!(after_down.csr.hypervisor());
    assert_eq!(after_down.csr.read_as_machine(supervisor::SATP).unwrap(), 0);
    assert_eq!(
        after_down
            .csr
            .read_as_machine(virtualization::VSATP)
            .unwrap(),
        0
    );
    assert_eq!(
        after_down.csr.read_as_machine(hypervisor::HGATP).unwrap(),
        0
    );
    assert_eq!(
        after_down.csr.read_as_machine(machine::MENVCFG).unwrap() & envcfg::PMM,
        0
    );
    assert_eq!(
        after_down.csr.read_as_machine(machine::PMPADDR0).unwrap(),
        0x1234
    );
}

#[test]
fn rva23s64_cli_preset_and_capability_overrides() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let full_elf = build_rva23s64_full_elf();

    // ELF checking vlenb == 32 for --isa rva23s64 --vlen 256
    let mut code_vlen256: Vec<u32> = Vec::new();
    push_li64(&mut code_vlen256, 5, mstatus::VS_INITIAL);
    code_vlen256.push(csrs(machine::MSTATUS, 5));
    code_vlen256.push(csrr(6, 0xC22));
    code_vlen256.push(addi(7, 0, 32));
    push_fail_if_ne(&mut code_vlen256, 6, 7);
    push_halt_tohost(&mut code_vlen256, 1);
    let fail_256 = code_vlen256.len();
    push_halt_tohost(&mut code_vlen256, 3);
    patch_fail_branches(&mut code_vlen256, fail_256);

    // ELF checking all capability overrides off on --isa rva23s64:
    // misa.H == 0, menvcfg.PMM == 0, Sv48 satp == 0 under sv39, illegal-instruction traps on
    // mstateen0 (--ssstateen=false) and sinval.vma (--svinval=false), read-only zero pmpaddr0/mhpmevent3,
    // and LoadPageFault (13) on a 64 KiB NAPOT leaf PTE (--svnapot=false).
    let mut code_overrides: Vec<u32> = Vec::new();
    code_overrides.push(jal(0, 0)); // [0] -> patched to ovr_main
    let ovr_trap = code_overrides.len();
    code_overrides.push(csrr(28, machine::MCAUSE));
    code_overrides.push(addi(23, 28, 0)); // record last mcause in x23
    code_overrides.push(addi(22, 22, 1));
    code_overrides.push(csrr(28, machine::MEPC));
    code_overrides.push(addi(28, 28, 4));
    code_overrides.push(csrw(machine::MEPC, 28));
    // Clear MPRV so M-mode resumes untranslated after the NAPOT fault probe.
    push_li64(&mut code_overrides, 29, 3 << mstatus::MPP_SHIFT);
    code_overrides.push(csrw(machine::MSTATUS, 29));
    code_overrides.push(mret());

    let ovr_main = code_overrides.len();
    code_overrides[0] = jal(0, (ovr_main as i32) * 4);
    code_overrides.push(addi(22, 0, 0));
    code_overrides.push(addi(23, 0, 0));
    push_li64(&mut code_overrides, 5, BASE + (ovr_trap as u64) * 4);
    code_overrides.push(csrw(machine::MTVEC, 5));

    code_overrides.push(csrr(5, machine::MISA));
    push_li64(&mut code_overrides, 6, MISA_H_BIT);
    code_overrides.push(and_reg(5, 5, 6));
    push_fail_if_ne(&mut code_overrides, 5, 0);
    push_li64(&mut code_overrides, 5, 3u64 << envcfg::PMM_SHIFT);
    code_overrides.push(csrw(machine::MENVCFG, 5));
    code_overrides.push(csrr(6, machine::MENVCFG));
    code_overrides.push(and_reg(6, 6, 5));
    push_fail_if_ne(&mut code_overrides, 6, 0);
    push_li64(&mut code_overrides, 5, 9u64 << 60); // Sv48 rejected under --max-paging sv39
    code_overrides.push(csrw(supervisor::SATP, 5));
    code_overrides.push(csrr(6, supervisor::SATP));
    push_fail_if_ne(&mut code_overrides, 6, 0);
    // Probe disabled features:
    // - pmpaddr0 (--pmp-entries 0) and mhpmevent3 (--sscofpmf=false) are read-only zero.
    // - mstateen0 (--ssstateen=false) and sinval.vma (--svinval=false) raise IllegalInstruction (2).
    push_li64(&mut code_overrides, 5, 0x1234);
    code_overrides.push(csrw(machine::PMPADDR0, 5));
    code_overrides.push(csrr(6, machine::PMPADDR0));
    push_fail_if_ne(&mut code_overrides, 6, 0);
    code_overrides.push(addi(5, 0, 1));
    code_overrides.push(csrw(machine::MHPMEVENT3, 5));
    code_overrides.push(csrr(6, machine::MHPMEVENT3));
    push_fail_if_ne(&mut code_overrides, 6, 0);
    code_overrides.push(csrr(6, machine::MSTATEEN0));
    code_overrides.push(addi(7, 0, 2));
    push_fail_if_ne(&mut code_overrides, 23, 7);
    code_overrides.push(sinval_vma(0, 0));
    push_fail_if_ne(&mut code_overrides, 23, 7);
    push_fail_if_ne(&mut code_overrides, 22, 7);

    // Probe --svnapot=false: install an Sv39 64 KiB NAPOT leaf PTE (N=1, ppn[3:0]=0b1000) at
    // VA 0x8002_0000 and access via MPRV=1, MPP=S -> must raise LoadPageFault (13).
    let ovr_l2 = BASE + 0x4000;
    let ovr_l1 = BASE + 0x5000;
    let ovr_l0 = BASE + 0x6000;
    let ovr_napot_pa = BASE + 0x1_0000;
    push_li64(&mut code_overrides, 5, ovr_l2 + 2 * 8);
    push_li64(&mut code_overrides, 6, ((ovr_l1 >> 12) << 10) | flags::V);
    code_overrides.push(sd(6, 5, 0));
    push_li64(&mut code_overrides, 5, ovr_l1);
    push_li64(&mut code_overrides, 6, ((ovr_l0 >> 12) << 10) | flags::V);
    code_overrides.push(sd(6, 5, 0));
    let napot_pte = (1u64 << 63)
        | ((((ovr_napot_pa >> 12) & !0xFu64) | 0x8) << 10)
        | flags::V
        | flags::R
        | flags::W
        | flags::A
        | flags::D;
    push_li64(&mut code_overrides, 5, ovr_l0 + 0x20 * 8);
    push_li64(&mut code_overrides, 6, napot_pte);
    code_overrides.push(sd(6, 5, 0));
    push_li64(&mut code_overrides, 5, (8u64 << 60) | (ovr_l2 >> 12));
    code_overrides.push(csrw(supervisor::SATP, 5));
    code_overrides.push(0x1200_0073); // sfence.vma x0, x0
    push_li64(
        &mut code_overrides,
        5,
        mstatus::MPRV | (1 << mstatus::MPP_SHIFT),
    );
    code_overrides.push(csrw(machine::MSTATUS, 5));
    push_li64(&mut code_overrides, 5, BASE + 0x2_0000);
    code_overrides.push(ld(6, 5, 0));
    code_overrides.push(addi(7, 0, 13));
    push_fail_if_ne(&mut code_overrides, 23, 7);
    code_overrides.push(addi(7, 0, 3));
    push_fail_if_ne(&mut code_overrides, 22, 7);
    push_halt_tohost(&mut code_overrides, 1);
    let fail_ovr = code_overrides.len();
    push_halt_tohost(&mut code_overrides, 3);
    patch_fail_branches(&mut code_overrides, fail_ovr);

    let tmp_dir = tempfile::tempdir().unwrap();
    let elf_full = tmp_dir.path().join("rva23s64_full.elf");
    let elf_256 = tmp_dir.path().join("rva23s64_vlen256.elf");
    let elf_ovr = tmp_dir.path().join("rva23s64_overrides.elf");
    std::fs::write(&elf_full, full_elf).unwrap();
    std::fs::write(
        &elf_256,
        elf::elf_with_signature(&code_vlen256, 0, BASE, Some(TOHOST), None, 0x10000),
    )
    .unwrap();
    std::fs::write(
        &elf_ovr,
        elf::elf_with_signature(&code_overrides, 0, BASE, Some(TOHOST), None, 0x4_0000),
    )
    .unwrap();

    let out_full = Command::new(bin)
        .args(["run", elf_full.to_str().unwrap(), "--isa", "rva23s64"])
        .output()
        .unwrap();
    assert!(
        out_full.status.success(),
        "--isa rva23s64 failed: {}",
        String::from_utf8_lossy(&out_full.stderr)
    );

    let out_tlm = Command::new(bin)
        .args([
            "run",
            elf_full.to_str().unwrap(),
            "--isa",
            "rva23s64",
            "--transport",
            "tlm",
            "--dmi",
            "--quantum",
            "64",
        ])
        .output()
        .unwrap();
    assert!(
        out_tlm.status.success(),
        "--isa rva23s64 --transport tlm --dmi --quantum 64 failed: {}",
        String::from_utf8_lossy(&out_tlm.stderr)
    );

    let out_256 = Command::new(bin)
        .args([
            "run",
            elf_256.to_str().unwrap(),
            "--isa",
            "rva23s64",
            "--vlen",
            "256",
        ])
        .output()
        .unwrap();
    assert!(
        out_256.status.success(),
        "--isa rva23s64 --vlen 256 failed: {}",
        String::from_utf8_lossy(&out_256.stderr)
    );

    let out_ovr = Command::new(bin)
        .args([
            "run",
            elf_ovr.to_str().unwrap(),
            "--isa",
            "rva23s64",
            "--max-paging",
            "sv39",
            "--pmp-entries",
            "0",
            "--pointer-masking=false",
            "--svinval=false",
            "--svnapot=false",
            "--ssstateen=false",
            "--sscofpmf=false",
            "--hypervisor=false",
        ])
        .output()
        .unwrap();
    assert!(
        out_ovr.status.success(),
        "--isa rva23s64 capability overrides failed: {}{}",
        String::from_utf8_lossy(&out_ovr.stdout),
        String::from_utf8_lossy(&out_ovr.stderr)
    );
}
