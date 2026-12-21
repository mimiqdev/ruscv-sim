//! The native Runner and its `load_and_run*` entry points.

use crate::core::{commits::CommitLogger, StepOutcome, TrapContinuationPolicy};
use crate::elf::{ElfError, LoadImage};
use crate::image::AddressForm;
use crate::jtag::RemoteBitbangConfig;
use crate::machine::{
    CheckpointProgress, CheckpointRequest, CheckpointRequestState, CheckpointSummary, IsaProfile,
    Machine, MachineConfig, OwnedMachine, PlatformEvent, PlatformKind, RestoreHosts,
};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::*;

fn extract_terminal_exit(events: &[PlatformEvent]) -> Option<u32> {
    events.iter().find_map(PlatformEvent::terminal_exit_code)
}

/// Runner applies artifact policy to the Machine's raw inspection outcome.
pub(super) fn machine_artifact(machine: &OwnedMachine) -> ArtifactOutcome {
    match machine.signature() {
        Some(Ok(bytes)) if bytes.is_empty() => ArtifactOutcome::Empty,
        Some(Ok(bytes)) => ArtifactOutcome::Read(bytes),
        None => ArtifactOutcome::Absent,
        Some(Err(error)) => {
            ArtifactOutcome::Failed(format!("Signature artifact unavailable: {error}"))
        }
    }
}

/// Build the CLI configuration's result from observed facts and its artifact read.
fn cli_result(
    machine: &OwnedMachine,
    placement: &ImagePlacement,
    exit_code: u32,
    cycles: u64,
    final_pc: u64,
    timed_out: bool,
    error: Option<String>,
) -> ExecutionResult {
    // quantum F7: every Runner return syncs before the facts are reported, so
    // the final result carries `C` = `L`. This is the bus-lock update F8
    // defines; no turn runs afterwards to need the Hart CSR republish. A
    // poisoned bus cannot report, so it appends to the run's error.
    let error = match machine.commit_local_time(true) {
        Ok(_) => error,
        Err(failure) => Some(match error {
            Some(error) => format!("{error}; {failure}"),
            None => failure.to_string(),
        }),
    };
    // quantum D10: the result carries the run's cumulative quantum facts,
    // present only when a quantum is selected.  A poisoned bus cannot report
    // them; the poisoned run has already failed elsewhere.
    let quantum = machine.quantum_facts(false).ok().flatten();
    let mut result = ResultInputs::new(
        exit_code,
        cycles,
        final_pc,
        timed_out,
        error,
        placement.signature_info(),
        ArtifactPolicy::Suppress,
    )
    .build(machine_artifact(machine));
    result.quantum = quantum;
    result
}

/// Load and execute an ELF file
///
/// # Arguments
/// * `elf_data` - Raw ELF file bytes
/// * `max_cycles` - Maximum cycles before timeout (default: 10 million)
/// * `tohost_addr` - Optional tohost address (auto-detected from ELF if not provided)
/// * `log_commits` - Optional path to write commit log (Spike-compatible format)
/// * `verbose` - Whether to print verbose debug output
///
/// # Returns
/// ExecutionResult containing exit code, cycle count, and final state
pub fn load_and_run(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_with_isa(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        IsaProfile::default(),
    )
}

/// [`load_and_run`] under an explicit Machine ISA profile (contract D3).
///
/// The profile is Machine composition configuration; no ELF metadata
/// changes it. The unpinned facade uses the `rv64imafdc` Machine default
/// (contract D2); explicit `rv64ima` is bit-for-bit unchanged.
pub fn load_and_run_with_isa(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        None,
        NativeHooks {
            isa,
            ..NativeHooks::default()
        },
    )
}

/// [`load_and_run`] with a `remote_bitbang` socket.
///
/// Without a socket the native loop is unchanged. `--halted` is the `halted`
/// field and is only meaningful together with a port.
pub fn load_and_run_with_debug(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    debug: RemoteBitbangConfig,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_with_debug_isa(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        IsaProfile::default(),
    )
}

/// [`load_and_run_with_debug`] under an explicit Machine ISA profile
/// (contract D3).
pub fn load_and_run_with_debug_isa(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    debug: RemoteBitbangConfig,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    let hooks = NativeHooks {
        debug: Some(debug),
        isa,
        ..NativeHooks::default()
    };
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        None,
        hooks,
    )
}

pub(super) type NativeObserver =
    Box<dyn crate::core::observation::ObservationSink<Error = std::io::Error> + Send>;
pub(super) type PrepareMachine = Box<dyn FnOnce(&mut OwnedMachine) + Send>;
pub(super) type BoundaryObserver = Box<dyn FnMut(&crate::machine::MachineTurn) + Send>;

/// Runner-owned checkpoint request state for one CLI run.
pub(super) struct CheckpointDriver {
    pub(super) request: CheckpointRequest,
    pub(super) buffer: Vec<u8>,
    pub(super) summary: Option<CheckpointSummary>,
}

impl CheckpointDriver {
    fn new(request: CheckpointRequest) -> Self {
        Self {
            request,
            buffer: Vec::new(),
            summary: None,
        }
    }
}

/// Boundary facts observed immediately after a checkpoint restore.
pub(super) struct RestoredStartFacts {
    pub(super) virtual_time: u64,
    pub(super) completed_turns: Vec<u64>,
    pub(super) virtualized: Vec<bool>,
}

#[derive(Default)]
pub(super) struct NativeHooks {
    pub(super) observer: Option<NativeObserver>,
    pub(super) prepare: Option<PrepareMachine>,
    pub(super) boundary: Option<BoundaryObserver>,
    /// Machine composition supplied by the additive config entry point.
    pub(super) config: Option<MachineConfig>,
    pub(super) debug: Option<RemoteBitbangConfig>,
    /// Optional host-to-guest console RX byte stream (`--console`).
    pub(super) uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
    /// Optional path to write opt-in fast-path diagnostic statistics JSON (`--fast-path-stats`).
    pub(super) fast_path_stats: Option<PathBuf>,
    /// Machine-owned ISA profile forwarded into `MachineConfig` (contract D3).
    pub(super) isa: IsaProfile,
    /// Optional Runner-owned §4.1 pending checkpoint request.
    pub(super) checkpoint: Option<CheckpointDriver>,
    /// Starting boundary facts when this run restored a checkpoint.
    pub(super) restored_start: Option<RestoredStartFacts>,
}

// Same native Runner with bounded internal test seams; no alternate engine.
#[cfg(test)]
pub(super) fn run_native(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
) -> Result<ExecutionResult, ExecutorError> {
    run_native_inner(
        elf_data,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        logger_override,
        NativeHooks::default(),
    )
}

pub(super) fn run_native_inner(
    elf_data: &[u8],
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
    hooks: NativeHooks,
) -> Result<ExecutionResult, ExecutorError> {
    let image = Arc::new(LoadImage::parse(elf_data)?);
    run_native_image(
        image,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        logger_override,
        hooks,
    )
    .map(|(result, _)| result)
}

pub(super) fn run_native_image(
    image: Arc<LoadImage>,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
    mut hooks: NativeHooks,
) -> Result<(ExecutionResult, CheckpointRunOutcome), ExecutorError> {
    let max_cycles = max_cycles.unwrap_or(DEFAULT_MAX_CYCLES);

    let entry_point = hooks
        .config
        .as_ref()
        .and_then(|c| c.board.reset_vector())
        .unwrap_or_else(|| image.entry_point());
    let base_addr = hooks
        .config
        .as_ref()
        .and_then(|c| c.board.fixed_ram_base())
        .unwrap_or_else(|| image.base_addr());
    if verbose {
        eprintln!("[DEBUG] load_elf_file returned: entry_point=0x{:016x}, base_addr=0x{:016x}, memory.len()={}, elf_tohost={:?}",
            entry_point, base_addr, image.memory_size(), image.tohost());
    }
    let ram_size = hooks
        .config
        .as_ref()
        .and_then(|c| c.ram_size_override)
        .unwrap_or_else(|| image.memory_size());
    let placement = ImagePlacement::new(
        base_addr,
        ram_size,
        image.tohost(),
        image.signature().cloned(),
    );
    let tohost = tohost_addr
        .or(placement.tohost(AddressForm::Bus)?)
        .unwrap_or(DEFAULT_TOHOST);
    let config = match hooks.config.take() {
        Some(config) => config,
        None => {
            let mut config = MachineConfig::new(PlatformKind::Native);
            config.isa = hooks.isa;
            config.verbose = verbose;
            config.tohost_override = tohost_addr;
            config.uart_output = Some(Arc::new(|byte| print!("{}", byte as char)));
            config
        }
    };
    if config.has_replay_mode() && hooks.debug.is_some() {
        return Err(ExecutorError::ExecutionError(
            "replay error: --rbb-port / --halted / RemoteBitbangConfig cannot be combined with --record-inputs or --replay-inputs".into(),
        ));
    }
    let mut machine = OwnedMachine::new(config, image)
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    if let Some(prepare) = hooks.prepare.take() {
        prepare(&mut machine);
    }
    execute_owned_machine(
        &mut machine,
        placement,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        logger_override,
        &mut hooks,
        tohost,
        entry_point,
    )
}

fn build_checkpoint_outcome(
    machine: &OwnedMachine,
    hooks: &mut NativeHooks,
) -> CheckpointRunOutcome {
    let mut outcome = CheckpointRunOutcome {
        final_virtual_time: machine.platform_virtual_time().unwrap_or(0),
        final_completed_turns: machine.completed_turns_by_hart(),
        final_virtualized: machine.virtualized_by_hart(),
        ..CheckpointRunOutcome::default()
    };
    if let Some(start) = hooks.restored_start.take() {
        outcome.restored_start_virtual_time = Some(start.virtual_time);
        outcome.restored_start_completed_turns = Some(start.completed_turns);
        outcome.restored_start_virtualized = Some(start.virtualized);
    }
    if let Some(driver) = hooks.checkpoint.as_mut() {
        outcome.checkpoint = driver.summary.take();
        if outcome.checkpoint.is_some() {
            outcome.checkpoint_bytes = Some(std::mem::take(&mut driver.buffer));
        }
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn execute_owned_machine(
    machine: &mut OwnedMachine,
    placement: ImagePlacement,
    max_cycles: u64,
    tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
    hooks: &mut NativeHooks,
    tohost: u64,
    entry_point: u64,
) -> Result<(ExecutionResult, CheckpointRunOutcome), ExecutorError> {
    let stats_path = hooks.fast_path_stats.take();
    let stats_active = stats_path.is_some();
    if stats_active {
        machine.enable_fast_stats();
        if let Some(stats) = machine.fast_stats_mut() {
            stats.start_run();
        }
    }
    let res = if hooks.checkpoint.is_some() {
        run_native_loop::<true>(
            machine,
            placement,
            max_cycles,
            tohost_addr,
            log_commits,
            verbose,
            logger_override,
            hooks,
            tohost,
            entry_point,
            stats_active,
        )
    } else {
        run_native_loop::<false>(
            machine,
            placement,
            max_cycles,
            tohost_addr,
            log_commits,
            verbose,
            logger_override,
            hooks,
            tohost,
            entry_point,
            stats_active,
        )
    };
    if let Some(path) = stats_path {
        if let Some(mut stats) = machine.take_fast_stats() {
            let final_cycles = res.as_ref().map(|r| r.cycles).unwrap_or(0);
            stats.finish_run(final_cycles);
            if let Err(err) = stats.write_json(&path) {
                return Err(ExecutorError::ExecutionError(err));
            }
        }
    }
    let mut result = res?;
    if let Some(driver) = hooks.checkpoint.as_ref() {
        if driver.summary.is_none() {
            let message = "checkpoint request was not taken before the run ended";
            result.error = Some(match result.error.take() {
                Some(error) => format!("{error}; {message}"),
                None => message.to_string(),
            });
        }
    }
    let outcome = build_checkpoint_outcome(machine, hooks);
    Ok((result, outcome))
}

fn checkpoint_at_boundary(
    machine: &mut OwnedMachine,
    placement: &ImagePlacement,
    control: &RunControl,
    hooks: &mut NativeHooks,
    events: &[PlatformEvent],
) -> Result<Option<ExecutionResult>, ExecutorError> {
    let Some(driver) = hooks.checkpoint.as_mut() else {
        return Ok(None);
    };
    if driver.request.state() == CheckpointRequestState::Done {
        return Ok(None);
    }
    let virtual_time = machine
        .platform_virtual_time()
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    if driver.request.observe_boundary(virtual_time, events) != CheckpointRequestState::Fired {
        return Ok(None);
    }
    let progress = machine
        .process_checkpoint_request(&mut driver.request, &mut driver.buffer)
        .map_err(|error| {
            ExecutorError::ExecutionError(format!("checkpoint request failed: {error}"))
        })?;
    match progress {
        CheckpointProgress::NotFired | CheckpointProgress::Completed => Ok(None),
        CheckpointProgress::Deferred { report, .. } => {
            if let Some(code) = extract_terminal_exit(&report.events) {
                return Ok(Some(cli_result(
                    machine,
                    placement,
                    code,
                    control.cycles(),
                    machine.state().pc,
                    false,
                    None,
                )));
            }
            Ok(None)
        }
        CheckpointProgress::Taken { summary, .. } => {
            driver.summary = Some(summary);
            Ok(Some(cli_result(
                machine,
                placement,
                0,
                control.cycles(),
                machine.state().pc,
                false,
                None,
            )))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_native_loop<const CHECKPOINT: bool>(
    machine: &mut OwnedMachine,
    placement: ImagePlacement,
    max_cycles: u64,
    _tohost_addr: Option<u64>,
    log_commits: Option<&Path>,
    verbose: bool,
    logger_override: Option<CommitLogger>,
    hooks: &mut NativeHooks,
    tohost: u64,
    entry_point: u64,
    stats_active: bool,
) -> Result<ExecutionResult, ExecutorError> {
    let machine = &mut *machine;

    // Create commit logger if requested
    let mut commit_logger: Option<CommitLogger> = if let Some(logger) = logger_override {
        Some(logger)
    } else {
        log_commits
            .map(|path| {
                CommitLogger::new_file(path).map_err(|e| {
                    let error_type = match e.kind() {
                        std::io::ErrorKind::PermissionDenied => "Permission denied",
                        std::io::ErrorKind::NotFound => "Path not found",
                        std::io::ErrorKind::AlreadyExists => "File already exists",
                        std::io::ErrorKind::IsADirectory => "Path is a directory",
                        _ => "Unknown error",
                    };
                    ExecutorError::ExecutionError(format!(
                        "Failed to create commit log file '{}': {} ({})",
                        path.display(),
                        error_type,
                        e
                    ))
                })
            })
            .transpose()?
    };

    // Step 4: Execution loop. The started-slot budget, completed-turn count and the exit rule
    // live in the shared run control; this loop supplies stepping, signal order,
    // commit logging and its own diagnostics.
    let mut control = RunControl::new(max_cycles);
    let _debug_session = machine.arm_debug_session();
    let mut last_tohost_value: u64 = 0;

    // Convert tohost virtual address to physical address for checking
    // Since we use SystemBus with base_addr=0 in Core, VA = PA.
    let tohost_pa = tohost;

    if verbose {
        eprintln!("[DEBUG] Starting execution: entry_point=0x{:016x}, base_addr=0 (for bus), tohost=0x{:016x}",
                  entry_point, tohost_pa);
    }

    let initial = machine
        .control_boundary(!control.may_execute())
        .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    let mut decision = if initial.budget_exhausted {
        RunDecision::Timeout
    } else {
        control.start::<String>()
    };
    let mut bitbang = match hooks.debug.as_ref() {
        Some(config) => Some(open_bitbang(machine, config)?),
        None => None,
    };
    if hooks.debug.as_ref().is_some_and(|config| config.halted) {
        machine
            .request_halt()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
    }
    let mut uart_rx = if machine.is_replaying() {
        None
    } else {
        hooks.uart_rx.take()
    };
    if CHECKPOINT && hooks.checkpoint.is_some() {
        if let Some(stop) = checkpoint_at_boundary(machine, &placement, &control, hooks, &[])? {
            return Ok(stop);
        }
    }
    while matches!(decision, RunDecision::Continue) {
        if let Some(rx) = uart_rx.as_ref() {
            let space = machine.uart_rx_available().map_err(|error| {
                ExecutorError::ExecutionError(format!("UART console RX probe failed: {error}"))
            })?;
            let mut disconnected = false;
            for _ in 0..space {
                match rx.try_recv() {
                    Ok(byte) => {
                        if let Err(error) = machine.receive_uart(byte) {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                1,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                Some(format!("UART console RX failed: {error}")),
                            ));
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                uart_rx = None;
            }
        }
        let (hold, boundary) = hold_for_debugger(machine, &mut control, bitbang.as_mut(), false)?;
        if let Some((code, error)) = debug_stop(&boundary) {
            return Ok(cli_result(
                machine,
                &placement,
                code,
                control.cycles(),
                machine.state().pc,
                false,
                error,
            ));
        }
        match hold {
            DebugHold::Wait => continue,
            DebugHold::Closed => {
                return Ok(cli_result(
                    machine,
                    &placement,
                    1,
                    control.cycles(),
                    machine.state().pc,
                    false,
                    Some(REMOTE_BITBANG_CLOSED.to_string()),
                ));
            }
            DebugHold::Run => {}
        }

        // Phase 2 fast path: when no observer, boundary hook, debugger, or
        // verbose trace is active, execute batches directly over native RAM
        // using the pre-decoded basic-block cache.
        if commit_logger.is_none()
            && hooks.observer.is_none()
            && hooks.boundary.is_none()
            && bitbang.is_none()
            && !verbose
            && !machine.debugger_attached()
        {
            let remaining = control.remaining_slots();
            let requested = remaining.min(4096);
            if requested > 0 {
                match machine.run_fast_batch(requested, tohost_pa) {
                    Ok(batch) => {
                        if stats_active {
                            if let Some(stats) = machine.fast_stats_mut() {
                                let kind = if let Some(reason) =
                                    stats.take_pending_admission_reject()
                                {
                                    crate::core::fast_stats::BatchOutcomeKind::AdmissionRejected(
                                        reason,
                                    )
                                } else if batch.outcome.executed == 0 {
                                    crate::core::fast_stats::BatchOutcomeKind::ZeroRetireAfterRetry
                                } else if batch.outcome.executed < requested {
                                    crate::core::fast_stats::BatchOutcomeKind::BoundaryShortened
                                } else {
                                    crate::core::fast_stats::BatchOutcomeKind::FullLimit
                                };
                                stats.record_batch_outcome(kind);
                            }
                        }
                        if batch.outcome.executed > 0 {
                            let executed = batch.outcome.executed;
                            let hit_tohost = batch.outcome.hit_tohost;
                            control.advance_fast_batch(executed);
                            if hit_tohost {
                                let (exit_code, tohost_err) = machine
                                    .read_and_clear_tohost_if_exit(&batch, tohost_pa, verbose);
                                drop(batch);
                                let host_err = tohost_err.filter(is_host_view_failure);
                                if let Some(err) = host_err {
                                    let (code, context) = match exit_code {
                                        Some(code) => (
                                            code,
                                            format!("tohost clear failed: {err}; guest exit code {code} retained"),
                                        ),
                                        None => (1, format!("tohost read failed: {err}")),
                                    };
                                    return Ok(cli_result(
                                        machine,
                                        &placement,
                                        code,
                                        control.cycles(),
                                        machine.state().pc,
                                        false,
                                        Some(context),
                                    ));
                                }
                                if let Some(code) = exit_code {
                                    return Ok(cli_result(
                                        machine,
                                        &placement,
                                        code,
                                        control.cycles(),
                                        machine.state().pc,
                                        false,
                                        None,
                                    ));
                                }
                            } else {
                                drop(batch);
                            }
                            if CHECKPOINT && hooks.checkpoint.is_some() {
                                if let Some(stop) = checkpoint_at_boundary(
                                    machine,
                                    &placement,
                                    &control,
                                    hooks,
                                    &[],
                                )? {
                                    return Ok(stop);
                                }
                            }
                            if !control.may_execute() {
                                break;
                            }
                            if executed == requested || hit_tohost {
                                continue;
                            }
                            // Stopped early at a non-fast-path instruction (e.g.
                            // MMIO, CSR, trap, AMO, WFI): fall directly into the
                            // exact single-step engine below for that instruction.
                        }
                    }
                    Err(error) => {
                        let current_pc = machine.state().pc;
                        let detail = machine
                            .failure()
                            .map(format_failure)
                            .unwrap_or_else(|| error.to_string());
                        return Ok(cli_result(
                            machine,
                            &placement,
                            1,
                            control.cycles(),
                            current_pc,
                            false,
                            Some(format!(
                                "Execution error at PC 0x{current_pc:016x}: {detail}"
                            )),
                        ));
                    }
                }
            }
        }

        // Reserve the slot before invoking the Hart.  A host failure in this
        // slot therefore cannot be retried even when it is the final budget
        // slot.
        control.start_slot();

        let current_pc = machine.state().pc;

        // Execute one Hart turn.  Only an InstructionRetired fact is a commit;
        // TrapEntered consumes a completed turn but is not an instruction
        // retirement.
        let pre_virt = if stats_active {
            let v = machine.state().virtualized;
            if let Some(s) = machine.fast_stats_mut() {
                s.observe_virtualization(v);
            }
            v
        } else {
            false
        };
        let mut turn = match machine.step_request(
            commit_logger.is_some() || hooks.observer.is_some(),
            false,
            !control.may_execute(),
        ) {
            Ok(turn) => turn,
            Err(error) => {
                let detail = machine
                    .failure()
                    .map(format_failure)
                    .unwrap_or_else(|| error.to_string());
                return Ok(cli_result(
                    machine,
                    &placement,
                    1,
                    control.cycles(),
                    current_pc,
                    false,
                    Some(format!(
                        "Execution error at PC 0x{current_pc:016x}: {detail}"
                    )),
                ));
            }
        };
        if stats_active {
            let outcome = &turn.hart().outcome;
            let waiting = matches!(outcome, StepOutcome::Waiting);
            let terminal_boundary_only = turn.synthetic_terminal_boundary();
            let debug_without_turn = matches!(
                outcome,
                StepOutcome::DebugHalted {
                    completed_turn: false,
                    ..
                }
            );
            let failed = matches!(outcome, StepOutcome::SimulatorFailure(_));
            let completed = !(failed || waiting || debug_without_turn);
            let control_facts = &turn.hart().control;
            let retired = control_facts.retired;
            let trapped = control_facts.trap_entered;
            let post_virt = machine.state().virtualized;
            if let Some(s) = machine.fast_stats_mut() {
                if terminal_boundary_only {
                    // Boundary-only terminal delivery without a guest turn or WFI wait.
                } else if waiting {
                    s.record_wfi_wait();
                } else {
                    s.record_single_step_turn(pre_virt, retired, trapped, completed);
                }
                s.observe_virtualization(post_virt);
            }
        }
        // Delivery is after completed Hart execution. It cannot roll back or
        // change the Hart outcome. Causal exit polling/accounting still runs.
        let mut reporting_error = commit_logger
            .as_mut()
            .and_then(|logger| turn.deliver(logger).err())
            .or_else(|| {
                hooks
                    .observer
                    .as_deref_mut()
                    .and_then(|sink| turn.deliver(sink).err())
            })
            .map(|error| format!("Commit log reporting failure after Hart boundary: {error}"));
        if let Err(error) = turn.finish_reporting(reporting_error.clone()) {
            reporting_error = Some(format!(
                "Boundary reporting synchronization failure: {error}{}",
                reporting_error
                    .map(|detail| format!("; {detail}"))
                    .unwrap_or_default()
            ));
        }
        if matches!(turn.hart().outcome, StepOutcome::Waiting) {
            if let Some(code) = extract_terminal_exit(turn.events()) {
                if let Some(boundary) = hooks.boundary.as_mut() {
                    boundary(&turn);
                }
                let pc = turn.hart().control.after_pc;
                drop(turn);
                return Ok(cli_result(
                    machine,
                    &placement,
                    code,
                    control.cycles(),
                    pc,
                    false,
                    reporting_error
                        .map(|error| format!("{error}; guest exit code {code} retained")),
                ));
            }
            if turn.boundary().no_progress && !turn.boundary().deadline_stop {
                let debugger_attached = machine.debugger_attached();
                let console_can_wait = if uart_rx.is_some() {
                    machine.uart_rx_available().map_err(|error| {
                        ExecutorError::ExecutionError(format!(
                            "UART console RX probe failed: {error}"
                        ))
                    })? > 0
                } else {
                    false
                };

                if console_can_wait && debugger_attached {
                    // Both `--console` RX and an attached debugger can wake an
                    // unbounded WFI. Service both wake sources so a debugger
                    // halt/disconnect is never starved by blocking stdin, and
                    // stdin EOF falls through to debugger wait instead of
                    // reporting `NoProgress`.
                    control.refund_uncompleted_slot();
                    drop(turn);
                    let mut stdin_eof = false;
                    loop {
                        let (hold, boundary) =
                            hold_for_debugger(machine, &mut control, bitbang.as_mut(), false)?;
                        if let Some((code, error)) = debug_stop(&boundary) {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                code,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                error,
                            ));
                        }
                        match hold {
                            DebugHold::Closed => {
                                return Ok(cli_result(
                                    machine,
                                    &placement,
                                    1,
                                    control.cycles(),
                                    machine.state().pc,
                                    false,
                                    Some(REMOTE_BITBANG_CLOSED.to_string()),
                                ));
                            }
                            DebugHold::Wait => break,
                            DebugHold::Run => {}
                        }
                        if machine.wfi_wake_pending().map_err(|error| {
                            ExecutorError::ExecutionError(format!("WFI wake probe failed: {error}"))
                        })? {
                            break;
                        }
                        let rx = uart_rx.as_ref().expect("console RX active");
                        match rx.recv_timeout(std::time::Duration::from_millis(5)) {
                            Ok(byte) => {
                                if let Err(error) = machine.receive_uart(byte) {
                                    return Ok(cli_result(
                                        machine,
                                        &placement,
                                        1,
                                        control.cycles(),
                                        machine.state().pc,
                                        false,
                                        Some(format!("UART console RX failed: {error}")),
                                    ));
                                }
                                let more_space = machine.uart_rx_available().map_err(|error| {
                                    ExecutorError::ExecutionError(format!(
                                        "UART console RX probe failed: {error}"
                                    ))
                                })?;
                                for _ in 0..more_space {
                                    match rx.try_recv() {
                                        Ok(more) => {
                                            if let Err(error) = machine.receive_uart(more) {
                                                return Ok(cli_result(
                                                    machine,
                                                    &placement,
                                                    1,
                                                    control.cycles(),
                                                    machine.state().pc,
                                                    false,
                                                    Some(format!(
                                                        "UART console RX failed: {error}"
                                                    )),
                                                ));
                                            }
                                        }
                                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                            uart_rx = None;
                                            break;
                                        }
                                    }
                                }
                                break;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                uart_rx = None;
                                stdin_eof = true;
                                break;
                            }
                        }
                    }
                    if stdin_eof {
                        // Console closed while debugger remains attached: block
                        // on the debugger instead of returning `NoProgress`.
                        let (hold, boundary) =
                            hold_for_debugger(machine, &mut control, bitbang.as_mut(), true)?;
                        if let Some((code, error)) = debug_stop(&boundary) {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                code,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                error,
                            ));
                        }
                        if matches!(hold, DebugHold::Closed) {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                1,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                Some(REMOTE_BITBANG_CLOSED.to_string()),
                            ));
                        }
                    }
                    continue;
                }

                if console_can_wait {
                    // In interactive `--console` mode without a debugger, an
                    // unbounded WFI with no armed timer waits for the next
                    // stdin byte (or EOF) instead of stopping immediately with
                    // `NoProgress`.
                    control.refund_uncompleted_slot();
                    drop(turn);
                    let rx = uart_rx.as_ref().expect("console RX active");
                    if let Ok(byte) = rx.recv() {
                        if let Err(error) = machine.receive_uart(byte) {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                1,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                Some(format!("UART console RX failed: {error}")),
                            ));
                        }
                        let more_space = machine.uart_rx_available().map_err(|error| {
                            ExecutorError::ExecutionError(format!(
                                "UART console RX probe failed: {error}"
                            ))
                        })?;
                        let mut disconnected = false;
                        for _ in 0..more_space {
                            match rx.try_recv() {
                                Ok(more) => {
                                    if let Err(error) = machine.receive_uart(more) {
                                        return Ok(cli_result(
                                            machine,
                                            &placement,
                                            1,
                                            control.cycles(),
                                            machine.state().pc,
                                            false,
                                            Some(format!("UART console RX failed: {error}")),
                                        ));
                                    }
                                }
                                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                    disconnected = true;
                                    break;
                                }
                            }
                        }
                        if disconnected {
                            uart_rx = None;
                        }
                        continue;
                    }
                    // Stdin closed with no other wake source: report NoProgress.
                    return Ok(cli_result(
                        machine,
                        &placement,
                        1,
                        control.cycles(),
                        current_pc,
                        false,
                        Some("NoProgress".to_string()),
                    ));
                }

                // D12: a WFI that has no future platform event waits for the next
                // DMI command instead of NoProgress when a debugger is attached.
                if debugger_attached {
                    control.refund_uncompleted_slot();
                    drop(turn);
                    let (hold, boundary) =
                        hold_for_debugger(machine, &mut control, bitbang.as_mut(), true)?;
                    if let Some((code, error)) = debug_stop(&boundary) {
                        return Ok(cli_result(
                            machine,
                            &placement,
                            code,
                            control.cycles(),
                            machine.state().pc,
                            false,
                            error,
                        ));
                    }
                    match hold {
                        DebugHold::Closed => {
                            return Ok(cli_result(
                                machine,
                                &placement,
                                1,
                                control.cycles(),
                                machine.state().pc,
                                false,
                                Some(REMOTE_BITBANG_CLOSED.to_string()),
                            ));
                        }
                        DebugHold::Run | DebugHold::Wait => continue,
                    }
                }
            }
            let diagnostic = if turn.boundary().deadline_stop {
                "DeadlineReached"
            } else {
                "NoProgress"
            };
            return Ok(cli_result(
                machine,
                &placement,
                1,
                control.cycles(),
                current_pc,
                false,
                Some(diagnostic.to_string()),
            ));
        }
        // An entry that did not complete a turn has no guest exit to report.
        // A completed single-step still runs the Stage 5 exit check. Contract
        // D9 counts the step. D12 ends the process on guest exit.
        let completed_debug = matches!(
            turn.hart().outcome,
            StepOutcome::DebugHalted {
                completed_turn: true,
                ..
            }
        );
        if let StepOutcome::DebugHalted {
            completed_turn: false,
            ..
        } = turn.hart().outcome
        {
            if machine.debugger_attached() {
                control.refund_uncompleted_slot();
                machine.publish_completed_turns(control.cycles());
                drop(turn);
                continue;
            }
            let pc = turn.hart().control.after_pc;
            drop(turn);
            return Ok(cli_result(
                machine,
                &placement,
                1,
                control.cycles(),
                pc,
                false,
                Some("DebugHalted".to_string()),
            ));
        }
        let step = match &turn.hart().outcome {
            StepOutcome::InstructionRetired(_) | StepOutcome::InstructionInProgress(_) => Ok(()),
            StepOutcome::TrapEntered(trap) => match trap.continuation {
                TrapContinuationPolicy::ContinueToGuestHandler => Ok(()),
            },
            StepOutcome::Waiting => unreachable!("a waiting hart already stopped the run"),
            StepOutcome::DebugHalted {
                completed_turn: true,
                ..
            } => Ok(()),
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            } => unreachable!("an incomplete debug halt already stopped the run"),
            StepOutcome::SimulatorFailure(failure) => Err(format_failure(failure.clone())),
        };
        // Raw callback facts are visible only after the parent Hart transition.
        let htif_exit = extract_terminal_exit(turn.events());
        let mut observe_htif = |_| {
            if verbose {
                if let Some(code) = htif_exit {
                    eprintln!("[DEBUG] HTIF exit signal detected: code={}", code);
                }
            }
            htif_exit
        };
        let mut poll_error: Option<String> = None;
        let mut observe_ram = |cycles: u64| {
            if !turn.hart().control.retired {
                return None;
            }
            {
                machine.observe_tohost(&mut turn, tohost_pa);
                // quantum F2: a non-zero RAM `tohost` value syncs before the
                // shared exit rule decodes it; a zero poll is not a sync.
                if let Err(error) = machine.sync_after_tohost(&mut turn) {
                    poll_error = Some(format!("tohost sync failed: {error}"));
                }
                match &turn.tohost().expect("requested signal fact").value {
                    Ok(value) => {
                        let tohost_value = *value;
                        // Track tohost value changes for debugging
                        if verbose && tohost_value != last_tohost_value {
                            eprintln!(
                                "[DEBUG] Cycle {}: tohost changed from 0x{:016x} to 0x{:016x}",
                                cycles, last_tohost_value, tohost_value
                            );
                            last_tohost_value = tohost_value;
                        }

                        // The shared exit rule decodes the value and clears
                        // the signal only after the code is retained.
                        let (exit_code, clear_failure) =
                            RunControl::take_ram_exit(tohost_value, || {
                                machine.clear_signal(&turn, tohost_pa, verbose)
                            });
                        if let Some(error) = clear_failure {
                            if is_host_view_failure(&error) {
                                poll_error = Some(format!("tohost clear failed: {error}"));
                            }
                        }
                        if let Some(exit_code_val) = exit_code {
                            if verbose {
                                eprintln!("[DEBUG] Exit signal detected: code={}", exit_code_val);
                            }
                            return Some(exit_code_val);
                        } else if tohost_value != 0 && verbose {
                            // Non-zero but without exit command marker - possible memory corruption or other command
                            eprintln!("[WARN] tohost has non-command value: {:#x}", tohost_value);
                        }
                    }
                    Err(e) => {
                        // A failed or short debug transport is a host failure,
                        // never a guest-visible fault (dev-plan D6). An ordinary
                        // unmapped address keeps the existing lower-priority
                        // observation behavior: a later HTIF exit still wins.
                        if is_host_view_failure(e) {
                            poll_error = Some(format!("tohost read failed: {e}"));
                            if verbose {
                                eprintln!("[DEBUG] Cycle {}: tohost read failed: {}", cycles, e);
                            }
                        } else if verbose && cycles.is_multiple_of(1000) {
                            eprintln!("[DEBUG] Cycle {}: tohost read failed: {}", cycles, e);
                        }
                    }
                }
            }

            None
        };
        // Priority is configuration data; RunControl traverses it lazily.
        decision = control.after_completed(
            step.map_err(|e| format!("Execution error at PC 0x{:016x}: {}", current_pc, e)),
            &mut [&mut observe_htif, &mut observe_ram],
        );
        if let Some(boundary) = hooks.boundary.as_mut() {
            boundary(&turn);
        }
        if reporting_error.is_none() {
            reporting_error = poll_error;
        }
        if let Some(error) = reporting_error {
            let (code, boundary_context) = match decision {
                RunDecision::GuestExit(code) => {
                    (code, format!("; guest exit code {code} retained"))
                }
                RunDecision::Timeout => (
                    1,
                    "; execution budget exhausted at this boundary".to_owned(),
                ),
                _ => (1, String::new()),
            };
            drop(turn);
            return Ok(cli_result(
                machine,
                &placement,
                code,
                control.cycles(),
                machine.state().pc,
                false,
                Some(error + &boundary_context),
            ));
        }
        let checkpoint_events = if CHECKPOINT && hooks.checkpoint.is_some() {
            Some(turn.events().to_vec())
        } else {
            None
        };
        drop(turn);
        if CHECKPOINT {
            if let Some(events) = checkpoint_events {
                if matches!(decision, RunDecision::Continue | RunDecision::Timeout) {
                    if let Some(stop) =
                        checkpoint_at_boundary(machine, &placement, &control, hooks, &events)?
                    {
                        return Ok(stop);
                    }
                }
            }
        }
        match &decision {
            RunDecision::GuestExit(code) => {
                return Ok(cli_result(
                    machine,
                    &placement,
                    *code,
                    control.cycles(),
                    machine.state().pc,
                    false,
                    None,
                ));
            }
            RunDecision::Continue | RunDecision::Timeout => {
                if completed_debug {
                    if machine.debugger_attached() {
                        machine.publish_completed_turns(control.cycles());
                        continue;
                    }
                    return Ok(cli_result(
                        machine,
                        &placement,
                        1,
                        control.cycles(),
                        machine.state().pc,
                        false,
                        Some("DebugHalted".to_string()),
                    ));
                }
                // Preserve periodic diagnostics on the final timeout slot.
                if verbose && control.cycles().is_multiple_of(1000) {
                    let state = machine.state();
                    eprintln!(
                        "[DEBUG] Cycle {}: PC=0x{:010x}, ra={}, sp={}, gp={}",
                        control.cycles(),
                        current_pc,
                        state.regs[1],
                        state.regs[2],
                        state.regs[3]
                    );
                }
            }
            RunDecision::ExecutionError(error) => {
                return Ok(cli_result(
                    machine,
                    &placement,
                    1,
                    control.cycles(),
                    current_pc,
                    false,
                    Some(error.clone()),
                ));
            }
        }
    }

    // Timeout reached
    if verbose {
        eprintln!(
            "[DEBUG] Timeout at cycle {}: PC=0x{:016x}, tohost=0x{:016x}",
            control.cycles(),
            machine.state().pc,
            last_tohost_value
        );
    }

    Ok(cli_result(
        machine,
        &placement,
        1, // Non-zero indicates abnormal termination
        control.cycles(),
        machine.state().pc,
        true,
        Some(control.timeout_message()),
    ))
}

/// Load and execute an ELF file from a file path
///
/// # Arguments
/// * `elf_path` - Path to ELF file
/// * `max_cycles` - Maximum cycles before timeout
/// * `tohost_addr` - Optional tohost address for exit detection
/// * `log_commits` - Optional path to write commit log (Spike-compatible format)
/// * `verbose` - Whether to print verbose debug output
///
/// # Returns
/// ExecutionResult
pub fn load_and_run_file(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_file_with_isa(
        elf_path,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        IsaProfile::default(),
    )
}

/// [`load_and_run_file`] under an explicit Machine ISA profile
/// (contract D3). The profile is not inferred from ELF `e_flags`.
pub fn load_and_run_file_with_isa(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    // Read ELF file
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;

    load_and_run_with_isa(
        &elf_data,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        isa,
    )
}

/// [`load_and_run_file`] with a `remote_bitbang` socket.
pub fn load_and_run_file_with_debug(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: RemoteBitbangConfig,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_file_with_debug_isa(
        elf_path,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        IsaProfile::default(),
    )
}

/// [`load_and_run_file_with_debug`] under an explicit Machine ISA profile
/// (contract D3).
pub fn load_and_run_file_with_debug_isa(
    elf_path: &str,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: RemoteBitbangConfig,
    isa: IsaProfile,
) -> Result<ExecutionResult, ExecutorError> {
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
    load_and_run_with_debug_isa(
        &elf_data,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        debug,
        isa,
    )
}

/// Runs one ELF file under an explicit [`MachineConfig`].
///
/// This is the additive public entry point for a selectable RAM transport
/// (dev-plan D2).  The configuration supplies the Platform kind, ISA profile,
/// blocking target and host callbacks; ELF parsing still supplies image
/// placement and the declared `tohost` location.  `tohost_addr` takes
/// precedence over [`MachineConfig::tohost_override`] and is applied to both
/// the Machine and the run loop's exit polling.
///
/// `debug` attaches the existing `remote_bitbang` OpenOCD transport when
/// present.  Every other facade keeps the native route unchanged.
pub fn load_and_run_file_with_config(
    elf_path: &str,
    config: MachineConfig,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: Option<RemoteBitbangConfig>,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_file_with_config_and_rx(
        elf_path,
        config,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        None,
    )
}

/// [`load_and_run_file_with_config`] with an optional host-to-guest UART RX
/// channel for interactive or scripted serial console runs (`--console`).
#[allow(clippy::too_many_arguments)]
pub fn load_and_run_file_with_config_and_rx(
    elf_path: &str,
    config: MachineConfig,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: Option<RemoteBitbangConfig>,
    uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
) -> Result<ExecutionResult, ExecutorError> {
    let elf_data = std::fs::read(elf_path)
        .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
    let image = Arc::new(LoadImage::parse(&elf_data)?);
    load_and_run_image_with_config_and_rx(
        image,
        config,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        uart_rx,
    )
}

/// Runs a pre-constructed [`LoadImage`] (ELF or raw binary firmware) under an
/// explicit [`MachineConfig`] and optional UART RX stream.
#[allow(clippy::too_many_arguments)]
pub fn load_and_run_image_with_config_and_rx(
    image: Arc<LoadImage>,
    config: MachineConfig,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: Option<RemoteBitbangConfig>,
    uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
) -> Result<ExecutionResult, ExecutorError> {
    load_and_run_image_with_config_and_stats(
        image,
        config,
        max_cycles,
        tohost_addr,
        log_commits,
        verbose,
        debug,
        uart_rx,
        None,
    )
}

/// Runs a pre-constructed [`LoadImage`] (ELF or raw binary firmware) under an
/// explicit [`MachineConfig`], optional UART RX stream, and optional JSON
/// destination path for opt-in fast-path diagnostics.
#[allow(clippy::too_many_arguments)]
pub fn load_and_run_image_with_config_and_stats(
    image: Arc<LoadImage>,
    config: MachineConfig,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    debug: Option<RemoteBitbangConfig>,
    uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
    fast_path_stats: Option<PathBuf>,
) -> Result<ExecutionResult, ExecutorError> {
    let mut config = config;
    let tohost_addr = tohost_addr.or(config.tohost_override);
    config.tohost_override = tohost_addr;
    let hooks = NativeHooks {
        config: Some(config),
        debug,
        uart_rx,
        fast_path_stats,
        ..NativeHooks::default()
    };
    run_native_image(
        image,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        None,
        hooks,
    )
    .map(|(result, _)| result)
}

/// Runs a pre-constructed [`LoadImage`] under an explicit [`MachineConfig`]
/// with a Runner-owned §4.1 [`CheckpointRequest`] (ADR-0007 §4.1).
#[allow(clippy::too_many_arguments)]
pub fn load_and_run_image_with_checkpoint(
    image: Arc<LoadImage>,
    config: MachineConfig,
    request: CheckpointRequest,
    max_cycles: Option<u64>,
    tohost_addr: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
    fast_path_stats: Option<PathBuf>,
) -> Result<(ExecutionResult, CheckpointRunOutcome), ExecutorError> {
    let mut config = config;
    let tohost_addr = tohost_addr.or(config.tohost_override);
    config.tohost_override = tohost_addr;
    let hooks = NativeHooks {
        config: Some(config),
        uart_rx,
        fast_path_stats,
        checkpoint: Some(CheckpointDriver::new(request)),
        ..NativeHooks::default()
    };
    run_native_image(
        image,
        max_cycles,
        tohost_addr,
        log_commits.as_deref(),
        verbose,
        None,
        hooks,
    )
}

/// Restores a checkpoint and runs the restored native Machine, rebinding only
/// the supplied host bindings (ADR-0007 §6).
#[allow(clippy::too_many_arguments)]
pub fn load_and_run_restored_checkpoint<R: std::io::Read>(
    reader: R,
    hosts: RestoreHosts,
    max_cycles: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    uart_rx: Option<std::sync::mpsc::Receiver<u8>>,
    fast_path_stats: Option<PathBuf>,
) -> Result<(ExecutionResult, CheckpointRunOutcome), ExecutorError> {
    let machine = Machine::restore(reader, hosts).map_err(|error| {
        ExecutorError::ExecutionError(format!("checkpoint restore failed: {error}"))
    })?;
    let map_error = |error: crate::machine::MachineError| {
        ExecutorError::ExecutionError(format!("checkpoint restore failed: {error}"))
    };
    let restored_start_virtual_time = machine.virtual_time().map_err(map_error)?;
    let restored_start_completed_turns = machine
        .hart_counters()
        .map_err(map_error)?
        .into_iter()
        .map(|counters| counters.completed_turns)
        .collect();
    let restored_start_virtualized = machine
        .inspect_all()
        .map_err(map_error)?
        .into_iter()
        .map(|inspection| inspection.hart.virtualized)
        .collect();
    let mut owned = OwnedMachine::from_restored(machine).map_err(map_error)?;
    let image = owned.image();
    let placement = ImagePlacement::new(
        image.base_addr(),
        image.memory_size(),
        image.tohost(),
        image.signature().cloned(),
    );
    let entry_point = image.entry_point();
    let tohost = owned.selected_tohost();
    let mut hooks = NativeHooks {
        uart_rx,
        fast_path_stats,
        restored_start: Some(RestoredStartFacts {
            virtual_time: restored_start_virtual_time,
            completed_turns: restored_start_completed_turns,
            virtualized: restored_start_virtualized,
        }),
        ..NativeHooks::default()
    };
    let max_cycles = max_cycles.unwrap_or(DEFAULT_MAX_CYCLES);
    execute_owned_machine(
        &mut owned,
        placement,
        max_cycles,
        None,
        log_commits.as_deref(),
        verbose,
        None,
        &mut hooks,
        tohost,
        entry_point,
    )
}
