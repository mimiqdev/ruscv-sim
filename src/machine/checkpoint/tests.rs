//! Internal component tests for §4.1 deferral, fast-batch trigger timing, and
//! debugger-attached refusal.

use super::*;
use crate::elf::LoadImage;
use crate::machine::{Machine, MachineConfig, MachineError, PlatformKind};
use std::sync::Arc;

fn loop_image() -> Arc<LoadImage> {
    // addi x1, x1, 1; jal x0, -4
    let code: [u32; 2] = [0x0010_8093, 0xffdf_f06f];
    let raw: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &raw).unwrap())
}

fn drain(machine: &Machine) {
    machine.request_quiesce().unwrap();
    let report = machine.try_drain().unwrap();
    drop(report);
}

#[test]
fn request_defers_at_ineligible_boundary_then_takes_after_one_more_turn() {
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.tohost_override = Some(0x8000_1000);
    let machine = Machine::new(config);
    machine.install(loop_image()).unwrap();
    drain(&machine);
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        installed.pending_terminal_event = true;
    }
    let mut refused_out = Vec::new();
    assert!(matches!(
        machine.checkpoint(&mut refused_out),
        Err(MachineError::Checkpoint(_))
    ));
    assert!(refused_out.is_empty());
    let mut request = CheckpointRequest::explicit();
    let mut out = Vec::new();
    let progress = machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap();
    assert!(matches!(progress, CheckpointProgress::Deferred { .. }));
    assert!(out.is_empty());
    assert_eq!(request.state(), CheckpointRequestState::Deferred);
    assert_eq!(request.deferral_steps(), 1);
    // The deferred request requires one more admitted turn/round.
    assert!(matches!(
        machine
            .process_checkpoint_request(&mut request, &mut out)
            .unwrap(),
        CheckpointProgress::NotFired
    ));
    let turn = machine.step(false).unwrap();
    let outcome = turn.hart().outcome.clone();
    drop(turn);
    assert!(matches!(outcome, crate::core::StepOutcome::Waiting));
    request.observe_boundary(machine.virtual_time().unwrap(), &[]);
    assert_eq!(request.state(), CheckpointRequestState::Fired);
    match machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap()
    {
        CheckpointProgress::Taken { summary, .. } => {
            assert_eq!(summary.deferral_steps, 1);
            assert!(!out.is_empty());
        }
        other => panic!("expected Taken after deferral, got {other:?}"),
    }
    assert_eq!(request.state(), CheckpointRequestState::Done);
}

#[test]
fn trigger_inside_fast_batch_fires_after_batch_not_during_it() {
    use crate::machine::OwnedMachine;
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.tohost_override = Some(0x8000_1000);
    let mut machine = OwnedMachine::new(config, loop_image()).unwrap();
    let target = 5u64;
    let mut request = CheckpointRequest::at_virtual_time(target);
    let batch = machine.run_fast_batch(64, 0x8000_1000).unwrap();
    assert_eq!(
        batch.outcome.executed, 64,
        "a trigger must not cut short a fast batch"
    );
    let virtual_time = machine.test_domain().platform.read_virtual_time().unwrap();
    assert!(virtual_time >= target);
    drop(batch);
    request.observe_boundary(virtual_time, &[]);
    assert_eq!(request.state(), CheckpointRequestState::Fired);
    let (out, progress) = machine.test_with_installed_in_control(|control| {
        let mut out = Vec::new();
        let progress = control
            .process_checkpoint_request(&mut request, &mut out)
            .unwrap();
        (out, progress)
    });
    match progress {
        CheckpointProgress::Taken { summary, .. } => {
            assert_eq!(summary.virtual_time, virtual_time);
            assert_eq!(summary.trigger, CheckpointTrigger::VirtualTime { target });
            assert!(!out.is_empty());
        }
        other => panic!("expected Taken after fast batch, got {other:?}"),
    }
}

#[test]
fn attached_debug_server_refuses_checkpoint() {
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.tohost_override = Some(0x8000_1000);
    let machine = Machine::new(config);
    machine.install(loop_image()).unwrap();
    drain(&machine);
    machine.inner.debug.attach();
    let mut out = Vec::new();
    let error = machine.checkpoint(&mut out).unwrap_err();
    assert!(matches!(error, MachineError::Checkpoint(_)));
    assert!(
        error.to_string().contains("RBB debug server"),
        "unexpected error: {error}"
    );
    assert!(out.is_empty());
}

#[test]
fn drained_platform_events_defer_instead_of_being_lost() {
    use crate::platform::PlatformEvent;
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.tohost_override = Some(0x8000_1000);
    let machine = Machine::new(config);
    machine.install(loop_image()).unwrap();
    machine.resume().unwrap();
    drop(machine.step(false).unwrap());
    {
        let domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_ref().unwrap();
        installed
            .platform
            .push_event_for_test(PlatformEvent::UartTransmit(b'x'));
    }
    let mut request = CheckpointRequest::explicit();
    let mut out = Vec::new();
    let progress = machine
        .process_checkpoint_request(&mut request, &mut out)
        .unwrap();
    match progress {
        CheckpointProgress::Deferred { report, .. } => {
            assert_eq!(report.events, vec![PlatformEvent::UartTransmit(b'x')]);
        }
        other => panic!("expected deferral with the drained event, got {other:?}"),
    }
    assert!(
        out.is_empty(),
        "no checkpoint may be written over drained events"
    );
    assert_eq!(request.state(), CheckpointRequestState::Deferred);
}
