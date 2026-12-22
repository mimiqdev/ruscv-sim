//! Deterministic native-only input record & replay (ADR-0006 §6.3.3).
//!
//! Captures boundary-admitted asynchronous host inputs (`UartRx`,
//! `ExternalIrqLevel`, `FromhostWrite`) stamped with `(virtual_time,
//! source_id, admission_seq, payload)` together with a complete effective boot
//! and machine configuration header bound by SHA-256 digests.

use super::{MachineConfig, MachineError, SecondaryHartResetPolicy, VirtioBlkBackend};
use crate::elf::LoadImage;
use crate::ext::ExtensionRegistry;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

/// Current deterministic replay stream format version.
pub const REPLAY_FORMAT_VERSION: u32 = 1;

/// Canonical source ID for `UartRx` inputs.
pub const REPLAY_SOURCE_UART_RX: u32 = 1;
/// Canonical source ID for `ExternalIrqLevel` inputs.
pub const REPLAY_SOURCE_EXTERNAL_IRQ: u32 = 2;
/// Canonical source ID for `FromhostWrite` inputs.
pub const REPLAY_SOURCE_FROMHOST: u32 = 3;

/// Architectural `ReplayPayload` variants (ADR-0006 §6.3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ReplayPayload {
    UartRx(u8),
    ExternalIrqLevel { source: u32, high: bool },
    FromhostWrite(u64),
}

impl ReplayPayload {
    pub const fn source_id(&self) -> u32 {
        match self {
            Self::UartRx(_) => REPLAY_SOURCE_UART_RX,
            Self::ExternalIrqLevel { .. } => REPLAY_SOURCE_EXTERNAL_IRQ,
            Self::FromhostWrite(_) => REPLAY_SOURCE_FROMHOST,
        }
    }
}

/// One stamped boundary-admitted input event ordered canonically by
/// `(virtual_time, source_id, admission_seq)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayEvent {
    pub virtual_time: u64,
    pub source_id: u32,
    pub admission_seq: u64,
    pub payload: ReplayPayload,
}

impl ReplayEvent {
    #[inline]
    pub const fn order_key(&self) -> (u64, u32, u64) {
        (self.virtual_time, self.source_id, self.admission_seq)
    }
}

const REQUIRED_HEADER_KEYS: &[&str] = &[
    "format_version",
    "board_id",
    "isa_profile_and_caps",
    "num_harts",
    "smp_slice_turns",
    "max_consecutive_idle_jumps",
    "secondary_hart_reset_policy",
    "tick_period_fs",
    "ram_base",
    "ram_size",
    "entry_pc",
    "boot_regs_a0_a1",
    "boot_a2",
    "tohost_fromhost_addrs",
    "image_and_blob_manifest_sha256",
    "board_rom_flash_straps_sha256",
    "virtio_blk_initial_sha256",
];

/// Optional AIA selection recorded in the replay header, omitted when off
/// (ADR-0008 §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayAiaRecord {
    pub mode: String,
    pub geilen: u8,
}

/// Complete effective boot and machine configuration header bound by
/// `--record-inputs` / `--replay-inputs` (ADR-0006 §6.3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayHeader {
    pub format_version: u32,
    pub board_id: String,
    pub isa_profile_and_caps: String,
    pub num_harts: u32,
    pub smp_slice_turns: u64,
    pub max_consecutive_idle_jumps: u64,
    pub secondary_hart_reset_policy: String,
    pub tick_period_fs: u64,
    pub ram_base: u64,
    pub ram_size: u64,
    pub entry_pc: u64,
    pub boot_regs_a0_a1: Option<[u64; 2]>,
    pub boot_a2: Option<u64>,
    pub tohost_fromhost_addrs: [Option<u64>; 2],
    pub image_and_blob_manifest_sha256: String,
    pub board_rom_flash_straps_sha256: String,
    pub virtio_blk_initial_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aia: Option<ReplayAiaRecord>,
}

impl ReplayHeader {
    /// Validates every field against `expected` and fails closed on any mismatch.
    pub fn validate_against(&self, expected: &Self) -> Result<(), MachineError> {
        macro_rules! check_field {
            ($field:ident) => {
                if self.$field != expected.$field {
                    return Err(MachineError::Replay(format!(
                        "replay header mismatch on '{}': recorded={:?}, actual={:?}",
                        stringify!($field),
                        self.$field,
                        expected.$field
                    )));
                }
            };
        }
        check_field!(format_version);
        check_field!(board_id);
        check_field!(isa_profile_and_caps);
        check_field!(num_harts);
        check_field!(smp_slice_turns);
        check_field!(max_consecutive_idle_jumps);
        check_field!(secondary_hart_reset_policy);
        check_field!(tick_period_fs);
        check_field!(ram_base);
        check_field!(ram_size);
        check_field!(entry_pc);
        check_field!(boot_regs_a0_a1);
        check_field!(boot_a2);
        check_field!(tohost_fromhost_addrs);
        check_field!(image_and_blob_manifest_sha256);
        check_field!(board_rom_flash_straps_sha256);
        check_field!(virtio_blk_initial_sha256);
        check_field!(aia);
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ReplayLine {
    Header { header: Box<ReplayHeader> },
    Event { event: ReplayEvent },
}

/// Resolves a path without creating any directories, collapsing `<nonexistent>/..`
/// lexically while following existing and dangling symlinks (bounded against
/// symlink loops), then canonicalizing the longest existing prefix and
/// re-attaching any missing tail.
fn resolve_alias_path(path: &Path) -> Option<PathBuf> {
    resolve_alias_path_inner(path, 0)
}

fn resolve_alias_path_inner(path: &Path, depth: u8) -> Option<PathBuf> {
    if depth > 40 {
        return None;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };

    let mut cur = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => {
                cur.push(name);
                if let Ok(meta) = cur.symlink_metadata() {
                    if meta.file_type().is_symlink() {
                        if let Ok(target) = std::fs::read_link(&cur) {
                            let next = if target.is_absolute() {
                                target
                            } else {
                                cur.parent().unwrap_or_else(|| Path::new("/")).join(target)
                            };
                            cur = resolve_alias_path_inner(&next, depth + 1)?;
                        }
                    }
                }
            }
            Component::ParentDir => {
                if cur.symlink_metadata().is_ok() {
                    let mut with_parent = cur.clone();
                    with_parent.push(Component::ParentDir.as_os_str());
                    cur = std::fs::canonicalize(&with_parent).ok()?;
                } else {
                    cur.pop();
                }
            }
        }
    }

    if let Ok(canon) = std::fs::canonicalize(&cur) {
        return Some(canon);
    }

    let mut tail = Vec::new();
    let mut prefix = cur;
    loop {
        if let Ok(canon) = std::fs::canonicalize(&prefix) {
            let mut resolved = canon;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return Some(resolved);
        }
        let name = prefix.file_name()?;
        tail.push(name.to_os_string());
        if !prefix.pop() {
            return None;
        }
    }
}

fn check_output_identity_no_alias(
    flag_name: &str,
    output_path: &Path,
    #[cfg_attr(not(unix), allow(unused_variables))] output_id: Option<(u64, u64)>,
    input_paths: &[&Path],
) -> Result<(), MachineError> {
    let output_canon = std::fs::canonicalize(output_path).ok();
    let output_resolved = resolve_alias_path(output_path);

    for &input_path in input_paths {
        let same_raw = output_path == input_path;
        let same_canon = match (&output_canon, std::fs::canonicalize(input_path).ok()) {
            (Some(a), Some(b)) => a == &b,
            _ => false,
        };
        let input_resolved = resolve_alias_path(input_path);
        let same_resolved = match (&output_resolved, &input_resolved) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        #[cfg(unix)]
        let same_inode = {
            use std::os::unix::fs::MetadataExt;
            let input_id = std::fs::metadata(input_path)
                .ok()
                .or_else(|| {
                    input_resolved
                        .as_deref()
                        .and_then(|p| std::fs::metadata(p).ok())
                })
                .map(|m| (m.dev(), m.ino()));
            match (output_id, input_id) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
        };
        #[cfg(not(unix))]
        let same_inode = false;

        if same_raw || same_canon || same_resolved || same_inode {
            return Err(MachineError::Replay(format!(
                "{flag_name} destination '{}' aliases input artifact '{}' — refusing to truncate",
                output_path.display(),
                input_path.display()
            )));
        }
    }
    Ok(())
}

/// Checks fail-closed that `output_path` for `flag_name` does not alias any
/// attached input artifact path (exact match, canonical path match,
/// nonexistent-intermediate `absent/../input` match, or Unix `(st_dev, st_ino)`
/// match catching symlinks and hard links) BEFORE creating directories or
/// opening/truncating the file.
pub fn check_output_path_no_alias(
    flag_name: &str,
    output_path: &Path,
    input_paths: &[&Path],
) -> Result<(), MachineError> {
    #[cfg(unix)]
    let output_id = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(output_path)
            .ok()
            .or_else(|| resolve_alias_path(output_path).and_then(|p| std::fs::metadata(p).ok()))
            .map(|m| (m.dev(), m.ino()))
    };
    #[cfg(not(unix))]
    let output_id = None;
    check_output_identity_no_alias(flag_name, output_path, output_id, input_paths)
}

/// Checks fail-closed that `--record-inputs` destination `record_path` does
/// not alias any attached input artifact path.
pub fn check_record_path_no_alias(
    record_path: &Path,
    input_paths: &[&Path],
) -> Result<(), MachineError> {
    check_output_path_no_alias("--record-inputs", record_path, input_paths)
}

/// Verifies an already-opened (non-truncated) output destination handle against
/// every forbidden input path by file descriptor inode (Unix), canonical path,
/// and resolved alias path BEFORE calling `set_len(0)`.
fn verify_opened_output_file_no_alias(
    flag_name: &str,
    file: &File,
    output_path: &Path,
    input_paths: &[&Path],
) -> Result<(), MachineError> {
    #[cfg(unix)]
    let output_id = {
        use std::os::unix::fs::MetadataExt;
        file.metadata().ok().map(|m| (m.dev(), m.ino()))
    };
    #[cfg(not(unix))]
    let output_id = {
        let _ = file;
        None
    };
    check_output_identity_no_alias(flag_name, output_path, output_id, input_paths)
}

/// Safely opens and truncates an output file for `flag_name` only after
/// verifying both before opening (no directory creation on alias) and on the
/// opened descriptor before `set_len(0)` that it does not alias any input.
pub fn open_output_file_no_alias(
    flag_name: &str,
    path: &Path,
    input_paths: &[&Path],
) -> Result<File, MachineError> {
    check_output_path_no_alias(flag_name, path, input_paths)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            MachineError::Replay(format!(
                "failed to create {flag_name} parent dir '{}': {e}",
                parent.display()
            ))
        })?;
    }
    // Open WITHOUT `.truncate(true)` so an aliased input can never be
    // truncated before its opened file identity is verified.
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| {
            MachineError::Replay(format!(
                "failed to create {flag_name} file '{}': {e}",
                path.display()
            ))
        })?;
    verify_opened_output_file_no_alias(flag_name, &file, path, input_paths)?;
    file.set_len(0).map_err(|e| {
        MachineError::Replay(format!(
            "failed to truncate {flag_name} file '{}': {e}",
            path.display()
        ))
    })?;
    Ok(file)
}

/// Active recorder writing header + flushed JSONL events.
pub(super) struct ReplayRecorder {
    writer: BufWriter<File>,
    next_seq: u64,
}

impl ReplayRecorder {
    pub(super) fn create(
        path: &Path,
        header: &ReplayHeader,
        input_paths: &[&Path],
    ) -> Result<Self, MachineError> {
        let file = open_output_file_no_alias("--record-inputs", path, input_paths)?;
        let mut writer = BufWriter::new(file);
        let line = ReplayLine::Header {
            header: Box::new(header.clone()),
        };
        serde_json::to_writer(&mut writer, &line)
            .map_err(|e| MachineError::Replay(format!("failed to serialize replay header: {e}")))?;
        writer.write_all(b"\n").map_err(|e| {
            MachineError::Replay(format!("failed to write replay header newline: {e}"))
        })?;
        writer
            .flush()
            .map_err(|e| MachineError::Replay(format!("failed to flush replay header: {e}")))?;
        Ok(Self {
            writer,
            next_seq: 0,
        })
    }

    pub(super) fn record(
        &mut self,
        virtual_time: u64,
        payload: ReplayPayload,
    ) -> Result<(), MachineError> {
        let admission_seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or_else(|| MachineError::Replay("replay admission_seq overflowed u64".into()))?;
        let event = ReplayEvent {
            virtual_time,
            source_id: payload.source_id(),
            admission_seq,
            payload,
        };
        let line = ReplayLine::Event { event };
        serde_json::to_writer(&mut self.writer, &line)
            .map_err(|e| MachineError::Replay(format!("failed to serialize replay event: {e}")))?;
        self.writer.write_all(b"\n").map_err(|e| {
            MachineError::Replay(format!("failed to write replay event newline: {e}"))
        })?;
        self.writer
            .flush()
            .map_err(|e| MachineError::Replay(format!("failed to flush replay event: {e}")))?;
        Ok(())
    }
}

struct NoDupJsonValue(serde_json::Value);

impl<'de> serde::Deserialize<'de> for NoDupJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValueVisitor;
        impl<'de> serde::de::Visitor<'de> for ValueVisitor {
            type Value = serde_json::Value;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a valid JSON value with unique object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Bool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(v.into()))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(v.into()))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(v)
                    .map(serde_json::Value::Number)
                    .ok_or_else(|| serde::de::Error::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(v))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(elem) = seq.next_element::<NoDupJsonValue>()? {
                    out.push(elem.0);
                }
                Ok(serde_json::Value::Array(out))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate JSON key: {key}"
                        )));
                    }
                    let val = map.next_value::<NoDupJsonValue>()?;
                    out.insert(key, val.0);
                }
                Ok(serde_json::Value::Object(out))
            }
        }

        deserializer.deserialize_any(ValueVisitor).map(Self)
    }
}

fn parse_json_no_duplicate_keys(input: &str) -> Result<serde_json::Value, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(input);
    let val = <NoDupJsonValue as serde::Deserialize>::deserialize(&mut de)?.0;
    de.end()?;
    Ok(val)
}

/// Active player serving validated replay events in canonical
/// `(virtual_time, source_id, admission_seq)` order.
pub(super) struct ReplayPlayer {
    events: Vec<ReplayEvent>,
    cursor: usize,
}

impl ReplayPlayer {
    pub(super) fn load_and_validate(
        path: &Path,
        expected: &ReplayHeader,
    ) -> Result<Self, MachineError> {
        let file = File::open(path).map_err(|e| {
            MachineError::Replay(format!(
                "failed to open replay file '{}': {e}",
                path.display()
            ))
        })?;
        let reader = BufReader::new(file);
        let mut header: Option<ReplayHeader> = None;
        let mut events = Vec::new();
        for (line_no, raw_line) in reader.lines().enumerate() {
            let line = raw_line.map_err(|e| {
                MachineError::Replay(format!(
                    "failed to read replay file '{}' line {}: {e}",
                    path.display(),
                    line_no + 1
                ))
            })?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let raw_val = parse_json_no_duplicate_keys(trimmed).map_err(|e| {
                MachineError::Replay(format!(
                    "malformed replay record in '{}' line {}: {e}",
                    path.display(),
                    line_no + 1
                ))
            })?;
            if raw_val.get("kind").and_then(|k| k.as_str()) == Some("header") {
                let header_obj = raw_val
                    .get("header")
                    .and_then(|h| h.as_object())
                    .ok_or_else(|| {
                        MachineError::Replay(format!(
                            "malformed replay header object in '{}' line {}",
                            path.display(),
                            line_no + 1
                        ))
                    })?;
                for &key in REQUIRED_HEADER_KEYS {
                    if !header_obj.contains_key(key) {
                        return Err(MachineError::Replay(format!(
                            "replay header missing required key '{}' in '{}' line {}",
                            key,
                            path.display(),
                            line_no + 1
                        )));
                    }
                }
            }
            let parsed: ReplayLine = serde_json::from_value(raw_val).map_err(|e| {
                MachineError::Replay(format!(
                    "malformed replay record in '{}' line {}: {e}",
                    path.display(),
                    line_no + 1
                ))
            })?;
            match parsed {
                ReplayLine::Header { header: h } => {
                    if header.is_some() {
                        return Err(MachineError::Replay(format!(
                            "duplicate header in replay file '{}' line {}",
                            path.display(),
                            line_no + 1
                        )));
                    }
                    header = Some(*h);
                }
                ReplayLine::Event { event } => {
                    if header.is_none() {
                        return Err(MachineError::Replay(format!(
                            "replay event appeared before header in '{}' line {}",
                            path.display(),
                            line_no + 1
                        )));
                    }
                    if event.source_id != event.payload.source_id() {
                        return Err(MachineError::Replay(format!(
                            "replay event source_id mismatch in '{}' line {}: source_id={}, expected={}",
                            path.display(),
                            line_no + 1,
                            event.source_id,
                            event.payload.source_id()
                        )));
                    }
                    events.push(event);
                }
            }
        }
        let header = header.ok_or_else(|| {
            MachineError::Replay(format!(
                "replay file '{}' is missing header",
                path.display()
            ))
        })?;
        header.validate_against(expected)?;
        // Validate admission sequence uniqueness, contiguity (`0..events.len()`),
        // and monotonic `virtual_time` with respect to `admission_seq`
        // independently of the serialized line order in the file.
        events.sort_by_key(|ev| ev.admission_seq);
        let mut prev_vtime: Option<u64> = None;
        for (expected_seq, ev) in events.iter().enumerate() {
            let expected_seq = expected_seq as u64;
            if ev.admission_seq != expected_seq {
                return Err(MachineError::Replay(format!(
                    "replay admission_seq must be unique and contiguous 0..{}; found {} at index {} in '{}'",
                    events.len(),
                    ev.admission_seq,
                    expected_seq,
                    path.display()
                )));
            }
            if let Some(prev) = prev_vtime {
                if ev.virtual_time < prev {
                    return Err(MachineError::Replay(format!(
                        "replay virtual_time regressed from {} to {} at admission_seq {} in '{}'",
                        prev,
                        ev.virtual_time,
                        ev.admission_seq,
                        path.display()
                    )));
                }
            }
            prev_vtime = Some(ev.virtual_time);
        }
        // Sort canonically by `(virtual_time, source_id, admission_seq)` for replay.
        events.sort_by_key(ReplayEvent::order_key);
        Ok(Self { events, cursor: 0 })
    }

    #[inline]
    pub(super) fn next_event_tick(&self) -> Option<u64> {
        self.events.get(self.cursor).map(|ev| ev.virtual_time)
    }

    #[inline]
    pub(super) fn has_due_event(&self, now_tick: u64) -> bool {
        self.events
            .get(self.cursor)
            .is_some_and(|ev| ev.virtual_time <= now_tick)
    }

    pub(super) fn drain_due(&mut self, now_tick: u64) -> Vec<ReplayEvent> {
        let mut due = Vec::new();
        while let Some(ev) = self.events.get(self.cursor) {
            if ev.virtual_time <= now_tick {
                due.push(ev.clone());
                self.cursor += 1;
            } else {
                break;
            }
        }
        due
    }
}

/// Computes the canonical image-and-boot-blob manifest SHA-256 shared with
/// checkpoint metadata (ADR-0006 §6.3.3, ADR-0007 §6.2).
pub(super) fn image_and_blob_manifest_digest(
    config: &MachineConfig,
    image: &LoadImage,
) -> [u8; 32] {
    let mut manifest = Sha256::new();
    manifest.update(&(image.segments().len() as u64).to_le_bytes());
    for seg in image.segments() {
        let len = (seg.file_bytes.len() + seg.zero_fill) as u64;
        let read_only = u8::from(!seg.flags.write());
        let mut seg_hasher = Sha256::new();
        seg_hasher.update(&seg.file_bytes);
        if seg.zero_fill > 0 {
            let zeros = [0u8; 4096];
            let mut rem = seg.zero_fill;
            while rem > 0 {
                let n = rem.min(zeros.len());
                seg_hasher.update(&zeros[..n]);
                rem -= n;
            }
        }
        let seg_digest = seg_hasher.finalize();
        manifest.update(&seg.guest_address.to_le_bytes());
        manifest.update(&len.to_le_bytes());
        manifest.update(&[read_only]);
        manifest.update(&seg_digest);
    }
    manifest.update(&(config.boot_blobs.len() as u64).to_le_bytes());
    for blob in &config.boot_blobs {
        let blob_digest = Sha256::digest(&blob.bytes);
        manifest.update(&blob.paddr.to_le_bytes());
        manifest.update(&(blob.bytes.len() as u64).to_le_bytes());
        manifest.update(&[0u8]);
        manifest.update(&blob_digest);
    }
    manifest.finalize()
}

/// Computes the canonical [`ReplayHeader`] for the effective machine config.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_replay_header(
    config: &MachineConfig,
    image: &LoadImage,
    ram_base: u64,
    entry_pc: u64,
    ram_size: usize,
    selected_tohost: u64,
    selected_fromhost: Option<u64>,
    registry: Option<&ExtensionRegistry>,
    misa: Option<u64>,
    rvv_vlen_bytes: Option<u64>,
) -> Result<ReplayHeader, MachineError> {
    let ext_summary = match registry {
        Some(reg) => reg
            .extensions()
            .iter()
            .map(|e| {
                let d = e.descriptor();
                let mut claim_hasher = Sha256::new();
                claim_hasher.update(&(d.encodings.len() as u64).to_le_bytes());
                for enc in &d.encodings {
                    claim_hasher.update(&[enc.length as u8]);
                    claim_hasher.update(&enc.mask.to_le_bytes());
                    claim_hasher.update(&enc.match_bits.to_le_bytes());
                    claim_hasher.update(&[
                        enc.kind as u8,
                        enc.atomicity as u8,
                        u8::from(enc.may_access_memory),
                    ]);
                }
                claim_hasher.update(&(d.csrs.len() as u64).to_le_bytes());
                for csr in &d.csrs {
                    claim_hasher.update(&csr.start.to_le_bytes());
                    claim_hasher.update(&csr.end.to_le_bytes());
                }
                let claim_sha = to_hex(&claim_hasher.finalize());
                let caps = e.replay_capability_fingerprint();
                format!(
                    "{}@{}({:?},enc={},csr={},st={},cs={:?},pb={},caps=[{}],claims={})",
                    d.id.name,
                    d.id.version,
                    d.class,
                    d.encodings.len(),
                    d.csrs.len(),
                    d.has_state,
                    d.context_status,
                    d.program_buffer_eligible,
                    caps,
                    claim_sha,
                )
            })
            .collect::<Vec<_>>()
            .join(","),
        None => String::new(),
    };
    let isa_profile_and_caps = format!(
        "isa={:?};misa={misa:?};paging={:?};pmp={:?};pm={};svinval={};svnapot={};svade={};svadu={};ssstateen={};sscofpmf={};hyp={};unbounded_native={};vlenb={:?};exts=[{}]",
        config.isa,
        config.effective_max_paging_mode(),
        config.effective_pmp_entries(),
        config.effective_pointer_masking(),
        config.effective_svinval(),
        config.effective_svnapot(),
        config.svade.unwrap_or_else(|| config.isa.default_svade()),
        config.svadu.unwrap_or_else(|| config.isa.default_svadu()),
        config.effective_ssstateen(),
        config.effective_sscofpmf(),
        config.effective_hypervisor(),
        config.allow_unbounded_native_extensions,
        rvv_vlen_bytes,
        ext_summary,
    );
    let secondary_hart_reset_policy = match config.secondary_hart_reset_policy {
        SecondaryHartResetPolicy::AllRunnableAtReset => "AllRunnableAtReset",
        SecondaryHartResetPolicy::SecondaryParkedAtReset => "SecondaryParkedAtReset",
    }
    .to_string();

    // image_and_blob_manifest_sha256: ordered (load_paddr, len, read_only, payload_sha256).
    let image_and_blob_manifest_sha256 = to_hex(&image_and_blob_manifest_digest(config, image));

    // board_rom_flash_straps_sha256: preserve the exact pre-M8-A byte layout
    // for an unmodified default `ruscv-virt` board so existing M7-C v1 replay
    // recordings remain byte-compatible; include the new canonical fields for
    // `ruscv-ref-soc` or any board with ROM/flash/straps/reset overrides.
    let mut board_hasher = Sha256::new();
    let is_legacy_default_ruscv_virt = config.board.is_ruscv_virt()
        && config.board.boot_rom().is_none()
        && config.board.boot_flash().is_none()
        && config.board.boot_straps() == 0
        && config.board.reset_vector().is_none()
        && config.board.fixed_ram_base().is_none()
        && !config.board.warm_reboot_on_syscon_reset();
    board_hasher.update(&(config.board.id().len() as u64).to_le_bytes());
    board_hasher.update(config.board.id().as_bytes());
    if is_legacy_default_ruscv_virt {
        board_hasher.update(&[u8::from(config.board.is_ruscv_virt())]);
        board_hasher.update(&config.board.plic_num_sources().to_le_bytes());
        board_hasher.update(&(config.board.devices().len() as u64).to_le_bytes());
    } else {
        board_hasher.update(&[
            u8::from(config.board.is_ruscv_virt()),
            u8::from(config.board.is_ruscv_ref_soc()),
            u8::from(config.board.warm_reboot_on_syscon_reset()),
        ]);
        board_hasher.update(&config.board.plic_num_sources().to_le_bytes());
        match config.board.reset_vector() {
            Some(rv) => {
                board_hasher.update(&[1u8]);
                board_hasher.update(&rv.to_le_bytes());
            }
            None => board_hasher.update(&[0u8]),
        }
        match config.board.fixed_ram_base() {
            Some(base) => {
                board_hasher.update(&[1u8]);
                board_hasher.update(&base.to_le_bytes());
            }
            None => board_hasher.update(&[0u8]),
        }
        match config.board.boot_rom() {
            Some(rom) => {
                board_hasher.update(&[1u8]);
                board_hasher.update(&(rom.len() as u64).to_le_bytes());
                board_hasher.update(rom);
            }
            None => board_hasher.update(&[0u8]),
        }
        match config.board.boot_flash() {
            Some(flash) => {
                board_hasher.update(&[1u8]);
                board_hasher.update(&(flash.len() as u64).to_le_bytes());
                board_hasher.update(flash);
            }
            None => board_hasher.update(&[0u8]),
        }
        board_hasher.update(&config.board.boot_straps().to_le_bytes());
        board_hasher.update(&(config.board.devices().len() as u64).to_le_bytes());
    }
    for dev in config.board.devices() {
        board_hasher.update(&(dev.name.len() as u64).to_le_bytes());
        board_hasher.update(dev.name.as_bytes());
        board_hasher.update(&dev.base.to_le_bytes());
        board_hasher.update(&dev.size.to_le_bytes());
        board_hasher.update(&[match dev.dma_policy {
            crate::platform::DmaPolicy::None => 0,
            crate::platform::DmaPolicy::RamOnly => 1,
        }]);
        board_hasher.update(&(dev.irq_bindings.len() as u64).to_le_bytes());
        for irq in &dev.irq_bindings {
            board_hasher.update(&[irq.local_irq_bit]);
            board_hasher.update(&irq.plic_source.to_le_bytes());
        }
    }
    let board_rom_flash_straps_sha256 = to_hex(&board_hasher.finalize());

    // virtio_blk_initial_sha256: hash Memory bytes or stream-hash File image.
    let virtio_blk_initial_sha256 = match &config.virtio_blk {
        None => None,
        Some(blk_cfg) => {
            let mut h = Sha256::new();
            h.update(&[u8::from(blk_cfg.read_only)]);
            match &blk_cfg.backend {
                VirtioBlkBackend::Memory(bytes) => {
                    h.update(&(bytes.len() as u64).to_le_bytes());
                    h.update(bytes);
                }
                VirtioBlkBackend::File(path) => {
                    let mut f = File::open(path).map_err(|e| {
                        MachineError::Replay(format!(
                            "failed to open virtio-blk disk '{}' for replay hash: {e}",
                            path.display()
                        ))
                    })?;
                    let meta_len = f
                        .metadata()
                        .map_err(|e| {
                            MachineError::Replay(format!(
                                "failed to stat virtio-blk disk '{}' for replay hash: {e}",
                                path.display()
                            ))
                        })?
                        .len();
                    h.update(&meta_len.to_le_bytes());
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = f.read(&mut buf).map_err(|e| {
                            MachineError::Replay(format!(
                                "failed to read virtio-blk disk '{}' for replay hash: {e}",
                                path.display()
                            ))
                        })?;
                        if n == 0 {
                            break;
                        }
                        h.update(&buf[..n]);
                    }
                }
            }
            Some(to_hex(&h.finalize()))
        }
    };

    Ok(ReplayHeader {
        format_version: REPLAY_FORMAT_VERSION,
        board_id: config.board.id().to_string(),
        isa_profile_and_caps,
        num_harts: config.num_harts,
        smp_slice_turns: config.smp_slice_turns.get(),
        max_consecutive_idle_jumps: config.max_consecutive_idle_jumps.get(),
        secondary_hart_reset_policy,
        tick_period_fs: config.tick_period.femtoseconds().as_u64(),
        ram_base,
        ram_size: ram_size as u64,
        entry_pc,
        boot_regs_a0_a1: config.boot_regs.map(|r| [r.a0, r.a1]),
        boot_a2: config.boot_a2,
        tohost_fromhost_addrs: [Some(selected_tohost), selected_fromhost],
        image_and_blob_manifest_sha256,
        board_rom_flash_straps_sha256,
        virtio_blk_initial_sha256,
        aia: (config.aia != crate::csr::AiaMode::None).then(|| ReplayAiaRecord {
            mode: config.aia.as_str().into(),
            geilen: config.geilen,
        }),
    })
}

pub(super) fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Minimal zero-dependency FIPS 180-4 SHA-256 implementation.
#[derive(Clone)]
pub(super) struct Sha256 {
    state: [u32; 8],
    bit_len: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    pub(crate) const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            bit_len: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub(crate) fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.bit_len = self
            .bit_len
            .wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.bit_len;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&word, &k) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            to_hex(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(&Sha256::digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }
}
