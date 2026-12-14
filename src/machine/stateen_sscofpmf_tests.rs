use super::*;
use crate::csr::{machine, mhpmevent, stateen, supervisor, COUNTEREN_MASK, LCOFI_BIT};
use crate::elf::LoadImage;
use crate::isa::IsaProfile;
use std::sync::Arc;

#[test]
fn owned_machine_and_set_hart_state_sync_and_sanitize_stateen_and_sscofpmf() {
    let image =
        Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &[0x13, 0, 0, 0]).unwrap());

    // Default config keeps ssstateen and sscofpmf false across all existing profiles.
    for isa in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imac,
        IsaProfile::Rv64imafd,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
        IsaProfile::Rva23U64,
    ] {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = isa;
        let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
        assert!(!owned.ssstateen());
        assert!(!owned.sscofpmf());
    }

    let enabled_cfg = MachineConfig::new(PlatformKind::Native)
        .with_ssstateen(true)
        .with_sscofpmf(true);
    let mut owned = OwnedMachine::new(enabled_cfg, image.clone()).unwrap();
    assert!(owned.ssstateen());
    assert!(owned.sscofpmf());
    owned
        .write_csr(machine::MSTATEEN0, stateen::SE0 | stateen::ENVCFG)
        .unwrap();
    owned
        .write_csr(machine::MHPMEVENT3, mhpmevent::OF | mhpmevent::EVENT_FENCE)
        .unwrap();
    assert_eq!(owned.read_csr(supervisor::SCOUNTOVF).unwrap(), 1 << 3);

    owned.fresh_reset().unwrap();
    assert!(owned.ssstateen());
    assert!(owned.sscofpmf());
    assert_eq!(owned.read_csr(machine::MSTATEEN0).unwrap(), 0);
    assert_eq!(owned.read_csr(supervisor::SCOUNTOVF).unwrap(), 0);

    // Machine::set_hart_state must sanitize stateen and sscofpmf state when importing
    // from an enabled machine into a disabled machine.
    let src_machine = Machine::new(
        MachineConfig::new(PlatformKind::Native)
            .with_ssstateen(true)
            .with_sscofpmf(true),
    );
    src_machine.install(image.clone()).unwrap();
    src_machine
        .write_csr_as_machine(machine::MSTATEEN0, stateen::SE0 | stateen::ENVCFG)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MCOUNTINHIBIT, 0b1101)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MHPMEVENT3, mhpmevent::OF | mhpmevent::EVENT_FENCE)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MHPMCOUNTER3, 0xABCD)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MCOUNTEREN, 0xFFFF_FFFF)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(supervisor::SCOUNTEREN, 0xFFFF_FFFF)
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MIDELEG, LCOFI_BIT | (1 << 9))
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MIE, LCOFI_BIT | (1 << 9))
        .unwrap()
        .unwrap();
    src_machine
        .write_csr_as_machine(machine::MIP, LCOFI_BIT)
        .unwrap()
        .unwrap();

    let imported = src_machine.inspect().unwrap().hart;
    assert!(imported.csr.ssstateen());
    assert!(imported.csr.sscofpmf());

    let dst_disabled = Machine::new(MachineConfig::new(PlatformKind::Native));
    dst_disabled.install(image).unwrap();
    dst_disabled.set_hart_state(imported).unwrap();
    let after = dst_disabled.inspect().unwrap().hart;
    assert!(!after.csr.ssstateen());
    assert!(!after.csr.sscofpmf());
    assert_eq!(after.csr.mcounteren(), COUNTEREN_MASK);
    assert_eq!(after.csr.scounteren(), COUNTEREN_MASK);
    assert_eq!(after.csr.mideleg(), 1 << 9);
    assert_eq!(after.csr.mie(), 1 << 9);
    assert_eq!(after.csr.mip() & LCOFI_BIT, 0);
    assert_eq!(
        after.csr.read_as_machine(machine::MCOUNTINHIBIT).unwrap(),
        0
    );
    assert_eq!(after.csr.read_as_machine(machine::MHPMCOUNTER3).unwrap(), 0);
    assert_eq!(after.csr.read_as_machine(machine::MHPMEVENT3).unwrap(), 0);
    assert!(after.csr.read_as_machine(machine::MSTATEEN0).is_err());
    assert!(after.csr.read_as_machine(supervisor::SCOUNTOVF).is_err());
}
