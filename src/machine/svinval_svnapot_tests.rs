use super::*;
use crate::elf::LoadImage;
use crate::isa::IsaProfile;
use std::sync::Arc;

#[test]
fn owned_machine_and_set_hart_state_sync_svinval_and_svnapot_and_flush_caches() {
    let image =
        Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &[0x13, 0, 0, 0]).unwrap());

    // Default config keeps svinval and svnapot false across existing profiles.
    for isa in [
        IsaProfile::Rv64ima,
        IsaProfile::Rv64imafdc,
        IsaProfile::Rva23Scalar,
        IsaProfile::Rva23U64,
    ] {
        let mut cfg = MachineConfig::new(PlatformKind::Native);
        cfg.isa = isa;
        let owned = OwnedMachine::new(cfg, image.clone()).unwrap();
        assert!(!owned.svinval());
        assert!(!owned.svnapot());
    }

    let enabled_cfg = MachineConfig::new(PlatformKind::Native)
        .with_svinval(true)
        .with_svnapot(true);
    let mut owned = OwnedMachine::new(enabled_cfg, image.clone()).unwrap();
    assert!(owned.svinval());
    assert!(owned.svnapot());
    owned.fresh_reset().unwrap();
    assert!(owned.svinval());
    assert!(owned.svnapot());

    // Machine::set_hart_state must enforce target machine capabilities and flush caches.
    let src_machine = Machine::new(
        MachineConfig::new(PlatformKind::Native)
            .with_svinval(true)
            .with_svnapot(true),
    );
    src_machine.install(image.clone()).unwrap();
    let imported = src_machine.inspect().unwrap().hart;
    assert!(imported.csr.svinval());
    assert!(imported.csr.svnapot());
    let prev_epoch = imported.csr.translation_epoch();

    let dst_disabled = Machine::new(MachineConfig::new(PlatformKind::Native));
    dst_disabled.install(image).unwrap();
    dst_disabled.set_hart_state(imported).unwrap();
    let after = dst_disabled.inspect().unwrap().hart;
    assert!(!after.csr.svinval());
    assert!(!after.csr.svnapot());
    assert!(after.csr.translation_epoch() > prev_epoch);
}
