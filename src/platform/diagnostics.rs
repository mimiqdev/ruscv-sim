//! Opt-in structured MMIO trace and unmapped/fault warning diagnostics.
//!
//! Intercepted strictly off the native RAM fast path (ADR-0006 §6.3).

use crate::core::PrivilegeMode;
use crate::physical::{AtomicAccessKind, PhysicalTargetRejectionReason};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;

/// Access category captured in an [`MmioTraceRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmioTraceAccess {
    Fetch,
    Read,
    Write,
    Atomic(AtomicAccessKind),
}

impl std::fmt::Display for MmioTraceAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch => f.write_str("Fetch"),
            Self::Read => f.write_str("Read"),
            Self::Write => f.write_str("Write"),
            Self::Atomic(kind) => write!(f, "Atomic({kind:?})"),
        }
    }
}

/// Result status captured in an [`MmioTraceRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmioTraceResult {
    Ok,
    Fault(PhysicalTargetRejectionReason),
    BackendError,
    ProtocolError,
    UnknownCompletion,
}

impl std::fmt::Display for MmioTraceResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => f.write_str("Ok"),
            Self::Fault(reason) => write!(f, "Fault({reason:?})"),
            Self::BackendError => f.write_str("BackendError"),
            Self::ProtocolError => f.write_str("ProtocolError"),
            Self::UnknownCompletion => f.write_str("UnknownCompletion"),
        }
    }
}

/// Optional filter limiting which MMIO transactions reach an [`MmioTraceSink`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MmioTraceFilter {
    #[default]
    All,
    Device(String),
    Range {
        start: u64,
        end: u64,
    },
}

impl MmioTraceFilter {
    /// Parses `all`, `<device-name>`, or `<start>..<end>` (decimal or `0x` hex).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::All);
        }
        if let Some((start_s, end_s)) = trimmed.split_once("..") {
            let start = parse_u64(start_s.trim())
                .map_err(|e| format!("invalid trace filter range start '{start_s}': {e}"))?;
            let end = parse_u64(end_s.trim())
                .map_err(|e| format!("invalid trace filter range end '{end_s}': {e}"))?;
            if end <= start {
                return Err(format!(
                    "invalid trace filter range '{trimmed}': end must exceed start"
                ));
            }
            return Ok(Self::Range { start, end });
        }
        Ok(Self::Device(trimmed.to_string()))
    }

    /// Returns `true` when an access to `(device, paddr, width)` matches this filter.
    pub fn matches(&self, device: &str, paddr: u64, width: u8) -> bool {
        match self {
            Self::All => true,
            Self::Device(name) => device.eq_ignore_ascii_case(name),
            Self::Range { start, end } => {
                let access_end = paddr.saturating_add(u64::from(width));
                paddr < *end && access_end > *start
            }
        }
    }
}

fn parse_u64(s: &str) -> Result<u64, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| e.to_string())
    } else {
        s.parse::<u64>().map_err(|e| e.to_string())
    }
}

/// Deterministic structured record emitted for every non-RAM physical access
/// when MMIO tracing is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmioTraceRecord {
    pub seq: u64,
    pub virtual_time: u64,
    pub mtime: u64,
    pub hart_id: Option<u32>,
    pub initiating_pc: Option<u64>,
    pub privilege: Option<PrivilegeMode>,
    pub device: &'static str,
    pub paddr: u64,
    pub offset: u64,
    pub access: MmioTraceAccess,
    pub width: u8,
    pub value: u64,
    pub old_value: Option<u64>,
    pub result: MmioTraceResult,
}

impl MmioTraceRecord {
    /// Serializes this record as one compact JSON line (JSONL).
    pub fn to_json_line(&self) -> String {
        let obj = serde_json::json!({
            "seq": self.seq,
            "virtual_time": self.virtual_time,
            "mtime": self.mtime,
            "hart_id": self.hart_id,
            "pc": self.initiating_pc.map(|pc| format!("{pc:#018x}")),
            "privilege": self.privilege.map(|p| format!("{p:?}")),
            "device": self.device,
            "paddr": format!("{:#018x}", self.paddr),
            "offset": format!("{:#x}", self.offset),
            "access": self.access.to_string(),
            "width": self.width,
            "value": format!("{:#x}", self.value),
            "old_value": self.old_value.map(|v| format!("{v:#x}")),
            "status": self.result.to_string(),
        });
        obj.to_string()
    }
}

/// Destination sink for opt-in structured MMIO trace records.
pub trait MmioTraceSink: Send + Sync {
    /// Optional filter; defaults to [`MmioTraceFilter::All`].
    fn filter(&self) -> &MmioTraceFilter {
        &MmioTraceFilter::All
    }

    /// Receives one completed or rejected non-RAM physical access record.
    fn record(&self, record: &MmioTraceRecord);
}

struct FileMmioTraceState {
    writer: BufWriter<File>,
    first_error: Option<std::io::Error>,
}

/// JSONL file-backed [`MmioTraceSink`] used by `--trace-mmio <FILE>`.
pub struct FileMmioTraceSink {
    state: Mutex<FileMmioTraceState>,
    filter: MmioTraceFilter,
}

impl FileMmioTraceSink {
    /// Opens/truncates `path` for writing structured JSONL MMIO trace records.
    pub fn create(path: &Path, filter: MmioTraceFilter) -> Result<Self, std::io::Error> {
        let file = File::create(path)?;
        Ok(Self::from_file(file, filter))
    }

    /// Wraps an already-opened (and caller-verified) output file as a JSONL
    /// MMIO trace sink.
    pub fn from_file(file: File, filter: MmioTraceFilter) -> Self {
        Self {
            state: Mutex::new(FileMmioTraceState {
                writer: BufWriter::new(file),
                first_error: None,
            }),
            filter,
        }
    }

    /// Flushes buffered trace lines to the underlying file and returns any
    /// retained write/flush error encountered earlier.
    pub fn flush(&self) -> Result<(), std::io::Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| std::io::Error::other("MMIO trace sink lock poisoned"))?;
        if let Some(err) = state.first_error.take() {
            return Err(err);
        }
        state.writer.flush()
    }

    /// Flushes the trace writer and returns the first write/flush error seen.
    pub fn finish(&self) -> Result<(), std::io::Error> {
        self.flush()
    }

    /// Takes the first retained write/flush error formatted as a string.
    pub fn take_error(&self) -> Option<String> {
        let mut state = self.state.lock().ok()?;
        state.first_error.take().map(|err| err.to_string())
    }
}

impl MmioTraceSink for FileMmioTraceSink {
    fn filter(&self) -> &MmioTraceFilter {
        &self.filter
    }

    fn record(&self, record: &MmioTraceRecord) {
        if let Ok(mut state) = self.state.lock() {
            if state.first_error.is_some() {
                return;
            }
            if let Err(err) = writeln!(state.writer, "{}", record.to_json_line()) {
                state.first_error = Some(err);
                return;
            }
            if let Err(err) = state.writer.flush() {
                state.first_error = Some(err);
            }
        }
    }
}

/// Structured warning emitted on unmapped or faulted MMIO accesses when
/// `--warn-mmio` is enabled (ADR-0006 §6.3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmioWarning {
    pub hart_id: Option<u32>,
    pub pc: Option<u64>,
    pub privilege: Option<PrivilegeMode>,
    pub access: MmioTraceAccess,
    pub paddr: u64,
    pub width: u8,
    pub reason: PhysicalTargetRejectionReason,
    pub nearest: Option<(&'static str, u64, u64)>,
}

impl MmioWarning {
    /// Formats this warning as one deterministic stderr diagnostic line.
    pub fn format_line(&self) -> String {
        let hart = match self.hart_id {
            Some(id) => id.to_string(),
            None => "none".to_string(),
        };
        let pc = match self.pc {
            Some(addr) => format!("{addr:#018x}"),
            None => "none".to_string(),
        };
        let priv_s = match self.privilege {
            Some(mode) => format!("{mode:?}"),
            None => "none".to_string(),
        };
        let nearest = match self.nearest {
            Some((name, base, size)) => format!("{name}@{base:#x}+{size:#x}"),
            None => "none".to_string(),
        };
        format!(
            "[WARN][mmio] hart={hart} pc={pc} priv={priv_s} access={} paddr={:#018x} width={} reason={:?} nearest={nearest}",
            self.access, self.paddr, self.width, self.reason
        )
    }
}

/// Diagnostic provenance context supplied by `Machine` when tracing or
/// warning diagnostics are enabled.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DiagnosticContext {
    pub(crate) pc: Option<u64>,
    pub(crate) privilege: Option<PrivilegeMode>,
}

/// Decodes a little-endian slice of length `<= 8` into a `u64`.
pub(crate) fn payload_to_u64(bytes: &[u8]) -> u64 {
    let mut raw = [0u8; 8];
    let n = bytes.len().min(8);
    raw[..n].copy_from_slice(&bytes[..n]);
    u64::from_le_bytes(raw)
}
