//! The flat-memory `RiscVSimulator` facade and legacy step helpers.

use crate::core::{CoreState, RiscvCore, StepOutcome, TrapContinuationPolicy};
use crate::elf::{ElfError, LoadImage};
use crate::jtag::RemoteBitbangConfig;
use crate::machine::{
    IsaProfile, MachineConfig, MaxPagingMode, OwnedMachine, PlatformKind, PmpEntries,
};
use crate::memory::MemoryInterface;
use std::sync::{Arc, Mutex};

use super::*;

/// Reset only Hart architectural state through the legacy compatibility API.
/// This does not restore RAM/devices or prove Machine drain/fresh lifecycle.
pub fn reset_core(core: &mut RiscvCore, entry_point: u64, base_addr: u64) {
    core.reset(entry_point, base_addr);
}

/// Run one Hart step through the legacy core API.
///
/// `Ok(())` includes [`StepOutcome::Waiting`]. This helper does not publish
/// interrupt lines or advance `mtime`, so a caller that loops while the
/// result is `Ok` spins after a legal WFI. The public run loops stop on
/// that wait.
pub fn step_once(core: &mut RiscvCore) -> Result<(), ExecutorError> {
    core.step()
        .map_err(|e| ExecutorError::ExecutionError(e.to_string()))
}

/// Get current core state
pub fn get_core_state(core: &RiscvCore) -> CoreState {
    core.state().clone()
}

/// Execute multiple steps and check for exit signal
pub fn run_until_exit(
    simulator: &mut RiscVSimulator,
    max_cycles: u64,
) -> Result<ExecutionResult, ExecutorError> {
    simulator.run(Some(max_cycles))
}

/// Simplified RISC-V Simulator wrapper
///
/// The wrapper owns one flat RAM image. Guest virtual addresses are converted to
/// flat storage offsets by subtracting the loaded image's base address; those
/// flat offsets are the same address space used by [`RiscVSimulator::read_mem`],
/// [`RiscVSimulator::write_mem`] and [`RiscVSimulator::set_tohost`].
///
/// # Exit signal configuration
///
/// The exit signal polled by [`RiscVSimulator::run`] is selected in this order:
///
/// 1. An explicit [`RiscVSimulator::set_tohost`] flat offset.
/// 2. The `.tohost`/`tohost` metadata of the loaded image, converted from its
///    guest address to a flat offset at load time.
/// 3. The default tohost address.
///
/// Loading an image that declares its own tohost discards a manual offset set
/// *before* the load, so the image's declared signal wins. Calling `set_tohost`
/// after loading always overrides the image. Loading an image with no declared
/// tohost clears a previous image's derived offset instead of reusing it.
pub struct RiscVSimulator {
    /// Exclusive Machine owns the actual Hart and borrows it without copying.
    pub(super) machine: OwnedMachine,
    /// Shared memory
    memory: Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
    /// Explicit flat storage offset set through `set_tohost`
    manual_tohost: Option<u64>,
    /// Loaded image placement; resolved through the shared address forms
    image: ImagePlacement,
    /// Maximum cycles
    max_cycles: u64,
    /// Verbose output flag
    verbose: bool,
}

impl RiscVSimulator {
    /// Create new simulator with memory
    pub fn new(mem_size: usize) -> Self {
        Self::new_with_isa(mem_size, IsaProfile::default())
    }

    /// [`Self::new`] under an explicit Machine ISA profile (contract D3).
    ///
    /// The profile is Machine composition configuration fixed for the
    /// Machine's lifetime; it is not inferred from any loaded ELF.
    pub fn new_with_isa(mem_size: usize, isa: IsaProfile) -> Self {
        Self::new_with_extensions(mem_size, isa, Vec::new())
            .expect("flat compatibility constructor")
    }

    /// Creates a flat simulator with an explicit [`IsaProfile`] and validated pluggable
    /// ISA/CSR extensions (ADR-0005 §2.1).
    pub fn new_with_extensions(
        mem_size: usize,
        isa: IsaProfile,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_paging(mem_size, isa, None, extensions)
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, and validated pluggable ISA/CSR extensions.
    pub fn new_with_paging(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            extensions,
        )
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, [`PmpEntries`] capability, and validated pluggable ISA/CSR extensions.
    pub fn new_with_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: PmpEntries,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            Some(pmp_entries),
            None,
            None,
            None,
            None,
            None,
            None,
            extensions,
        )
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, [`PmpEntries`] capability, optional `pointer_masking` override, and
    /// validated pluggable ISA/CSR extensions.
    pub fn new_with_full_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: PmpEntries,
        pointer_masking: Option<bool>,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            Some(pmp_entries),
            pointer_masking,
            None,
            None,
            None,
            None,
            None,
            extensions,
        )
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, [`PmpEntries`] capability, optional `pointer_masking` override,
    /// `Svinval`/`Svnapot` capabilities, and validated pluggable ISA/CSR extensions.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_privileged_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: PmpEntries,
        pointer_masking: Option<bool>,
        svinval: bool,
        svnapot: bool,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            Some(pmp_entries),
            pointer_masking,
            Some(svinval),
            Some(svnapot),
            None,
            None,
            None,
            extensions,
        )
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, [`PmpEntries`] capability, optional `pointer_masking` override,
    /// Milestone 3/4 capabilities (`svinval`, `svnapot`, `ssstateen`, `sscofpmf`, `hypervisor`),
    /// and validated pluggable ISA/CSR extensions.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_all_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: PmpEntries,
        pointer_masking: Option<bool>,
        svinval: bool,
        svnapot: bool,
        ssstateen: bool,
        sscofpmf: bool,
        hypervisor: bool,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            Some(pmp_entries),
            pointer_masking,
            Some(svinval),
            Some(svnapot),
            Some(ssstateen),
            Some(sscofpmf),
            Some(hypervisor),
            extensions,
        )
    }

    /// Creates a flat simulator with explicit [`IsaProfile`], optional [`MaxPagingMode`]
    /// override, [`PmpEntries`] capability, optional `pointer_masking` override,
    /// all Milestone 3 RVA23S64 capabilities (`svinval`, `svnapot`, `ssstateen`,
    /// `sscofpmf`), and validated pluggable ISA/CSR extensions.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_rva23s64_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: PmpEntries,
        pointer_masking: Option<bool>,
        svinval: bool,
        svnapot: bool,
        ssstateen: bool,
        sscofpmf: bool,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        Self::new_with_optional_capabilities(
            mem_size,
            isa,
            max_paging_mode,
            Some(pmp_entries),
            pointer_masking,
            Some(svinval),
            Some(svnapot),
            Some(ssstateen),
            Some(sscofpmf),
            None,
            extensions,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_optional_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        max_paging_mode: Option<MaxPagingMode>,
        pmp_entries: Option<PmpEntries>,
        pointer_masking: Option<bool>,
        svinval: Option<bool>,
        svnapot: Option<bool>,
        ssstateen: Option<bool>,
        sscofpmf: Option<bool>,
        hypervisor: Option<bool>,
        extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    ) -> Result<Self, ExecutorError> {
        let mut config = MachineConfig::new(PlatformKind::Flat);
        config.isa = isa;
        config.max_paging_mode = max_paging_mode;
        config.pmp_entries = pmp_entries;
        config.pointer_masking = pointer_masking;
        config.svinval = svinval;
        config.svnapot = svnapot;
        config.ssstateen = ssstateen;
        config.sscofpmf = sscofpmf;
        config.hypervisor = hypervisor;
        config.extensions = extensions;
        Self::from_flat_config(mem_size, config)
    }

    /// Creates a flat simulator with explicit overrides for `Svade` and `Svadu`.
    /// Enabling either capability requires `Rva23S64`.
    pub fn new_with_ad_capabilities(
        mem_size: usize,
        isa: IsaProfile,
        svade: bool,
        svadu: bool,
    ) -> Result<Self, ExecutorError> {
        let mut config = MachineConfig::new(PlatformKind::Flat)
            .with_svade(svade)
            .with_svadu(svadu);
        config.isa = isa;
        Self::from_flat_config(mem_size, config)
    }

    fn from_flat_config(mem_size: usize, config: MachineConfig) -> Result<Self, ExecutorError> {
        let machine = OwnedMachine::new(config, Arc::new(LoadImage::blank(mem_size)))
            .map_err(|err| ExecutorError::ExecutionError(err.to_string()))?;
        let memory = machine.memory().clone();
        Ok(Self {
            machine,
            memory,
            manual_tohost: None,
            image: ImagePlacement::default(),
            max_cycles: DEFAULT_MAX_CYCLES,
            verbose: false,
        })
    }

    /// Returns the configured maximum hardware paging mode on the underlying Machine.
    pub fn max_paging_mode(&self) -> MaxPagingMode {
        self.machine.state().csr.max_paging_mode()
    }

    /// Returns the configured PMP entry count on the underlying Machine.
    pub fn pmp_entries(&self) -> PmpEntries {
        self.machine.state().csr.pmp_entries()
    }

    /// Returns whether Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`) is enabled on the underlying Machine.
    pub fn pointer_masking(&self) -> bool {
        self.machine.state().csr.pointer_masking()
    }

    /// Returns whether `Svinval` 1.0 (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`) is enabled.
    pub fn svinval(&self) -> bool {
        self.machine.state().csr.svinval()
    }

    /// Returns whether `Svnapot` 1.0 (64 KiB contiguous NAPOT leaf PTEs) is enabled.
    pub fn svnapot(&self) -> bool {
        self.machine.state().csr.svnapot()
    }

    /// Returns whether `Svade` is configured on the underlying Machine.
    pub fn svade(&self) -> bool {
        self.machine.state().csr.svade()
    }

    /// Returns whether `Svadu` is configured on the underlying Machine.
    pub fn svadu(&self) -> bool {
        self.machine.state().csr.svadu()
    }

    /// Returns whether `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`) is enabled.
    pub fn ssstateen(&self) -> bool {
        self.machine.state().csr.ssstateen()
    }

    /// Returns whether `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*`, `LCOFI`) is enabled.
    pub fn sscofpmf(&self) -> bool {
        self.machine.state().csr.sscofpmf()
    }

    /// Returns whether `H` (Hypervisor 1.0) is enabled.
    pub fn hypervisor(&self) -> bool {
        self.machine.state().csr.hypervisor()
    }

    /// Flat storage offset polled by [`RiscVSimulator::run`] for the exit signal.
    ///
    /// Re-resolving the image's declared signal cannot fail here: the loaded
    /// image and its memory are replaced together in [`RiscVSimulator::load_elf`],
    /// and a declared signal that this configuration cannot address is rejected
    /// before either is assigned. Keep that pairing if the load path changes.
    fn tohost_offset(&self) -> Result<u64, ExecutorError> {
        match self.manual_tohost {
            Some(addr) => Ok(addr),
            None => Ok(self
                .image
                .tohost(self.image.address_form())?
                .unwrap_or(DEFAULT_TOHOST)),
        }
    }

    /// Set verbosity
    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
        self.machine.set_verbose(verbose);
    }

    /// Attach a debugger. DMI transactions on the returned port are admitted
    /// at Hart boundaries. [`Self::run_debug`] is the JTAG `remote_bitbang` path.
    pub fn attach_debugger(&mut self) -> crate::machine::DebugPort {
        self.machine.attach_debugger()
    }

    /// Read one DMI register on the owned hart. Refused while an instruction
    /// is in progress.
    pub fn dmi_read(&mut self, addr: u8) -> Result<u32, ExecutorError> {
        self.machine
            .dmi_read(addr)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }

    /// Write one DMI register on the owned hart. Refused while an instruction
    /// is in progress. A rising `ndmreset` reloads the installed image.
    pub fn dmi_write(&mut self, addr: u8, value: u32) -> Result<(), ExecutorError> {
        self.machine
            .dmi_write(addr, value)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        // `ndmreset` replaces the RAM generation. Later flat reads follow it.
        self.memory = self.machine.memory().clone();
        self.machine.set_verbose(self.verbose);
        self.machine.select_signal(self.tohost_offset()?);
        Ok(())
    }

    /// Debugger write of `dcsr` on the loaded hart. Returns the stored value.
    pub fn write_dcsr(&mut self, value: u64) -> u64 {
        self.machine.write_dcsr(value)
    }

    pub fn dcsr(&self) -> u64 {
        self.machine.dcsr()
    }

    pub fn dpc(&self) -> u64 {
        self.machine.dpc()
    }

    /// Load ELF data into memory and reset the core to its entry point.
    ///
    /// # Address handling
    /// The image is loaded into the wrapper's flat RAM relative to the lowest
    /// segment address, and the core is reset with that base so guest addresses
    /// translate to flat offsets by subtraction. The image's declared
    /// `.tohost`/`tohost` metadata is converted the same way, so
    /// [`RiscVSimulator::run`] polls the signal the guest actually writes. This
    /// is storage adaptation for the flat configuration; it is not guest
    /// virtual-to-physical translation and it grants no UART/HTIF device
    /// mapping. Use [`load_and_run`] for the native bus configuration.
    ///
    /// Loading replaces the previous image and its exit configuration.
    ///
    /// # Errors
    /// A declared tohost that the flat image cannot use, because it is below the
    /// image base, outside the image memory, or not eight-byte aligned at its
    /// flat offset, fails the load instead of silently timing out later.
    ///
    /// # Returns
    /// The entry point address from the ELF header
    pub fn load_elf(&mut self, elf_data: &[u8]) -> Result<u64, ExecutorError> {
        let description = Arc::new(LoadImage::parse(elf_data)?);
        let entry_point = description.entry_point();
        let base_addr = description.base_addr();
        let sig = description.signature().cloned();
        let tohost = description.tohost();
        // Resolve image-derived metadata before mutating wrapper state, so a
        // placement this configuration cannot address leaves the wrapper
        // unchanged.
        let image = ImagePlacement::new(base_addr, description.memory_size(), tohost, sig);
        if let (Some(guest), Some(offset)) =
            (image.tohost_guest(), image.tohost(image.address_form())?)
        {
            if !offset.is_multiple_of(8) {
                return Err(ExecutorError::ExecutionError(format!(
                    "ELF tohost address 0x{guest:016x} maps to flat offset 0x{offset:016x}, which the exit poll cannot read eight-byte aligned"
                )));
            }
        }

        self.machine
            .install(description)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        self.machine.set_verbose(self.verbose);
        self.memory = self.machine.memory().clone();

        // Replace image-owned metadata. A manual offset set before this load is
        // superseded when the image declares its own tohost; an image without
        // metadata must not inherit the previous image's derived offset.
        if image.tohost_guest().is_some() {
            self.manual_tohost = None;
        }
        self.image = image;
        self.machine.select_signal(self.tohost_offset()?);

        Ok(entry_point)
    }

    /// Load ELF from file
    pub fn load_elf_file(&mut self, path: &str) -> Result<u64, ExecutorError> {
        let data = std::fs::read(path)
            .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))?;
        self.load_elf(&data)
    }

    /// Set maximum cycles
    pub fn set_max_cycles(&mut self, cycles: u64) {
        self.max_cycles = cycles;
    }

    /// Set the flat storage offset polled for the guest exit signal.
    ///
    /// `addr` is an offset into the wrapper's flat RAM, the same address space
    /// used by [`RiscVSimulator::read_mem`] and [`RiscVSimulator::write_mem`]. It
    /// is not an ELF/guest virtual address and is not translated.
    ///
    /// An explicit offset overrides image-declared tohost metadata. When it is
    /// called before [`RiscVSimulator::load_elf`], the loaded image's own
    /// declared tohost still takes precedence; call it after loading to override
    /// the image.
    pub fn set_tohost(&mut self, addr: u64) {
        self.manual_tohost = Some(addr);
        self.machine.select_signal(addr);
    }

    /// Step one instruction
    pub fn step(&mut self) -> Result<(), ExecutorError> {
        let turn = self.machine.step(false).map_err(|error| {
            ExecutorError::ExecutionError(
                self.machine
                    .failure()
                    .map(format_failure)
                    .unwrap_or_else(|| error.to_string()),
            )
        })?;
        match &turn.hart().outcome {
            StepOutcome::SimulatorFailure(failure) => Err(ExecutorError::ExecutionError(
                format_failure(failure.clone()),
            )),
            StepOutcome::DebugHalted { .. }
            | StepOutcome::InstructionRetired(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting => Ok(()),
        }
    }

    /// Run until the guest exits, the budget is exhausted, or a step fails.
    ///
    /// The exit signal is polled at the configured flat storage offset after
    /// every completed Hart turn. A decoded guest exit is retained before the
    /// RAM signal is cleared, so a nonzero exit code is reported exactly once.
    /// The reported cycle count and `final_pc` describe the completed boundary
    /// that exposed the signal. A zero budget executes no turn and reports a
    /// timeout, and an exit in the final permitted slot is not a timeout.
    pub fn run(&mut self, max_cycles: Option<u64>) -> Result<ExecutionResult, ExecutorError> {
        self.run_inner(max_cycles, None)
    }

    /// [`Self::run`] while serving `remote_bitbang` on `debug.port`.
    ///
    /// `debug.halted` stops the hart before the first instruction. The flat
    /// loop accepts the same flags as the native loop.
    pub fn run_debug(
        &mut self,
        max_cycles: Option<u64>,
        debug: RemoteBitbangConfig,
    ) -> Result<ExecutionResult, ExecutorError> {
        self.run_inner(max_cycles, Some(debug))
    }

    fn run_inner(
        &mut self,
        max_cycles: Option<u64>,
        debug: Option<RemoteBitbangConfig>,
    ) -> Result<ExecutionResult, ExecutorError> {
        let max_cycles = max_cycles.unwrap_or(self.max_cycles);
        let tohost = self.tohost_offset()?;
        // The started-slot budget, completed-turn count and exit rule come from the shared
        // run control; this loop owns stepping and its own diagnostics.
        let mut control = RunControl::new(max_cycles);
        let _debug_session = self.machine.arm_debug_session();
        if let Err(error) = self.machine.admit() {
            let detail = self
                .machine
                .failure()
                .map(format_failure)
                .unwrap_or_else(|| error.to_string());
            return Ok(self.finish(0, 1, false, Some(format!("Execution error: {detail}"))));
        }

        // Track last tohost value for verbose diagnostics
        let mut last_tohost_value: u64 = 0;

        let initial = self
            .machine
            .control_boundary(!control.may_execute())
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        let mut decision = if initial.budget_exhausted {
            RunDecision::Timeout
        } else {
            control.start::<String>()
        };
        let mut bitbang = match debug.as_ref() {
            Some(config) => Some(open_bitbang(&mut self.machine, config)?),
            None => None,
        };
        if debug.as_ref().is_some_and(|config| config.halted) {
            self.machine
                .request_halt()
                .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        }
        while matches!(decision, RunDecision::Continue) {
            let (hold, boundary) =
                hold_for_debugger(&mut self.machine, &mut control, bitbang.as_mut(), false)?;
            if let Some((code, error)) = debug_stop(&boundary) {
                self.memory = self.machine.memory().clone();
                return Ok(self.finish(control.cycles(), code, false, error));
            }
            match hold {
                DebugHold::Wait => {
                    self.memory = self.machine.memory().clone();
                    continue;
                }
                DebugHold::Closed => {
                    self.memory = self.machine.memory().clone();
                    return Ok(self.finish(
                        control.cycles(),
                        1,
                        false,
                        Some(REMOTE_BITBANG_CLOSED.to_string()),
                    ));
                }
                DebugHold::Run => {
                    self.memory = self.machine.memory().clone();
                }
            }
            // Reserve the slot before invoking the Hart.  A host failure in the
            // final slot consumes it without completing a reported turn.
            control.start_slot();
            let mut turn = match self
                .machine
                .step_request(false, false, !control.may_execute())
            {
                Ok(turn) => turn,
                Err(error) => {
                    let detail = self
                        .machine
                        .failure()
                        .map(format_failure)
                        .unwrap_or_else(|| error.to_string());
                    return Ok(self.finish(
                        control.cycles(),
                        1,
                        false,
                        Some(format!("Execution error: {detail}")),
                    ));
                }
            };
            if matches!(turn.hart().outcome, StepOutcome::Waiting) {
                // D12: a WFI that has no future platform event waits for the next
                // DMI command instead of NoProgress when a debugger is attached.
                if self.machine.debugger_attached()
                    && turn.boundary().no_progress
                    && !turn.boundary().deadline_stop
                {
                    control.refund_uncompleted_slot();
                    drop(turn);
                    let (hold, boundary) =
                        hold_for_debugger(&mut self.machine, &mut control, bitbang.as_mut(), true)?;
                    if let Some((code, error)) = debug_stop(&boundary) {
                        self.memory = self.machine.memory().clone();
                        return Ok(self.finish(control.cycles(), code, false, error));
                    }
                    match hold {
                        DebugHold::Closed => {
                            self.memory = self.machine.memory().clone();
                            return Ok(self.finish(
                                control.cycles(),
                                1,
                                false,
                                Some(REMOTE_BITBANG_CLOSED.to_string()),
                            ));
                        }
                        DebugHold::Run | DebugHold::Wait => {
                            self.memory = self.machine.memory().clone();
                            continue;
                        }
                    }
                }
                let diagnostic = if turn.boundary().deadline_stop {
                    "DeadlineReached"
                } else {
                    "NoProgress"
                };
                return Ok(self.finish(control.cycles(), 1, false, Some(diagnostic.to_string())));
            }
            // An entry that did not complete a turn has no guest exit to report.
            // A completed single-step still runs the Stage 5 exit check.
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
                if self.machine.debugger_attached() {
                    control.refund_uncompleted_slot();
                    self.machine.publish_completed_turns(control.cycles());
                    drop(turn);
                    continue;
                }
                drop(turn);
                return Ok(self.finish(
                    control.cycles(),
                    1,
                    false,
                    Some("DebugHalted".to_string()),
                ));
            }
            let step = match &turn.hart().outcome {
                StepOutcome::InstructionRetired(_) | StepOutcome::InstructionInProgress(_) => {
                    Ok(())
                }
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
                StepOutcome::SimulatorFailure(failure) => Err(format!(
                    "Execution error: {}",
                    format_failure(failure.clone())
                )),
            };

            let mut observe_ram = |cycles: u64| {
                if !turn.hart().control.retired {
                    return None;
                }
                self.machine.observe_tohost(&mut turn, tohost);
                // quantum F2: a non-zero RAM sample syncs before the shared
                // exit rule decodes it, exactly as the native Runner's
                // observer does. A flat Platform cannot select a quantum
                // (quantum D2), so this is the same no-op as a `Q` = 0 run.
                let _ = self.machine.sync_after_tohost(&mut turn);
                let observed = &turn.tohost().expect("requested signal fact").value;
                match observed {
                    Ok(value) => {
                        let tohost_value = *value;
                        // Track tohost value changes for debugging
                        if self.verbose && tohost_value != last_tohost_value {
                            eprintln!(
                            "[DEBUG] Cycle {}: PC=0x{:010x}, tohost changed from 0x{:016x} to 0x{:016x}",
                            cycles,
                            self.machine.state().pc,
                            last_tohost_value,
                            tohost_value
                        );
                            last_tohost_value = tohost_value;
                        }

                        // The shared exit rule decodes the value and clears the signal
                        // only after the code is retained.
                        let (exit_code, _clear_failure) =
                            RunControl::take_ram_exit(tohost_value, || {
                                self.machine.clear_signal(&turn, tohost, self.verbose)
                            });
                        if let Some(exit_code) = exit_code {
                            if self.verbose {
                                eprintln!("[DEBUG] Exit signal detected: code={}", exit_code);
                            }
                            return Some(exit_code);
                        } else if tohost_value != 0 && self.verbose {
                            // Non-zero but without exit command marker - possible memory corruption or other command
                            eprintln!("[WARN] tohost has non-command value: {:#x}", tohost_value);
                        }
                    }
                    Err(e) => {
                        // Only log errors periodically to avoid spam
                        if self.verbose && cycles.is_multiple_of(1000) {
                            eprintln!(
                                "[DEBUG] Cycle {}: PC=0x{:010x}, tohost read failed: {}",
                                cycles,
                                self.machine.state().pc,
                                e
                            );
                        }
                    }
                }
                None
            };
            // The flat configuration has only its selected RAM observer.
            decision = control.after_completed(step, &mut [&mut observe_ram]);
            drop(turn);
            match &decision {
                RunDecision::GuestExit(code) => {
                    return Ok(self.finish(control.cycles(), *code, false, None));
                }
                RunDecision::ExecutionError(error) => {
                    return Ok(self.finish(control.cycles(), 1, false, Some(error.clone())));
                }
                RunDecision::Continue | RunDecision::Timeout => {
                    if completed_debug {
                        if self.machine.debugger_attached() {
                            self.machine.publish_completed_turns(control.cycles());
                            continue;
                        }
                        return Ok(self.finish(
                            control.cycles(),
                            1,
                            false,
                            Some("DebugHalted".to_string()),
                        ));
                    }
                }
            }
        }

        // Timeout - final debug output
        if self.verbose {
            eprintln!(
                "[DEBUG] Timeout at cycle {}: PC=0x{:010x}, tohost=0x{:016x}",
                control.cycles(),
                self.machine.state().pc,
                last_tohost_value
            );
        }

        Ok(self.finish(control.cycles(), 1, true, Some(control.timeout_message())))
    }

    /// Build an execution result from already-observed state.
    ///
    /// The exit code is supplied by the caller because the guest's RAM signal
    /// may already have been cleared. This configuration reports an unreadable
    /// declared region; the exit, cycle count, final PC and any primary failure
    /// are preserved.
    fn finish(
        &self,
        cycles: u64,
        exit_code: u32,
        timed_out: bool,
        error: Option<String>,
    ) -> ExecutionResult {
        // quantum D10: the flat configuration never selects a quantum, so its
        // report is absent and its stdout stays byte-identical.
        let quantum = self.machine.quantum_facts(false).ok().flatten();
        let mut result = ResultInputs::new(
            exit_code,
            cycles,
            self.machine.state().pc,
            timed_out,
            error,
            self.image.signature_info(),
            ArtifactPolicy::Report,
        )
        .build(self.artifact_outcome());
        result.quantum = quantum;
        result
    }

    /// Read the image's declared signature region from the flat image.
    ///
    /// The region is addressed through the shared placement resolution, so bytes
    /// come from the offset corresponding to the guest metadata. Absent metadata
    /// yields [`ArtifactOutcome::Absent`], a zero-length region yields
    /// [`ArtifactOutcome::Empty`] without a mapping check, and a region that
    /// cannot be mapped or read yields [`ArtifactOutcome::Failed`] instead of
    /// silent absence.
    fn artifact_outcome(&self) -> ArtifactOutcome {
        machine_artifact(&self.machine)
    }

    /// Coordinated fresh Machine reset, unlike legacy core-only reset helpers.
    /// Waits for already-admitted host writers after stopping new admission;
    /// restores installed image bytes/zero fill, Hart state and selected signal
    /// configuration. Unknown completion refuses restoration. Old memory clones
    /// stay usable only on detached RAM. Ordinary admission resumes on success.
    pub fn fresh_reset(&mut self) -> Result<(), ExecutorError> {
        self.machine
            .fresh_reset()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        self.machine.set_verbose(self.verbose);
        self.memory = self.machine.memory().clone();
        self.machine.select_signal(self.tohost_offset()?);
        Ok(())
    }

    /// Get current core state
    pub fn state(&self) -> &CoreState {
        let _ = self.machine.admit();
        self.machine.state()
    }

    /// Reads any architectural or extension CSR with current-privilege checks.
    pub fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        let _ = self.machine.admit();
        self.machine.read_csr(addr)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access.
    pub fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        let _ = self.machine.admit();
        self.machine.read_csr_as_machine(addr)
    }

    /// Writes any architectural or extension CSR with current-privilege checks.
    pub fn write_csr(&mut self, addr: u16, value: u64) -> Result<(), crate::csr::CsrError> {
        self.machine.write_csr(addr, value)
    }

    /// Borrows all registered extensions' per-Hart states in registry index order.
    pub fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        let _ = self.machine.admit();
        self.machine.ext_states()
    }

    /// Borrows a registered extension's per-Hart state by index.
    pub fn ext_state(&self, index: usize) -> &dyn crate::ext::ExtensionState {
        let _ = self.machine.admit();
        self.machine.ext_state(index)
    }

    /// Borrow actual Hart state after fencing and draining admitted host writes.
    /// New host writes remain refused until the next facade access/run operation
    /// ends this exclusive edit phase. Introducing a different reservation token
    /// through this borrow is rejected before the next turn.
    ///
    /// # Panics
    /// Panics if drain cannot be established (notably unknown completion). This
    /// legacy borrowed-reference API cannot return a typed lifecycle refusal.
    pub fn state_mut(&mut self) -> &mut CoreState {
        self.machine.state_mut()
    }

    /// Get memory reference
    pub fn memory(&self) -> &Arc<Mutex<dyn MemoryInterface + Send + Sync>> {
        let _ = self.machine.admit();
        &self.memory
    }

    /// Read `size` bytes from a flat storage offset.
    ///
    /// `addr` is a backend storage offset, not an ELF/guest virtual address and
    /// not a translated physical address. An empty request returns an empty
    /// vector without accessing memory. A nonempty in-range request returns
    /// exactly the requested bytes in ascending address order. A nonempty range
    /// that is out of range or overflows the address space returns
    /// [`ExecutorError`] and does not wrap, retry without progress, fabricate
    /// bytes, or return a partial vector as success. Inspection does not execute
    /// guest instructions or modify PC, registers, or RAM.
    pub fn read_mem(&self, addr: u64, size: usize) -> Result<Vec<u8>, ExecutorError> {
        if size == 0 {
            return Ok(Vec::new());
        }

        if addr.checked_add((size - 1) as u64).is_none() {
            return Err(ExecutorError::ExecutionError(format!(
                "Memory read error: address 0x{addr:016x} size {size} overflows the address space"
            )));
        }

        let _ = self.machine.admit(); // finish a prior exclusive state-edit phase
        let mut data = Vec::with_capacity(size);
        let guard = self.memory.lock().unwrap();
        for offset in 0..size {
            let current_addr = addr + offset as u64;
            match guard.read_byte(current_addr) {
                Ok(byte) => data.push(byte),
                Err(e) => {
                    return Err(ExecutorError::ExecutionError(format!(
                        "Memory read error at 0x{current_addr:016x}: {e}"
                    )));
                }
            }
        }

        Ok(data)
    }

    /// Write to memory
    pub fn write_mem(&self, addr: u64, data: &[u8]) -> Result<(), ExecutorError> {
        if !data.is_empty() && addr.checked_add((data.len() - 1) as u64).is_none() {
            return Err(ExecutorError::ExecutionError(format!(
                "Memory write error: address 0x{addr:016x} size {} overflows the address space",
                data.len()
            )));
        }
        self.machine
            .admit()
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))?;
        let mut guard = self.memory.lock().unwrap();
        for (i, &byte) in data.iter().enumerate() {
            let current_addr = addr.checked_add(i as u64).ok_or_else(|| {
                ExecutorError::ExecutionError(format!(
                    "Memory write error: address 0x{addr:016x} offset {i} overflows the address space"
                ))
            })?;
            guard
                .write_byte(current_addr, byte)
                .map_err(|e| ExecutorError::ExecutionError(format!("Memory write error: {}", e)))?;
        }
        Ok(())
    }
}
