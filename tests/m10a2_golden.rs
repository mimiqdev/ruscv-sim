//! Milestone 9 golden checkpoint and replay-header fixtures under M10-A2
//! (ADR-0008 §10 Component).
//!
//! The fixtures in `tests/fixtures/m9_golden/` were produced by a real build
//! of `58c2def` (see the README there). With AIA off, this build must reproduce
//! both byte for byte and restore the checkpoint fixture.

use ruscv_sim::machine::{Lifecycle, Machine, RestoreHosts};
use std::fs;
use std::io::{BufReader, Cursor};
use std::path::PathBuf;
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/m9_golden")
        .join(name)
}

#[test]
fn aia_off_build_reproduces_m9_checkpoint_and_replay_header_byte_for_byte() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_ruscv-sim"));

    // Checkpoint fixture.
    let ckpt_out = temp.path().join("checkpoint.bin");
    let output = Command::new(&cli)
        .arg("run")
        .arg(fixture("loop.elf"))
        .args(["--max-cycles", "200"])
        .arg("--checkpoint-out")
        .arg(&ckpt_out)
        .args(["--checkpoint-at-vtime", "10"])
        .output()
        .expect("run checkpoint reproduction");
    assert!(
        output.status.success(),
        "checkpoint reproduction failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(&ckpt_out).unwrap(),
        fs::read(fixture("checkpoint.bin")).unwrap(),
        "AIA-off checkpoint bytes differ from the 58c2def fixture"
    );

    // Replay header fixture.
    let replay_out = temp.path().join("replay.jsonl");
    let output = Command::new(&cli)
        .arg("run")
        .arg(fixture("add.elf"))
        .args(["--max-cycles", "100000", "--record-inputs"])
        .arg(&replay_out)
        .output()
        .expect("run replay reproduction");
    assert!(
        output.status.success(),
        "replay reproduction failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(&replay_out).unwrap(),
        fs::read(fixture("replay.jsonl")).unwrap(),
        "AIA-off replay header differs from the 58c2def fixture"
    );
}

#[test]
fn aia_off_build_restores_the_m9_checkpoint_fixture() {
    let bytes = fs::read(fixture("checkpoint.bin")).unwrap();
    let machine = Machine::restore(Cursor::new(&bytes), RestoreHosts::default())
        .expect("restore the 58c2def checkpoint fixture");
    assert_eq!(
        machine.status().unwrap().lifecycle,
        Lifecycle::DrainComplete
    );
    assert_eq!(machine.virtual_time().unwrap(), 200);
    let counters = machine.hart_counters().unwrap();
    assert_eq!(counters.len(), 1);
    assert_eq!(counters[0].completed_turns, 200);
    let insp = machine.inspect().unwrap();
    assert_eq!(insp.hart.pc, 0x8000_0000);
    machine.resume().unwrap();
    for _ in 0..10 {
        let turn = machine.step(false).unwrap();
        assert!(matches!(
            turn.hart().outcome,
            ruscv_sim::core::StepOutcome::InstructionRetired(_)
        ));
    }
    // Also exercise the shared-reader restore path used by the CLI.
    let file = fs::File::open(fixture("checkpoint.bin")).unwrap();
    let restored = Machine::restore(BufReader::new(file), RestoreHosts::default()).unwrap();
    assert_eq!(restored.virtual_time().unwrap(), 200);
}
