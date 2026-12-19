//! White-box Milestone 7-C tests for `OwnedMachine` / `DebugPort` replay exclusions.

use super::*;
use tempfile::TempDir;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x0010_0000;

fn nop_image() -> Arc<LoadImage> {
    let insns = [0x0000_0013u32, 0x1050_0073u32]; // nop; wfi
    let bytes: Vec<u8> = insns.iter().flat_map(|i| i.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &bytes).unwrap())
}

#[test]
fn owned_machine_and_debug_port_fail_closed_under_record_and_replay() {
    let tmp = TempDir::new().unwrap();
    let rec_path = tmp.path().join("owned_rec.jsonl");

    let mut cfg = MachineConfig::new(PlatformKind::Native).with_record_inputs(&rec_path);
    cfg.ram_size_override = Some(RAM_SIZE);
    let mut owned = OwnedMachine::new(cfg.clone(), nop_image()).unwrap();

    assert!(matches!(owned.dmi_read(0x11), Err(MachineError::Replay(_))));
    assert!(matches!(
        owned.dmi_write(0x10, 1),
        Err(MachineError::Replay(_))
    ));
    assert!(matches!(owned.request_halt(), Err(MachineError::Replay(_))));

    // DebugPort pointing at a record/replay Machine fails closed on both DMI reads and writes.
    let machine = Machine::new(cfg.clone());
    let port = DebugPort {
        inner: Arc::clone(&machine.inner),
    };
    assert!(matches!(port.dmi_read(0x11), Err(MachineError::Replay(_))));
    assert!(matches!(
        port.dmi_write(0x10, 1),
        Err(MachineError::Replay(_))
    ));

    // attach_debugger and write_dcsr refuse to run under active record/replay.
    let attach_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = owned.attach_debugger();
    }));
    assert!(
        attach_res.is_err(),
        "OwnedMachine::attach_debugger must fail closed during record/replay"
    );
    let dcsr_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = owned.write_dcsr(0);
    }));
    assert!(
        dcsr_res.is_err(),
        "OwnedMachine::write_dcsr must fail closed during record/replay"
    );

    // Pre-attached debugger causes Machine::install with record/replay to fail closed.
    machine.inner.debug.attach();
    assert!(matches!(
        machine.install(nop_image()),
        Err(MachineError::Replay(_))
    ));
}
