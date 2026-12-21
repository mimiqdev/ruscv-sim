//! Run results and the executor error type.

use crate::elf::{ElfError, SignatureInfo};
use crate::machine::CheckpointSummary;
use thiserror::Error;

/// Execution result
#[derive(Debug, Clone, Default)]
pub struct ExecutionResult {
    /// Guest exit code when available (retained even on a reporting error),
    /// otherwise the run's failure code. A zero code alone does not establish
    /// success; callers must also inspect `error` and `timed_out`.
    pub exit_code: u32,
    /// Number of completed Hart turns, including retired instructions and trap
    /// entries. A started turn that ends in `SimulatorFailure` is not included.
    pub cycles: u64,
    /// Final program counter
    pub final_pc: u64,
    /// Whether execution timed out
    pub timed_out: bool,
    /// Whether an error occurred
    pub error: Option<String>,
    /// Signature section address (if available)
    pub signature_addr: Option<u64>,
    /// Signature data (if available)
    pub signature_data: Option<Vec<u8>>,
    /// The run's quantum facts (quantum D10); `None` when the quantum is off,
    /// whose stdout stays byte-identical.
    pub quantum: Option<crate::machine::QuantumFacts>,
}

/// Checkpoint/restore run facts returned by the checkpoint entry points.
///
/// The ordinary run entry points return only [`ExecutionResult`], so runs
/// without checkpoint flags keep their existing report byte-for-byte.
#[derive(Debug, Clone, Default)]
pub struct CheckpointRunOutcome {
    /// Summary when this run wrote a checkpoint.
    pub checkpoint: Option<CheckpointSummary>,
    /// Canonical checkpoint container bytes when a checkpoint was written.
    pub checkpoint_bytes: Option<Vec<u8>>,
    /// Restored starting virtual time, when this run resumed a checkpoint.
    pub restored_start_virtual_time: Option<u64>,
    /// Restored starting per-hart completed turn counters.
    pub restored_start_completed_turns: Option<Vec<u64>>,
    /// Restored starting per-hart `V = 1` states.
    pub restored_start_virtualized: Option<Vec<bool>>,
    /// Final scheduling virtual time at the run's ending boundary.
    pub final_virtual_time: u64,
    /// Final per-hart completed turn counters at the run's ending boundary.
    pub final_completed_turns: Vec<u64>,
    /// Final per-hart `V = 1` states at the run's ending boundary.
    pub final_virtualized: Vec<bool>,
}

/// What a configuration's attempt to read its declared signature region produced.
///
/// The two entry points read the region differently — the native bus through
/// [`dump_signature`], the flat library through its bounded inspection helper —
/// but they describe the outcome the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArtifactOutcome {
    /// The image declares no signature region.
    Absent,
    /// The declared region was read.
    Read(Vec<u8>),
    /// The declared region is empty, which needs no bytes.
    Empty,
    /// The declared region could not be read; the message is diagnostic.
    Failed(String),
}

/// How a configuration reports a declared region it could not read.
///
/// The policy is an explicit input to the shared result construction rather than
/// a property of the read, because the two entry points document different
/// behavior: the CLI suppresses signature read errors, and the flat library
/// reports them through the result's error surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArtifactPolicy {
    /// Add the failure to the result's error surface.
    Report,
    /// Keep the documented CLI behavior of silent absence.
    Suppress,
}

/// The observed facts one run produced, in either entry point.
///
/// The exit code is supplied by the caller because a guest's RAM signal may
/// already have been cleared: nothing here reads memory, so no path can re-read
/// a signal it already consumed.
#[derive(Debug, Clone)]
pub(super) struct ResultInputs<'a> {
    /// The guest's exit code, or the configuration's failure code.
    exit_code: u32,
    /// Completed Hart turns.
    cycles: u64,
    /// Final program counter describing the boundary of the run.
    final_pc: u64,
    /// Whether the budget was exhausted rather than the guest exiting.
    timed_out: bool,
    /// The primary failure, if the run ended in one.
    error: Option<String>,
    /// The image's declared signature metadata, if any.
    signature: Option<&'a SignatureInfo>,
    /// How an unreadable declared region is reported.
    artifact_policy: ArtifactPolicy,
}

impl<'a> ResultInputs<'a> {
    pub(super) fn new(
        exit_code: u32,
        cycles: u64,
        final_pc: u64,
        timed_out: bool,
        error: Option<String>,
        signature: Option<&'a SignatureInfo>,
        artifact_policy: ArtifactPolicy,
    ) -> Self {
        Self {
            exit_code,
            cycles,
            final_pc,
            timed_out,
            error,
            signature,
            artifact_policy,
        }
    }

    /// Build the public result from the observed facts and artifact outcome.
    ///
    /// A primary failure is preserved; an artifact failure is appended when the
    /// policy reports it, so the exit, cycle count, final PC and the primary
    /// failure all survive artifact reporting.
    pub(super) fn build(self, artifact: ArtifactOutcome) -> ExecutionResult {
        let (signature_data, artifact_error) = match artifact {
            ArtifactOutcome::Absent => (None, None),
            ArtifactOutcome::Read(bytes) => (Some(bytes), None),
            ArtifactOutcome::Empty => (Some(Vec::new()), None),
            ArtifactOutcome::Failed(message) => match self.artifact_policy {
                ArtifactPolicy::Report => (None, Some(message)),
                ArtifactPolicy::Suppress => (None, None),
            },
        };

        let error = match (self.error, artifact_error) {
            (primary, None) => primary,
            (None, Some(artifact)) => Some(artifact),
            (Some(primary), Some(artifact)) => Some(format!("{primary}; {artifact}")),
        };

        ExecutionResult {
            exit_code: self.exit_code,
            cycles: self.cycles,
            final_pc: self.final_pc,
            timed_out: self.timed_out,
            error,
            signature_addr: self.signature.map(|info| info.vaddr),
            signature_data,
            quantum: None,
        }
    }
}

/// Executor errors
#[derive(Error, Debug)]
pub enum ExecutorError {
    #[error("ELF loading failed: {0}")]
    ElfLoadError(#[from] ElfError),
    #[error("Memory allocation failed")]
    MemoryAllocationFailed,
    #[error("Execution timeout after {0} cycles")]
    Timeout(u64),
    #[error("Execution error: {0}")]
    ExecutionError(String),
    #[error("Invalid tohost address")]
    InvalidTohostAddress,
    #[error("Core execution error: {0}")]
    CoreError(#[from] anyhow::Error),
}
