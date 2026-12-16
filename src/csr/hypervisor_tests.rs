use super::*;
use crate::isa::{IsaProfile, MaxPagingMode};

#[test]
fn hypervisor_defaults_false_toggles_misa_h_and_sanitizes_on_disable() {
    let mut csr = CsrFile::default();
    assert!(!csr.hypervisor());
    assert!(!csr.virtualized());
    assert_eq!(csr.read(machine::MISA).unwrap() & MISA_H_BIT, 0);

    // When hypervisor is false, H/VS CSRs and mtinst/mtval2 are InvalidAddress.
    for addr in [
        machine::MTINST,
        machine::MTVAL2,
        hypervisor::HSTATUS,
        hypervisor::HEDELEG,
        hypervisor::HIDELEG,
        hypervisor::HIE,
        hypervisor::HCOUNTEREN,
        hypervisor::HGEIE,
        hypervisor::HTIMEDELTA,
        hypervisor::HENVCFG,
        hypervisor::HTVAL,
        hypervisor::HIP,
        hypervisor::HVIP,
        hypervisor::HTINST,
        hypervisor::HGATP,
        hypervisor::HGEIP,
        virtualization::VSSTATUS,
        virtualization::VSIE,
        virtualization::VSTVEC,
        virtualization::VSSCRATCH,
        virtualization::VSEPC,
        virtualization::VSCAUSE,
        virtualization::VSTVAL,
        virtualization::VSIP,
        virtualization::VSTIMECMP,
        virtualization::VSATP,
    ] {
        assert_eq!(
            csr.read(addr),
            Err(CsrError::InvalidAddress(addr)),
            "expected InvalidAddress for 0x{addr:03x} when !hypervisor"
        );
    }

    // Enabling hypervisor sets misa.H and exposes H/VS CSRs.
    csr.set_hypervisor(true);
    assert!(csr.hypervisor());
    assert_ne!(csr.read(machine::MISA).unwrap() & MISA_H_BIT, 0);
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), hstatus::VSXL_2);
    assert_eq!(
        csr.read(machine::MIDELEG).unwrap() & VIRTUAL_SUPERVISOR_INTERRUPTS,
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );

    // Reset preserves capability and clears state.
    csr.write(hypervisor::HEDELEG, 0xFFFF).unwrap();
    csr.write(virtualization::VSSCRATCH, 0x1234).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(true);
    assert!(csr.virtualized());
    csr.reset();
    assert!(csr.hypervisor());
    assert!(!csr.virtualized());
    assert_ne!(csr.read(machine::MISA).unwrap() & MISA_H_BIT, 0);
    assert_eq!(csr.read(hypervisor::HEDELEG).unwrap(), 0);
    assert_eq!(csr.read(virtualization::VSSCRATCH).unwrap(), 0);

    // Populate H/VS and M-mode H state, then disable hypervisor and verify full sanitization.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.set_sscofpmf(true);
    csr.write(machine::MSTATUS, mstatus::MPV | mstatus::GVA)
        .unwrap();
    csr.write(machine::MTINST, 0x1111).unwrap();
    csr.write(machine::MTVAL2, 0x2222).unwrap();
    csr.write(
        machine::MHPMEVENT3,
        mhpmevent::VSINH | mhpmevent::VUINH | mhpmevent::EVENT_FENCE,
    )
    .unwrap();
    csr.write(hypervisor::HTIMEDELTA, 0x3333).unwrap();
    csr.write(virtualization::VSSTATUS, mstatus::SIE).unwrap();
    csr.write(virtualization::VSTIMECMP, 0x4444).unwrap();
    csr.write(virtualization::VSATP, (8u64 << 60) | 0x55)
        .unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(true);

    csr.set_hypervisor(false);
    assert!(!csr.hypervisor());
    assert!(!csr.virtualized());
    csr.set_privilege(PrivilegeMode::Machine);
    assert_eq!(csr.read(machine::MISA).unwrap() & MISA_H_BIT, 0);
    assert_eq!(csr.mstatus() & (mstatus::MPV | mstatus::GVA), 0);
    assert_eq!(
        csr.read(machine::MIDELEG).unwrap() & VIRTUAL_SUPERVISOR_INTERRUPTS,
        0
    );
    assert_eq!(
        csr.read(machine::MHPMEVENT3).unwrap() & (mhpmevent::VSINH | mhpmevent::VUINH),
        0
    );
    assert_eq!(csr.hstatus(), hstatus::RESET);
    assert_eq!(csr.hedeleg(), 0);
    assert_eq!(csr.hideleg(), 0);
    assert_eq!(csr.htimedelta(), 0);
    assert_eq!(csr.vstimecmp(), u64::MAX);
    assert_eq!(csr.vsstatus(), mstatus::UXL_2);
    assert_eq!(
        csr.read(hypervisor::HSTATUS),
        Err(CsrError::InvalidAddress(hypervisor::HSTATUS))
    );
}

#[test]
fn h_and_vs_csr_masks_aliasing_hgatp_henvcfg_hstateen_and_vstimecmp() {
    let mut csr = CsrFile::default();
    csr.set_isa_with_capabilities(IsaProfile::Rva23Scalar, MaxPagingMode::Sv48, true);
    csr.set_ssstateen(true);
    csr.set_sscofpmf(true);
    csr.set_hypervisor(true);

    // mstatus.MPV & GVA writable; mideleg bits 2,6,10 hardwired 1.
    csr.write(machine::MSTATUS, mstatus::MPV | mstatus::GVA | (1 << 50))
        .unwrap();
    assert_eq!(
        csr.read(machine::MSTATUS).unwrap() & (mstatus::MPV | mstatus::GVA),
        mstatus::MPV | mstatus::GVA
    );
    csr.write(machine::MIDELEG, 0).unwrap();
    assert_eq!(
        csr.read(machine::MIDELEG).unwrap() & VIRTUAL_SUPERVISOR_INTERRUPTS,
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
    csr.write(machine::MEDELEG, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MEDELEG).unwrap(), MEDELEG_MASK_HYPERVISOR);

    // hstatus: VSXL=2 RO, VGEIN=0 RO, VSBE=0 RO; GVA/SPV/SPVP/HU/VTVM/VTW/VTSR + HUPMM writable.
    csr.write(hypervisor::HSTATUS, u64::MAX).unwrap();
    let expected_hs = hstatus::VSXL_2
        | hstatus::GVA
        | hstatus::SPV
        | hstatus::SPVP
        | hstatus::HU
        | hstatus::VTVM
        | hstatus::VTW
        | hstatus::VTSR
        | hstatus::HUPMM;
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), expected_hs);

    // hedeleg writable for 0..=8, 12, 13, 15, 18 (software check), 19 (hardware error);
    // RO-0 for 9, 10, 11, 20..=23 (Privileged §18.2.2 Table 29).
    csr.write(hypervisor::HEDELEG, u64::MAX).unwrap();
    let hedeleg_val = csr.read(hypervisor::HEDELEG).unwrap();
    assert_eq!(hedeleg_val, 0x0000_0000_000C_B1FF);
    assert_eq!(hedeleg_val & ((1 << 18) | (1 << 19)), (1 << 18) | (1 << 19));
    assert_eq!(
        hedeleg_val & ((1 << 9) | (1 << 10) | (1 << 11) | (0xF << 20)),
        0
    );

    // hideleg only bits 2, 6, 10.
    csr.write(hypervisor::HIDELEG, u64::MAX).unwrap();
    assert_eq!(
        csr.read(hypervisor::HIDELEG).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );

    // hvip / hip / mip / vsip / vsie aliasing.
    csr.write(hypervisor::HIE, u64::MAX).unwrap();
    assert_eq!(
        csr.read(hypervisor::HIE).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
    assert_eq!(
        csr.read(virtualization::VSIE).unwrap(),
        (1 << 1) | (1 << 5) | (1 << 9)
    );
    csr.write(hypervisor::HIDELEG, VSSI_BIT | VSEI_BIT).unwrap();
    assert_eq!(csr.read(virtualization::VSIE).unwrap(), (1 << 1) | (1 << 9));

    csr.write(hypervisor::HVIP, u64::MAX).unwrap();
    assert_eq!(
        csr.read(hypervisor::HVIP).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
    assert_eq!(
        csr.read(hypervisor::HIP).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
    // mip.VSTIP and mip.VSEIP are RO; only mip.VSSIP is writable via mip/hip.
    csr.write(hypervisor::HIP, 0).unwrap();
    assert_eq!(csr.read(hypervisor::HVIP).unwrap(), VSTI_BIT | VSEI_BIT);
    assert_eq!(csr.read(virtualization::VSIP).unwrap(), 1 << 9);
    csr.write(virtualization::VSIP, (1 << 1) | (1 << 5) | (1 << 9))
        .unwrap();
    assert_eq!(csr.read(hypervisor::HVIP).unwrap() & VSSI_BIT, VSSI_BIT);
    assert_eq!(csr.read(hypervisor::HGEIE).unwrap(), 0);
    assert_eq!(csr.read(hypervisor::HGEIP).unwrap(), 0);
    assert_eq!(
        csr.write(hypervisor::HGEIP, 1),
        Err(CsrError::ReadOnly(hypervisor::HGEIP))
    );

    // hgatp: capped by max_paging_mode (Sv48 -> mode 9 allowed, mode 10 Sv57x4 keeps prior mode),
    // PPN[1:0] cleared to 0, 14-bit VMID.
    let sv57x4 = (HGATP_MODE_SV57X4 << 60) | (0x3FFF << 44) | 0x107;
    csr.write(hypervisor::HGATP, sv57x4).unwrap();
    assert_eq!(csr.read(hypervisor::HGATP).unwrap(), (0x3FFF << 44) | 0x104);
    let sv48x4 = (HGATP_MODE_SV48X4 << 60) | (0x3FFF << 44) | 0x107;
    csr.write(hypervisor::HGATP, sv48x4).unwrap();
    assert_eq!(
        csr.read(hypervisor::HGATP).unwrap(),
        (HGATP_MODE_SV48X4 << 60) | (0x3FFF << 44) | 0x104
    );
    // TVM=1 blocks HS-mode hgatp read & write.
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(false);
    csr.write_as_machine(machine::MSTATUS, mstatus::TVM)
        .unwrap();
    assert_eq!(
        csr.check_privilege_with_write(hypervisor::HGATP, false),
        Err(CsrError::PrivilegeViolation(hypervisor::HGATP))
    );
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write_as_machine(machine::MSTATUS, 0).unwrap();

    // henvcfg & hstateen0..3 gating.
    csr.write(machine::MENVCFG, envcfg::STCE | envcfg::PBMTE)
        .unwrap();
    csr.write(
        hypervisor::HENVCFG,
        envcfg::FIOM
            | envcfg::CBIE
            | envcfg::CBCFE
            | envcfg::CBZE
            | envcfg::PBMTE
            | envcfg::STCE
            | (0b11 << 32),
    )
    .unwrap();
    assert_ne!(
        csr.read(hypervisor::HENVCFG).unwrap() & (envcfg::PBMTE | envcfg::STCE),
        0
    );
    // Clearing menvcfg.STCE read-masks henvcfg.STCE cleanly.
    csr.write(machine::MENVCFG, envcfg::PBMTE).unwrap();
    assert_eq!(csr.read(hypervisor::HENVCFG).unwrap() & envcfg::STCE, 0);
    assert_eq!(
        csr.read(hypervisor::HENVCFG).unwrap() & envcfg::PBMTE,
        envcfg::PBMTE
    );
    csr.write(machine::MENVCFG, envcfg::STCE | envcfg::PBMTE)
        .unwrap();

    // hstateen0 masked by mstateen0; sstateen0 in V=1 masked by mstateen0 & hstateen0.
    csr.set_extension_layout(None, false, true, (0, 0));
    csr.write(
        machine::MSTATEEN0,
        stateen::SE0 | stateen::ENVCFG | stateen::C,
    )
    .unwrap();
    csr.write(hypervisor::HSTATEEN0, u64::MAX).unwrap();
    assert_eq!(
        csr.read(hypervisor::HSTATEEN0).unwrap(),
        stateen::SE0 | stateen::ENVCFG | stateen::C
    );
    csr.write(supervisor::SSTATEEN0, u64::MAX).unwrap();
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), stateen::C);
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(true);
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), stateen::C);
    csr.set_privilege(PrivilegeMode::Machine);
    csr.set_virtualized(false);
    csr.write(hypervisor::HSTATEEN0, stateen::SE0 | stateen::ENVCFG)
        .unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(true);
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), 0);

    // vstimecmp + htimedelta + VirtualInstruction vs IllegalInstruction rules.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.set_virtualized(false);
    csr.write(hypervisor::HVIP, 0).unwrap();
    csr.write(hypervisor::HTIMEDELTA, 50).unwrap();
    csr.write(virtualization::VSTIMECMP, 150).unwrap();
    csr.set_time(90); // vtime = 140 < 150
    assert_eq!(csr.read(hypervisor::HIP).unwrap() & VSTI_BIT, 0);
    csr.set_time(100); // vtime = 150 >= 150
    assert_eq!(csr.read(hypervisor::HIP).unwrap() & VSTI_BIT, VSTI_BIT);

    // V=1 CSR substitution for s* -> vs*, time + htimedelta, and privilege traps.
    csr.write(machine::MCOUNTEREN, 0b10).unwrap(); // TM=1
    csr.write(hypervisor::HCOUNTEREN, 0b10).unwrap(); // TM=1
    csr.write(supervisor::SCOUNTEREN, 0).unwrap();
    csr.write(supervisor::SSCRATCH, 0xAAAA_BBBB).unwrap();
    csr.write(virtualization::VSSCRATCH, 0xCCCC_DDDD).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(true);
    assert_eq!(csr.read(supervisor::SSCRATCH).unwrap(), 0xCCCC_DDDD);
    assert_eq!(csr.read(unprivileged::TIME).unwrap(), 150);
    assert_eq!(
        csr.read(hypervisor::HSTATUS),
        Err(CsrError::VirtualInstruction(hypervisor::HSTATUS))
    );
    assert_eq!(
        csr.read(virtualization::VSSTATUS),
        Err(CsrError::VirtualInstruction(virtualization::VSSTATUS))
    );
    // VU-mode reading time when hcounteren.TM=1 & scounteren.TM=0 raises VirtualInstruction.
    csr.set_privilege(PrivilegeMode::User);
    assert_eq!(
        csr.read(unprivileged::TIME),
        Err(CsrError::VirtualInstruction(unprivileged::TIME))
    );
    assert_eq!(
        csr.read(supervisor::SSTATUS),
        Err(CsrError::VirtualInstruction(supervisor::SSTATUS))
    );
    assert_eq!(
        csr.read(hypervisor::HSTATUS),
        Err(CsrError::VirtualInstruction(hypervisor::HSTATUS))
    );
    assert_eq!(
        csr.read(machine::MSTATUS),
        Err(CsrError::PrivilegeViolation(machine::MSTATUS))
    );
}

#[test]
fn hs_sie_sip_exclude_virtual_interrupts_and_preserve_hvip_vssip() {
    let mut csr = CsrFile::default();
    csr.set_sscofpmf(true);
    csr.set_hypervisor(true);

    // Delegate SSIP, LCOFI, and virtual interrupts (2, 6, 10 are hardwired in mideleg).
    csr.write(machine::MIDELEG, SSIP_BIT | LCOFI_BIT).unwrap();
    csr.write(hypervisor::HIE, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    csr.write(hypervisor::HVIP, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    csr.write(hypervisor::HIDELEG, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();

    // Reading HS sie/sip (in M or HS with V=0) must not expose VSSI/VSTI/VSEI (0x444).
    assert_eq!(csr.read(supervisor::SIE).unwrap(), 0);
    assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);

    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(false);
    assert_eq!(csr.read(supervisor::SIE).unwrap(), 0);
    assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);

    // Writing/clearing 0x444 via HS sie/sip must not clear hie or hvip.VSSIP.
    csr.read_clear(supervisor::SIE, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    csr.read_clear(supervisor::SIP, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    csr.write(supervisor::SIE, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    csr.write(supervisor::SIP, VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();

    // Writing HS-level SSIP/LCOFIP via sip must still work without disturbing hvip.VSSIP.
    csr.write(supervisor::SIP, SSIP_BIT | LCOFI_BIT).unwrap();
    assert_eq!(csr.read(supervisor::SIP).unwrap(), SSIP_BIT | LCOFI_BIT);
    csr.read_clear(supervisor::SIP, SSIP_BIT | VIRTUAL_SUPERVISOR_INTERRUPTS)
        .unwrap();
    assert_eq!(csr.read(supervisor::SIP).unwrap(), LCOFI_BIT);

    csr.set_privilege(PrivilegeMode::Machine);
    assert_eq!(
        csr.read(hypervisor::HIE).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
    assert_eq!(
        csr.read(hypervisor::HVIP).unwrap(),
        VIRTUAL_SUPERVISOR_INTERRUPTS
    );
}

#[test]
fn explicit_vstimecmp_enforces_menvcfg_stce_and_mcounteren_tm() {
    let mut csr = CsrFile::default();
    csr.set_hypervisor(true);

    // 1. menvcfg.STCE = 0, mcounteren.TM = 1 -> non-M accesses to 0x24D raise IllegalInstruction (PrivilegeViolation).
    csr.write(machine::MENVCFG, 0).unwrap();
    csr.write(machine::MCOUNTEREN, 0b10).unwrap();
    csr.write(hypervisor::HENVCFG, envcfg::STCE).unwrap();
    csr.write(hypervisor::HCOUNTEREN, 0b10).unwrap();
    assert!(csr.read(virtualization::VSTIMECMP).is_ok());

    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(false);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, true),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );
    csr.set_virtualized(true);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );
    assert_eq!(
        csr.check_privilege_with_write(supervisor::STIMECMP, false),
        Err(CsrError::PrivilegeViolation(supervisor::STIMECMP))
    );
    csr.set_privilege(PrivilegeMode::User);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );

    // 2. menvcfg.STCE = 1, mcounteren.TM = 0 -> non-M accesses to 0x24D also raise PrivilegeViolation.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MENVCFG, envcfg::STCE).unwrap();
    csr.write(machine::MCOUNTEREN, 0).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(false);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );
    csr.set_virtualized(true);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );
    csr.set_privilege(PrivilegeMode::User);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::PrivilegeViolation(virtualization::VSTIMECMP))
    );

    // 3. menvcfg.STCE = 1, mcounteren.TM = 1 (with henvcfg.STCE=0, hcounteren.TM=0):
    // HS accesses to 0x24D succeed, VS/VU accesses to 0x24D raise VirtualInstruction,
    // and VS accesses to 0x14D raise VirtualInstruction.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MCOUNTEREN, 0b10).unwrap();
    csr.write(hypervisor::HENVCFG, 0).unwrap();
    csr.write(hypervisor::HCOUNTEREN, 0).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    csr.set_virtualized(false);
    assert!(csr
        .check_privilege_with_write(virtualization::VSTIMECMP, true)
        .is_ok());
    csr.write(virtualization::VSTIMECMP, 1234).unwrap();
    assert_eq!(csr.read(virtualization::VSTIMECMP).unwrap(), 1234);

    csr.set_virtualized(true);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::VirtualInstruction(virtualization::VSTIMECMP))
    );
    assert_eq!(
        csr.check_privilege_with_write(supervisor::STIMECMP, false),
        Err(CsrError::VirtualInstruction(supervisor::STIMECMP))
    );
    csr.set_privilege(PrivilegeMode::User);
    assert_eq!(
        csr.check_privilege_with_write(virtualization::VSTIMECMP, false),
        Err(CsrError::VirtualInstruction(virtualization::VSTIMECMP))
    );
}

#[test]
fn hstatus_hupmm_follows_pointer_masking_capability_and_warl_rules() {
    let mut csr = CsrFile::default();
    csr.set_hypervisor(true);

    // When pointer_masking == false, hstatus.HUPMM (bits 49:48) is RO-zero.
    assert!(!csr.pointer_masking());
    csr.write(hypervisor::HSTATUS, 0b11 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), hstatus::VSXL_2);

    // When pointer_masking == true, HUPMM accepts 0b00/0b10/0b11 and retains prior value on 0b01.
    csr.set_pointer_masking(true);
    csr.write(hypervisor::HSTATUS, 0b11 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(
        csr.read(hypervisor::HSTATUS).unwrap(),
        0x0003_0002_0000_0000
    );

    // Reserved 0b01 retains 0b11.
    csr.write(hypervisor::HSTATUS, 0b01 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(
        csr.read(hypervisor::HSTATUS).unwrap(),
        0x0003_0002_0000_0000
    );

    // 0b10 writes PMLEN=7 encoding; 0b01 retains 0b10.
    csr.write(hypervisor::HSTATUS, 0b10 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(
        csr.read(hypervisor::HSTATUS).unwrap(),
        0x0002_0002_0000_0000
    );
    csr.write(hypervisor::HSTATUS, 0b01 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(
        csr.read(hypervisor::HSTATUS).unwrap(),
        0x0002_0002_0000_0000
    );

    // 0b00 clears HUPMM; 0b01 retains 0b00.
    csr.write(hypervisor::HSTATUS, 0).unwrap();
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), hstatus::VSXL_2);
    csr.write(hypervisor::HSTATUS, 0b01 << hstatus::HUPMM_SHIFT)
        .unwrap();
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), hstatus::VSXL_2);

    // Disabling pointer_masking clears HUPMM back to zero.
    csr.write(hypervisor::HSTATUS, 0b11 << hstatus::HUPMM_SHIFT)
        .unwrap();
    csr.set_pointer_masking(false);
    assert_eq!(csr.read(hypervisor::HSTATUS).unwrap(), hstatus::VSXL_2);
}
