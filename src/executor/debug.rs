//! Remote-bitbang debugger attachment for the native Runner.

use crate::jtag::{BitbangSession, DmiBus, DmiFault, RemoteBitbangConfig};
use crate::machine::{DebugBoundary, OwnedMachine, PlatformEvent};
use crate::platform::try_extract_exit_code;

use super::*;

pub(super) const REMOTE_BITBANG_CLOSED: &str = "remote_bitbang closed";

pub(super) enum DebugHold {
    /// Fetch the next instruction.
    Run,
    /// Halted or held in `ndmreset`. Do not start a turn.
    Wait,
    /// The bitbang client disconnected or sent `Q`.
    Closed,
}

struct MachineDmi<'a> {
    machine: &'a mut OwnedMachine,
}

impl DmiBus for MachineDmi<'_> {
    fn dmi_read(&mut self, addr: u8) -> Result<u32, DmiFault> {
        self.machine
            .dmi_read(addr)
            .map_err(|error| DmiFault::Fatal(error.to_string()))
    }

    fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), DmiFault> {
        self.machine
            .dmi_write(addr, value)
            .map_err(|error| DmiFault::Fatal(error.to_string()))
    }
}

/// Admit debug traffic at this Hart boundary.
///
/// With a bitbang session, the socket is polled here, before the next fetch.
/// A running hart does not block (`K=1`). A halted hart, or `wait_for_command`
/// after a WFI with no platform event, blocks until the client sends a command.
/// Without a session, an attached debugger still uses the U3 DMI queue.
pub(super) fn hold_for_debugger(
    machine: &mut OwnedMachine,
    control: &mut RunControl,
    session: Option<&mut BitbangSession>,
    wait_for_command: bool,
) -> Result<(DebugHold, DebugBoundary), ExecutorError> {
    // A started command advances one Hart grant per boundary with no further
    // client input, so it never depends on socket traffic.
    let busy = machine
        .debug_command_busy()
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    if let Some(session) = session {
        let mut boundary = DebugBoundary::default();
        if busy {
            boundary.merge(
                machine
                    .advance_debug_command()
                    .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?,
            );
        }
        let block = (wait_for_command || machine.debug_blocked()) && !busy;
        let closed = session
            .poll(&mut MachineDmi { machine }, block)
            .map_err(ExecutorError::ExecutionError)?;
        // Direct DMI reached the DM at this boundary. A Platform effect it
        // caused is debug work, not a later guest turn.
        boundary.merge(machine.take_debug_boundary());
        machine.publish_completed_turns(control.cycles());
        if closed {
            return Ok((DebugHold::Closed, boundary));
        }
        let hold = if machine.debug_blocked() {
            DebugHold::Wait
        } else {
            DebugHold::Run
        };
        return Ok((hold, boundary));
    }
    if !machine.debugger_attached() {
        return Ok((DebugHold::Run, DebugBoundary::default()));
    }
    // The queued-DMI path grants inside `debug_boundary`, which drains the
    // queue before the next word.
    let block = (wait_for_command || machine.debug_blocked()) && !busy;
    let boundary = machine
        .debug_boundary(block)
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    machine.publish_completed_turns(control.cycles());
    if wait_for_command {
        return Ok((DebugHold::Run, boundary));
    }
    let hold = if machine.debug_blocked() {
        DebugHold::Wait
    } else {
        DebugHold::Run
    };
    Ok((hold, boundary))
}

/// A debug boundary can end the run without a guest turn: a debug-word
/// simulator failure, or an HTIF exit written by the debugger. The Runner
/// keeps terminal classification and completes no turn, so `cycles` is
/// unchanged.
pub(super) fn debug_stop(boundary: &DebugBoundary) -> Option<(u32, Option<String>)> {
    if let Some(failure) = &boundary.failure {
        return Some((
            1,
            Some(format!(
                "Execution error at PC 0x{:016x}: {}",
                failure.pc,
                format_failure(failure.clone())
            )),
        ));
    }
    boundary
        .events
        .iter()
        .filter_map(|event| match event {
            PlatformEvent::HtifWrite(value) => try_extract_exit_code(*value),
            PlatformEvent::SysconPoweroff(code) => Some(*code),
            PlatformEvent::SysconReset => Some(0),
            _ => None,
        })
        .find(|code| *code != u32::MAX)
        .map(|code| (code, None))
}

pub(super) fn open_bitbang(
    machine: &mut OwnedMachine,
    config: &RemoteBitbangConfig,
) -> Result<BitbangSession, ExecutorError> {
    let port = machine.attach_debugger();
    BitbangSession::bind(config, port).map_err(ExecutorError::ExecutionError)
}
