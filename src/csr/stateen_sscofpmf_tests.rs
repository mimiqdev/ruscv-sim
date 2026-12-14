use super::*;
use crate::isa::IsaProfile;

#[test]
fn stateen_and_sscofpmf_default_false_and_reset_preserves_capabilities() {
    let mut csr = CsrFile::new(0);
    assert!(!csr.ssstateen());
    assert!(!csr.sscofpmf());

    // Disabled: stateen and sscofpmf-only CSRs are invalid addresses; HPM/mcountinhibit are RO0.
    for addr in [
        machine::MSTATEEN0,
        machine::MSTATEEN1,
        machine::MSTATEEN2,
        machine::MSTATEEN3,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SSTATEEN2,
        supervisor::SSTATEEN3,
        supervisor::SCOUNTOVF,
        unprivileged::HPMCOUNTER3,
        unprivileged::HPMCOUNTER31,
    ] {
        assert!(matches!(csr.read(addr), Err(CsrError::InvalidAddress(_))));
    }
    csr.write(machine::MCOUNTINHIBIT, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MCOUNTINHIBIT).unwrap(), 0);
    csr.write(machine::MHPMEVENT3, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MHPMEVENT3).unwrap(), 0);
    csr.write(machine::MHPMCOUNTER3, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MHPMCOUNTER3).unwrap(), 0);
    csr.write(machine::MCOUNTEREN, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MCOUNTEREN).unwrap(), COUNTEREN_MASK);
    csr.write(machine::MIDELEG, LCOFI_BIT).unwrap();
    assert_eq!(csr.read(machine::MIDELEG).unwrap(), 0);

    // Enable both, populate state, and verify reset() zeroes CSRs while preserving capability flags.
    csr.set_ssstateen(true);
    csr.set_sscofpmf(true);
    assert!(csr.ssstateen());
    assert!(csr.sscofpmf());

    csr.write(machine::MSTATEEN0, u64::MAX).unwrap();
    csr.write(machine::MHPMEVENT3, u64::MAX).unwrap();
    csr.write(machine::MHPMCOUNTER3, 0x1234).unwrap();
    csr.write(machine::MCOUNTINHIBIT, u64::MAX).unwrap();
    csr.write(machine::MIDELEG, LCOFI_BIT).unwrap();
    assert_eq!(csr.read(supervisor::SCOUNTOVF).unwrap(), 1 << 3);

    csr.reset();
    assert!(csr.ssstateen());
    assert!(csr.sscofpmf());
    assert_eq!(csr.read(machine::MSTATEEN0).unwrap(), 0);
    assert_eq!(csr.read(machine::MHPMEVENT3).unwrap(), 0);
    assert_eq!(csr.read(machine::MHPMCOUNTER3).unwrap(), 0);
    assert_eq!(csr.read(machine::MCOUNTINHIBIT).unwrap(), 0);
    assert_eq!(csr.read(machine::MIDELEG).unwrap(), 0);
    assert_eq!(csr.read(supervisor::SCOUNTOVF).unwrap(), 0);
}

#[test]
fn stateen_warl_masks_and_privilege_gating() {
    let mut csr = CsrFile::new(0);
    csr.set_isa(IsaProfile::Rva23Scalar);
    csr.set_ssstateen(true);

    // Reset values are 0.
    for addr in [
        machine::MSTATEEN0,
        machine::MSTATEEN1,
        machine::MSTATEEN2,
        machine::MSTATEEN3,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SSTATEEN2,
        supervisor::SSTATEEN3,
    ] {
        assert_eq!(csr.read(addr).unwrap(), 0);
    }

    // M-mode WARL masks: mstateen0 keeps SE0(63) + ENVCFG(62); mstateen1..3 & sstateen0..3 are RO0.
    csr.write(machine::MSTATEEN0, u64::MAX).unwrap();
    assert_eq!(
        csr.read(machine::MSTATEEN0).unwrap(),
        stateen::SE0 | stateen::ENVCFG
    );
    for addr in [
        machine::MSTATEEN1,
        machine::MSTATEEN2,
        machine::MSTATEEN3,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SSTATEEN2,
        supervisor::SSTATEEN3,
    ] {
        csr.write(addr, u64::MAX).unwrap();
        assert_eq!(csr.read(addr).unwrap(), 0);
    }

    // M-mode can always access senvcfg and sstateen0..3 even when mstateen0 == 0.
    csr.write(machine::MSTATEEN0, 0).unwrap();
    csr.write(supervisor::SENVCFG, envcfg::FIOM).unwrap();
    assert_eq!(csr.read(supervisor::SENVCFG).unwrap(), envcfg::FIOM);
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), 0);

    // S-mode with mstateen0 == 0: mstateen*, sstateen0..3, and senvcfg all trap.
    csr.set_privilege(PrivilegeMode::Supervisor);
    for addr in [
        machine::MSTATEEN0,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SSTATEEN2,
        supervisor::SSTATEEN3,
        supervisor::SENVCFG,
    ] {
        assert!(matches!(
            csr.read(addr),
            Err(CsrError::PrivilegeViolation(_))
        ));
        assert!(matches!(
            csr.write(addr, 1),
            Err(CsrError::PrivilegeViolation(_))
        ));
    }

    // Debug M-mode abstract access bypasses S-mode trapping.
    assert_eq!(
        csr.read_as_machine(supervisor::SENVCFG).unwrap(),
        envcfg::FIOM
    );

    // Enable SE0 only: sstateen0 succeeds in S-mode, sstateen1..3 and senvcfg still trap.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MSTATEEN0, stateen::SE0).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), 0);
    csr.write(supervisor::SSTATEEN0, u64::MAX).unwrap();
    assert_eq!(csr.read(supervisor::SSTATEEN0).unwrap(), 0);
    assert!(matches!(
        csr.read(supervisor::SSTATEEN1),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        csr.read(supervisor::SENVCFG),
        Err(CsrError::PrivilegeViolation(_))
    ));

    // Enable ENVCFG only: senvcfg succeeds in S-mode, sstateen0 traps.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MSTATEEN0, stateen::ENVCFG).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    assert_eq!(csr.read(supervisor::SENVCFG).unwrap(), envcfg::FIOM);
    csr.write(supervisor::SENVCFG, 0).unwrap();
    assert_eq!(csr.read(supervisor::SENVCFG).unwrap(), 0);
    assert!(matches!(
        csr.read(supervisor::SSTATEEN0),
        Err(CsrError::PrivilegeViolation(_))
    ));

    // U-mode: all mstateen*, sstateen*, senvcfg trap regardless of mstateen0.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MSTATEEN0, u64::MAX).unwrap();
    csr.set_privilege(PrivilegeMode::User);
    for addr in [
        machine::MSTATEEN0,
        supervisor::SSTATEEN0,
        supervisor::SSTATEEN1,
        supervisor::SENVCFG,
    ] {
        assert!(matches!(
            csr.read(addr),
            Err(CsrError::PrivilegeViolation(_))
        ));
    }
}

#[test]
fn sscofpmf_csr_masks_scountovf_gating_and_overflow_semantics() {
    let mut csr = CsrFile::new(0);
    csr.set_sscofpmf(true);

    // WARL masks.
    csr.write(machine::MHPMEVENT3, u64::MAX).unwrap();
    assert_eq!(csr.read(machine::MHPMEVENT3).unwrap(), mhpmevent::WRITABLE);
    csr.write(machine::MCOUNTINHIBIT, u64::MAX).unwrap();
    assert_eq!(
        csr.read(machine::MCOUNTINHIBIT).unwrap(),
        MCOUNTINHIBIT_MASK
    );
    csr.write(machine::MCOUNTEREN, u64::MAX).unwrap();
    assert_eq!(
        csr.read(machine::MCOUNTEREN).unwrap(),
        COUNTEREN_MASK_SSCOFPMF
    );
    csr.write(supervisor::SCOUNTEREN, u64::MAX).unwrap();
    assert_eq!(
        csr.read(supervisor::SCOUNTEREN).unwrap(),
        COUNTEREN_MASK_SSCOFPMF
    );

    // scountovf is read-only and unmasked in M-mode even when mcounteren == 0.
    assert!(matches!(
        csr.write(supervisor::SCOUNTOVF, 0),
        Err(CsrError::ReadOnly(supervisor::SCOUNTOVF))
    ));
    csr.write(machine::MCOUNTEREN, 0).unwrap();
    csr.write(machine::MHPMEVENT3, mhpmevent::OF).unwrap();
    csr.write(machine::MHPMEVENT31, mhpmevent::OF).unwrap();
    assert_eq!(
        csr.read(supervisor::SCOUNTOVF).unwrap(),
        (1u64 << 3) | (1u64 << 31)
    );
    // Writing OF via software must NOT raise LCOFIP.
    assert_eq!(csr.read(machine::MIP).unwrap() & LCOFI_BIT, 0);

    // In S-mode, scountovf is masked by mcounteren[31:3] and never traps when bits are 0.
    csr.set_privilege(PrivilegeMode::Supervisor);
    assert_eq!(csr.read(supervisor::SCOUNTOVF).unwrap(), 0);
    assert_eq!(
        csr.read_at_unchecked(PrivilegeMode::Supervisor, supervisor::SCOUNTOVF)
            .unwrap(),
        0
    );
    assert!(matches!(
        csr.read(unprivileged::HPMCOUNTER3),
        Err(CsrError::PrivilegeViolation(_))
    ));

    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MCOUNTEREN, 1u64 << 3).unwrap();
    csr.write(supervisor::SCOUNTEREN, 0).unwrap();
    csr.write(machine::MHPMCOUNTER3, 0x1234).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    assert_eq!(csr.read(supervisor::SCOUNTOVF).unwrap(), 1u64 << 3);
    assert_eq!(csr.read(unprivileged::HPMCOUNTER3).unwrap(), 0x1234);
    assert!(matches!(
        csr.write(unprivileged::HPMCOUNTER3, 0),
        Err(CsrError::ReadOnly(_))
    ));

    // U-mode scountovf always traps; hpmcounter3 requires both mcounteren & scounteren.
    csr.set_privilege(PrivilegeMode::User);
    assert!(matches!(
        csr.read(supervisor::SCOUNTOVF),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        csr.read(unprivileged::HPMCOUNTER3),
        Err(CsrError::PrivilegeViolation(_))
    ));
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(supervisor::SCOUNTEREN, 1u64 << 3).unwrap();
    csr.set_privilege(PrivilegeMode::User);
    assert_eq!(csr.read(unprivileged::HPMCOUNTER3).unwrap(), 0x1234);

    // Software counter write to u64::MAX then 0 never sets OF or LCOFIP.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MCOUNTINHIBIT, 0).unwrap();
    csr.write(machine::MHPMEVENT3, mhpmevent::EVENT_FENCE)
        .unwrap();
    csr.write(machine::MIP, 0).unwrap();
    csr.write(machine::MHPMCOUNTER3, u64::MAX).unwrap();
    csr.write(machine::MHPMCOUNTER3, 0).unwrap();
    assert_eq!(csr.read(machine::MHPMEVENT3).unwrap() & mhpmevent::OF, 0);
    assert_eq!(csr.read(machine::MIP).unwrap() & LCOFI_BIT, 0);

    // Hardware overflow 0xFFFF_FFFF_FFFF_FFFF -> 0 sets OF and LCOFIP when OF was 0.
    csr.write(machine::MHPMCOUNTER3, u64::MAX).unwrap();
    csr.record_hpm_event(mhpmevent::EVENT_FENCE, PrivilegeMode::Machine);
    assert_eq!(csr.read(machine::MHPMCOUNTER3).unwrap(), 0);
    assert_ne!(csr.read(machine::MHPMEVENT3).unwrap() & mhpmevent::OF, 0);
    assert_ne!(csr.read(machine::MIP).unwrap() & LCOFI_BIT, 0);

    // Overflow while OF is already 1 wraps counter without re-raising LCOFIP.
    csr.write(machine::MIP, 0).unwrap();
    csr.write(machine::MHPMCOUNTER3, u64::MAX).unwrap();
    csr.record_hpm_event(mhpmevent::EVENT_FENCE, PrivilegeMode::Machine);
    assert_eq!(csr.read(machine::MHPMCOUNTER3).unwrap(), 0);
    assert_ne!(csr.read(machine::MHPMEVENT3).unwrap() & mhpmevent::OF, 0);
    assert_eq!(csr.read(machine::MIP).unwrap() & LCOFI_BIT, 0);

    // sip.LCOFIP and sie.LCOFIE respect mideleg.LCOFI.
    csr.write(machine::MIDELEG, LCOFI_BIT).unwrap();
    csr.write(machine::MIE, LCOFI_BIT).unwrap();
    csr.write(machine::MIP, LCOFI_BIT).unwrap();
    csr.set_privilege(PrivilegeMode::Supervisor);
    assert_eq!(csr.read(supervisor::SIE).unwrap(), LCOFI_BIT);
    assert_eq!(csr.read(supervisor::SIP).unwrap(), LCOFI_BIT);
    csr.read_clear(supervisor::SIP, LCOFI_BIT).unwrap();
    assert_eq!(csr.read(supervisor::SIP).unwrap(), 0);
    csr.read_set(supervisor::SIP, LCOFI_BIT).unwrap();
    assert_eq!(csr.read(supervisor::SIP).unwrap(), LCOFI_BIT);

    // Disabling sscofpmf sanitizes all HPM/interrupt state while preserving bits [2:0] of *counteren.
    csr.set_privilege(PrivilegeMode::Machine);
    csr.write(machine::MCOUNTEREN, u64::MAX).unwrap();
    csr.set_sscofpmf(false);
    assert_eq!(csr.mcountinhibit(), 0);
    assert_eq!(csr.mideleg() & LCOFI_BIT, 0);
    assert_eq!(csr.mie() & LCOFI_BIT, 0);
    assert_eq!(csr.mip() & LCOFI_BIT, 0);
    assert_eq!(csr.mcounteren(), COUNTEREN_MASK);
    assert_eq!(csr.scounteren(), 1u64 << 3 & COUNTEREN_MASK);
}
