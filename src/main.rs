//! RISC-V ISS command-line tool
//!
//! For testing and debugging RISC-V simulator

use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use ruscv_sim::elf::{ElfError, LoadImage};
use ruscv_sim::ext::rvv::{is_valid_vlen, RvvFeatures, RVV_DEFAULT_VLEN};
use ruscv_sim::machine::{
    check_output_path_no_alias, check_record_path_no_alias, open_output_file_no_alias, AiaMode,
    BootBlob, BootRegs, FwDynamicInfo, MachineConfig, PlatformKind, VirtioBlkBackend,
    VirtioBlkConfig, MAX_SMP_HARTS,
};
use ruscv_sim::platform::{
    BoardDescriptor, FileMmioTraceSink, MmioTraceFilter, REF_SOC_BOOT_FLASH_SIZE,
    REF_SOC_BOOT_ROM_SIZE, REF_SOC_RAM_BASE,
};
use ruscv_sim::{
    load_and_run_image_with_checkpoint, load_and_run_image_with_config_and_stats,
    load_and_run_restored_checkpoint, load_and_run_with_debug_isa, load_and_run_with_isa,
    CheckpointRequest, CheckpointRunOutcome, CheckpointTrigger, ExecutionResult, ExecutorError,
    IsaProfile, MaxPagingMode, PmpEntries, RemoteBitbangConfig, RestoreHosts, Transport,
    ZeroDelayRam,
};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

/// Parse address string that may be in decimal or hexadecimal format
fn parse_addr(s: &str) -> Result<u64, String> {
    if s.starts_with("0x") || s.starts_with("0X") {
        u64::from_str_radix(&s[2..], 16).map_err(|e| format!("Invalid hexadecimal address: {}", e))
    } else {
        s.parse::<u64>()
            .map_err(|e| format!("Invalid decimal address: {}", e))
    }
}

/// Parse a byte size with optional KiB/MiB/GiB suffix (`K`, `M`, `G`, `KiB`,
/// `MiB`, `GiB`) or hexadecimal (`0x...`).
fn parse_size(s: &str) -> Result<usize, String> {
    let trimmed = s.trim();
    if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
        let raw = u64::from_str_radix(&trimmed[2..], 16)
            .map_err(|e| format!("Invalid hexadecimal size '{s}': {e}"))?;
        return usize::try_from(raw).map_err(|_| format!("Size '{s}' exceeds host usize"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let (digits, mult): (&str, u64) = if let Some(d) = lower.strip_suffix("gib") {
        (d, 1024 * 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix("mib") {
        (d, 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix("kib") {
        (d, 1024)
    } else if let Some(d) = lower.strip_suffix('g') {
        (d, 1024 * 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix('m') {
        (d, 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix('k') {
        (d, 1024)
    } else {
        (lower.as_str(), 1)
    };
    let base = digits
        .parse::<u64>()
        .map_err(|e| format!("Invalid size '{s}': {e}"))?;
    let total = base
        .checked_mul(mult)
        .ok_or_else(|| format!("Size '{s}' overflows u64"))?;
    usize::try_from(total).map_err(|_| format!("Size '{s}' exceeds host usize"))
}

/// RISC-V ISS Simulator CLI
#[derive(Parser, Debug)]
#[command(name = "ruscv-sim")]
#[command(author, version, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a RISC-V ELF program
    #[command(
        after_help = "Additional opt-in ISA profiles accepted by --isa: `rva23-scalar` (RVA23 non-vector scalar extensions), `rva23u64` (RVA23U64 full profile: rva23-scalar + RVV 1.0 VLEN=128 + Zvbb + Zvfhmin + Supm + Sv57), `rva23s64` (RVA23S64 supervisor/hypervisor preset: rva23u64 + Sv57 + PMP(16) + Svinval + Svnapot + Smstateen/Ssstateen + Sscofpmf + H + Sha + Svade; Svadu is opt-in)."
    )]
    Run {
        /// Path to the ELF file to execute (optional when `--board ruscv-ref-soc --bootrom <FILE>` is supplied)
        #[arg(value_name = "ELF_FILE")]
        elf: Option<PathBuf>,

        /// Built-in board topology: `ruscv-virt` (default) or `ruscv-ref-soc`
        #[arg(long, value_name = "BOARD", default_value = "ruscv-virt")]
        board: BoardArg,

        /// Executable read-only BootRom image (`<= 64 KiB`, mapped at `0x0001_0000`).
        /// Required for `--board ruscv-ref-soc`; disallowed on `--board ruscv-virt`.
        #[arg(long, value_name = "FILE")]
        bootrom: Option<PathBuf>,

        /// Read-only BootFlash image (`<= 32 MiB`, mapped at `0x2000_0000`).
        /// Only valid with `--board ruscv-ref-soc`.
        #[arg(long = "boot-flash", value_name = "FILE")]
        boot_flash: Option<PathBuf>,

        /// Read-only 64-bit boot-mode straps exposed by `CrgSyscon` (decimal or `0x` hex).
        /// Only valid with `--board ruscv-ref-soc`.
        #[arg(long = "boot-straps", value_name = "U64", value_parser = parse_addr)]
        boot_straps: Option<u64>,

        /// Maximum number of cycles to execute
        #[arg(short, long, value_name = "CYCLES")]
        max_cycles: Option<u64>,

        /// Tohost address for exit detection (virtual address, e.g., 0x40008000)
        #[arg(short, long, value_name = "ADDR", value_parser = parse_addr)]
        tohost: Option<u64>,

        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,

        /// Output commit log to file (Spike-compatible format)
        #[arg(long, value_name = "FILE")]
        log_commits: Option<PathBuf>,

        /// TCP port for an OpenOCD `remote_bitbang` client
        #[arg(long, value_name = "PORT")]
        rbb_port: Option<u16>,

        /// Halt before the first instruction. Requires `--rbb-port`
        #[arg(long)]
        halted: bool,

        /// Machine ISA profile: `rv64imafdc` (default), `rv64ima`,
        /// `rv64imac` or `rv64imafd`
        #[arg(long, value_name = "PROFILE", default_value = "rv64imafdc")]
        isa: IsaProfileArg,

        /// Guest-RAM transport: `native` (default) or `tlm`. `tlm` uses the
        /// in-tree zero-delay Rust RAM target and requires the native Platform.
        #[arg(long, value_name = "TRANSPORT", default_value = "native")]
        transport: TransportArg,

        /// Let the TLM target grant host pointers for guest-RAM fetches,
        /// loads and stores. Requires `--transport tlm`.
        #[arg(long = "dmi")]
        direct_mem: bool,

        /// Temporal-decoupling quantum in Platform ticks: the Hart may lead
        /// committed time by less than this, syncing at the threshold and at
        /// the contract's forced points. Requires `--transport tlm` even for
        /// `0`; with that transport, `0` keeps precise execution.
        #[arg(long, value_name = "TICKS")]
        quantum: Option<u64>,

        /// Guest-RAM backing size (e.g. `128M`, `64MiB`, `0x8000000`). Must be
        /// at least the loaded ELF span.
        #[arg(long, value_name = "SIZE", value_parser = parse_size)]
        ram_size: Option<usize>,

        /// Flattened device tree (DTB) loaded into guest RAM, setting `a0 = 0`
        /// and `a1 = dtb_addr` at reset.
        #[arg(long, value_name = "FILE")]
        dtb: Option<PathBuf>,

        /// Physical address for `--dtb` (default: 4 KiB-aligned near top of RAM).
        #[arg(long, value_name = "ADDR", value_parser = parse_addr)]
        dtb_addr: Option<u64>,

        /// Raw kernel/payload image loaded into guest RAM (default: `ram_base + 0x200000`).
        #[arg(long, value_name = "FILE")]
        kernel: Option<PathBuf>,

        /// Physical address for `--kernel` (default: `ram_base + 0x200000`).
        #[arg(long, value_name = "ADDR", value_parser = parse_addr)]
        kernel_addr: Option<u64>,

        /// Initrd / initramfs blob loaded into guest RAM (default: 4 KiB-aligned
        /// below the DTB or near top of RAM).
        #[arg(long, value_name = "FILE")]
        initrd: Option<PathBuf>,

        /// Physical address for `--initrd`.
        #[arg(long, value_name = "ADDR", value_parser = parse_addr)]
        initrd_addr: Option<u64>,

        /// Connect host stdin/stdout to the UART 16550A console (live flushed TX
        /// and host stdin -> UART RX injection, waking WFI on input).
        #[arg(long)]
        console: bool,

        /// Treat the input image as a flat raw binary (e.g. OpenSBI `fw_jump.bin`)
        /// instead of an ELF file.
        #[arg(long)]
        raw: bool,

        /// Load and entry address for `--raw` (default: `0x80000000`).
        #[arg(long, value_name = "ADDR", value_parser = parse_addr)]
        load_addr: Option<u64>,

        /// Attach a raw disk image file as a VirtIO-MMIO v2 block device at
        /// `0x1000_1000` (PLIC source `8`). Size must be a non-zero multiple of 512 bytes.
        #[arg(long, value_name = "FILE")]
        disk: Option<PathBuf>,

        /// Mount `--disk` read-only (`VIRTIO_BLK_F_RO`). Requires `--disk`.
        #[arg(long)]
        disk_ro: bool,

        /// Enable the ratified RISC-V Vector 1.0 (`V`) extension (default `VLEN = 128`).
        #[arg(long)]
        rvv: bool,

        /// Set RVV `VLEN` in bits (power of two in `128..=65536`, default `128`).
        /// Requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64`.
        #[arg(long, value_name = "BITS")]
        vlen: Option<u32>,

        /// Enable the ratified `Zvbb` 1.0 (Vector Basic Bit-Manipulation) sub-extension.
        /// Requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64` (included by default in `rva23u64`/`rva23s64`).
        #[arg(long)]
        zvbb: bool,

        /// Enable the ratified `Zvfhmin` 1.0 (Vector Minimal Half-Precision FP) sub-extension.
        /// Requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64` (included by default in `rva23u64`/`rva23s64`).
        #[arg(long)]
        zvfhmin: bool,

        /// Write Sail-compatible memory signature hex dump to `<FILE>`
        #[arg(long, value_name = "FILE")]
        signature: Option<PathBuf>,

        /// Signature word granularity in bytes (`1`, `2`, `4`, `8`, or `16`; default `8`).
        /// Requires `--signature`.
        #[arg(long, value_name = "BYTES")]
        signature_granularity: Option<usize>,

        /// Maximum virtual-memory paging mode in `satp.MODE`: `sv39`, `sv48`, or `sv57`
        /// (defaults to `sv57` for `rva23-scalar`, `rva23u64`, and `rva23s64`; `sv39` for legacy profiles)
        #[arg(long = "max-paging", value_name = "MODE")]
        max_paging: Option<MaxPagingModeArg>,

        /// Number of hardware Physical Memory Protection (PMP) entries (`0` or `16`,
        /// granularity `G = 0`; defaults to `isa.default_pmp_entries()`, i.e. `16` for `rva23s64`, `0` otherwise).
        #[arg(long = "pmp-entries", value_name = "COUNT")]
        pmp_entries: Option<PmpEntriesArg>,

        /// Enable or disable Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`). Defaults to
        /// `isa.default_pointer_masking()` (`true` for `rva23u64` and `rva23s64`, `false` otherwise).
        #[arg(
            long = "pointer-masking",
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        pointer_masking: Option<PointerMaskingArg>,

        /// Enable or disable `Svinval` 1.0 fine-grained address-translation invalidation
        /// (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`). Defaults to `isa.default_svinval()`
        /// (`true` for `rva23s64`, `false` otherwise).
        #[arg(
            long,
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        svinval: Option<BoolFlagArg>,

        /// Enable or disable `Svnapot` 1.0 64 KiB contiguous NAPOT leaf page-table entries
        /// (`N = 1`, `ppn[3:0] = 0b1000` at level 0). Defaults to `isa.default_svnapot()`
        /// (`true` for `rva23s64`, `false` otherwise).
        #[arg(
            long,
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        svnapot: Option<BoolFlagArg>,

        /// Enable or disable Svade A/D page faults (on by default for rva23s64).
        #[arg(long, value_name = "BOOL", require_equals = true, num_args = 0..=1, default_missing_value = "true")]
        svade: Option<BoolFlagArg>,

        /// Enable or disable Svadu ADUE control (off by default; ADUE resets to zero).
        #[arg(long, value_name = "BOOL", require_equals = true, num_args = 0..=1, default_missing_value = "true")]
        svadu: Option<BoolFlagArg>,

        /// Enable or disable `Smstateen`/`Ssstateen` 1.0 state-enable access control
        /// (`mstateen0..3`, `sstateen0..3`, S-mode `senvcfg` gating). Defaults to
        /// `isa.default_ssstateen()` (`true` for `rva23s64`, `false` otherwise).
        #[arg(
            long,
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        ssstateen: Option<BoolFlagArg>,

        /// Enable or disable `Sscofpmf` 1.0 count overflow and mode-based filtering
        /// (`scountovf`, `mhpmevent3..31` `OF`/`xINH`, `LCOFI` interrupt 13). Defaults to
        /// `isa.default_sscofpmf()` (`true` for `rva23s64`, `false` otherwise).
        #[arg(
            long,
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        sscofpmf: Option<BoolFlagArg>,

        /// Enable or disable `H` (Hypervisor 1.0) virtualization state, `h*`/`vs*` CSRs,
        /// two-stage G-stage translation (`hgatp`), `hfence.*`/`hlv.*`/`hlvx.*`/`hsv.*`
        /// (plus `hinval.*` when `Svinval` is also enabled), `hedeleg`/`hideleg` trap
        /// routing, and virtual interrupts. Full RVA23 `Sha` additionally requires
        /// `Ssstateen` (`--ssstateen`, enabled by default under `--isa rva23s64`).
        /// Defaults to `isa.default_hypervisor()` (`true` for `rva23s64`, `false` otherwise).
        #[arg(
            long,
            value_name = "BOOL",
            require_equals = true,
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        hypervisor: Option<BoolFlagArg>,

        /// Advanced Interrupt Architecture selection: `none` (default PLIC),
        /// `aplic` (APLIC direct delivery, no IMSIC), or `aplic-imsic` (APLIC
        /// MSI delivery with per-Hart IMSIC files). AIA requires the native
        /// transport and built-in `ruscv-virt` board.
        #[arg(long, value_name = "MODE", default_value = "none")]
        aia: AiaArg,

        /// Number of guest interrupt files per Hart (`GEILEN`, `0..=7`,
        /// default `0`). Non-zero requires `--aia aplic-imsic` and the `H`
        /// extension.
        #[arg(long = "aia-guests", value_name = "COUNT", default_value_t = 0)]
        aia_guests: u8,

        /// Write opt-in fast-path diagnostic counters as JSON to `<FILE>`.
        /// Opt-in diagnostics; default release hot loop runs uninstrumented (verified <= 1% default overhead).
        #[arg(long = "fast-path-stats", value_name = "FILE")]
        fast_path_stats: Option<PathBuf>,

        /// Write opt-in structured JSONL MMIO access trace records (Read, Write,
        /// Fetch, Atomic, and rejections) to `<FILE>`. Intercepted off the native
        /// RAM fast path.
        #[arg(long = "trace-mmio", value_name = "FILE")]
        trace_mmio: Option<PathBuf>,

        /// Optional filter for `--trace-mmio`: `all`, a device name (e.g.
        /// `crg-syscon`), or a physical address range (`<start>..<end>`).
        /// Requires `--trace-mmio`.
        #[arg(
            long = "trace-mmio-filter",
            value_name = "FILTER",
            requires = "trace_mmio"
        )]
        trace_mmio_filter: Option<String>,

        /// Emit structured stderr warnings on unmapped or faulted MMIO accesses.
        #[arg(long = "warn-mmio")]
        warn_mmio: bool,

        /// Number of architectural harts (`1..=32`, default `1`).
        /// Requires `--transport native`.
        #[arg(long, value_name = "COUNT", default_value_t = 1)]
        cpus: u32,

        /// Round-robin SMP slice grant in completed guest turns when `--cpus > 1`
        /// (default `64`, must be `>= 1`).
        #[arg(long = "smp-slice", value_name = "TURNS")]
        smp_slice: Option<u64>,

        /// Optional `a2` (`x12`) boot handoff register value (e.g. OpenSBI
        /// `fw_dynamic_info` physical address).
        #[arg(long = "boot-a2", value_name = "ADDR", value_parser = parse_addr)]
        boot_a2: Option<u64>,

        /// Emit a 48-byte OpenSBI v1.9 `struct fw_dynamic_info` blob in guest RAM
        /// (`next_addr = --kernel-addr` or `ram_base + 0x200000`, `next_mode = S`,
        /// `boot_hart = 0`) and pass its address in `a2` (or at `--boot-a2` if given).
        #[arg(long = "fw-dynamic-info")]
        fw_dynamic_info: bool,

        /// Record boundary-admitted host inputs (`UartRx`, `ExternalIrqLevel`,
        /// `FromhostWrite`) and config header digest to `<FILE>`.
        /// Requires `--transport native` and excludes `--rbb-port` / `--halted`.
        #[arg(long = "record-inputs", value_name = "FILE")]
        record_inputs: Option<PathBuf>,

        /// Replay boundary-admitted host inputs from `<FILE>`, validating the full
        /// boot/machine config header and failing closed on any mismatch.
        /// Requires `--transport native` and excludes `--rbb-port` / `--halted`.
        #[arg(long = "replay-inputs", value_name = "FILE")]
        replay_inputs: Option<PathBuf>,

        /// Write an architectural checkpoint to `<FILE>` when a trigger fires.
        /// Requires exactly one of `--checkpoint-at-vtime` or `--checkpoint-on-uart`,
        /// and stops after writing with a report unless a continuation flag exists.
        #[arg(long = "checkpoint-out", value_name = "FILE")]
        checkpoint_out: Option<PathBuf>,

        /// Fire the checkpoint request at the first inter-turn boundary whose
        /// scheduling `virtual_time >= TICKS` (decimal or `0x` hex).
        #[arg(long = "checkpoint-at-vtime", value_name = "TICKS", value_parser = parse_addr)]
        checkpoint_at_vtime: Option<u64>,

        /// Fire the checkpoint request when committed guest UART TX bytes contain
        /// PATTERN. Supports `\n`, `\r`, `\t`, `\\`, `\0`, and `\xNN` escapes.
        #[arg(long = "checkpoint-on-uart", value_name = "PATTERN")]
        checkpoint_on_uart: Option<String>,

        /// Restore a run from architectural checkpoint `<FILE>`. Replaces the image
        /// input and accepts only host-binding/reporting flags (`--console`,
        /// `--trace-mmio`, `--trace-mmio-filter`, `--warn-mmio`, `--log-commits`,
        /// `--signature`, `--signature-granularity`, `--fast-path-stats`,
        /// `--max-cycles`, `--verbose`).
        #[arg(long, value_name = "FILE")]
        restore: Option<PathBuf>,
    },
}

/// Approved `--aia` selections (ADR-0008 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AiaArg(AiaMode);

impl std::str::FromStr for AiaArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        AiaMode::parse(name).map(Self).ok_or_else(|| {
            format!("invalid --aia mode '{name}': expected none, aplic, or aplic-imsic")
        })
    }
}

/// Approved `--board` names (ADR-0006 §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoardArg {
    RuscvVirt,
    RuscvRefSoc,
}

impl std::str::FromStr for BoardArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "ruscv-virt" => Ok(Self::RuscvVirt),
            "ruscv-ref-soc" => Ok(Self::RuscvRefSoc),
            other => Err(format!(
                "invalid board '{other}': expected ruscv-virt or ruscv-ref-soc"
            )),
        }
    }
}

/// Approved `--transport` names (dev-plan D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportArg {
    Native,
    Tlm,
}

impl std::str::FromStr for TransportArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "native" => Ok(Self::Native),
            "tlm" => Ok(Self::Tlm),
            other => Err(format!(
                "invalid transport '{other}': expected native or tlm"
            )),
        }
    }
}

/// Approved `--isa` profile names (contract D3). No ELF inference applies.
#[derive(Debug, Clone, Copy)]
struct IsaProfileArg(IsaProfile);

impl std::str::FromStr for IsaProfileArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        IsaProfile::parse(name).map(Self).ok_or_else(|| {
            format!(
                "invalid ISA profile '{name}': expected rv64ima, rv64imac, rv64imafd, rv64imafdc, rva23-scalar, rva23u64 or rva23s64"
            )
        })
    }
}

/// Approved `--max-paging` mode names.
#[derive(Debug, Clone, Copy)]
struct MaxPagingModeArg(MaxPagingMode);

impl std::str::FromStr for MaxPagingModeArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        MaxPagingMode::parse(name)
            .map(Self)
            .ok_or_else(|| format!("invalid max paging mode '{name}': expected sv39, sv48 or sv57"))
    }
}

/// Approved `--pmp-entries` counts.
#[derive(Debug, Clone, Copy)]
struct PmpEntriesArg(PmpEntries);

impl std::str::FromStr for PmpEntriesArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        PmpEntries::parse(name)
            .map(Self)
            .ok_or_else(|| format!("invalid PMP entry count '{name}': expected 0 or 16"))
    }
}

/// Approved `--pointer-masking` boolean values.
#[derive(Debug, Clone, Copy)]
struct PointerMaskingArg(bool);

impl std::str::FromStr for PointerMaskingArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        parse_bool_flag_value("--pointer-masking", name).map(Self)
    }
}

/// Approved optional `=true`/`=false` boolean values for capability flags.
#[derive(Debug, Clone, Copy)]
struct BoolFlagArg(bool);

impl std::str::FromStr for BoolFlagArg {
    type Err = String;
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        parse_bool_flag_value("flag", name).map(Self)
    }
}

fn parse_bool_flag_value(flag_label: &str, name: &str) -> Result<bool, String> {
    match name {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        other => Err(format!(
            "invalid {flag_label} value '{other}': expected true/false (or on/off)"
        )),
    }
}

fn fail_arg(message: impl AsRef<str>) -> ! {
    eprintln!("error: {}", message.as_ref());
    std::process::exit(2);
}

/// Parses a `--checkpoint-on-uart` byte pattern, expanding common escapes.
fn parse_uart_pattern(pattern: &str) -> Result<Vec<u8>, String> {
    let bytes = pattern.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let Some(&escape) = bytes.get(i) else {
            return Err("invalid --checkpoint-on-uart pattern: trailing backslash".into());
        };
        match escape {
            b'\\' => out.push(b'\\'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'0' => out.push(0),
            b'x' => {
                let Some(hi) = bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)) else {
                    return Err(
                        "invalid --checkpoint-on-uart pattern: \\x requires two hex digits".into(),
                    );
                };
                let Some(lo) = bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)) else {
                    return Err(
                        "invalid --checkpoint-on-uart pattern: \\x requires two hex digits".into(),
                    );
                };
                out.push(((hi << 4) | lo) as u8);
                i += 2;
            }
            other => {
                return Err(format!(
                    "invalid --checkpoint-on-uart escape '\\{}': expected \\\\, \\n, \\r, \\t, \\0, or \\xNN",
                    other as char
                ));
            }
        }
        i += 1;
    }
    Ok(out)
}

fn host_uart_output(console: bool) -> Arc<dyn Fn(u8) + Send + Sync> {
    if console {
        Arc::new(|byte| {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(&[byte]);
            let _ = out.flush();
        })
    } else {
        Arc::new(|byte| print!("{}", byte as char))
    }
}

fn spawn_console_uart_rx() -> std::sync::mpsc::Receiver<u8> {
    const CONSOLE_RX_CHANNEL_CAPACITY: usize = 4096;
    let (tx, rx) = std::sync::mpsc::sync_channel::<u8>(CONSOLE_RX_CHANNEL_CAPACITY);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 64];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if tx.send(b).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

struct CliRunOutput {
    result: ExecutionResult,
    checkpoint_outcome: Option<CheckpointRunOutcome>,
    checkpoint_requested: bool,
    checkpoint_out: Option<PathBuf>,
    restore_in: Option<PathBuf>,
}

impl CliRunOutput {
    fn plain(result: ExecutionResult) -> Self {
        Self {
            result,
            checkpoint_outcome: None,
            checkpoint_requested: false,
            checkpoint_out: None,
            restore_in: None,
        }
    }
}

struct RestoreCliOptions {
    restore: PathBuf,
    max_cycles: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    console: bool,
    signature: Option<PathBuf>,
    fast_path_stats: Option<PathBuf>,
    trace_mmio: Option<PathBuf>,
    trace_mmio_filter: Option<String>,
    warn_mmio: bool,
}

fn run_restore_cli(options: RestoreCliOptions) -> Result<CliRunOutput, String> {
    let restore_path = options.restore;
    let forbidden = [restore_path.as_path()];
    for (flag, path) in [
        ("--log-commits", options.log_commits.as_deref()),
        ("--signature", options.signature.as_deref()),
        ("--fast-path-stats", options.fast_path_stats.as_deref()),
        ("--trace-mmio", options.trace_mmio.as_deref()),
    ] {
        if let Some(path) = path {
            check_output_path_no_alias(flag, path, &forbidden).map_err(|e| e.to_string())?;
        }
    }
    let trace_sink = if let Some(ref trace_path) = options.trace_mmio {
        let trace_filter = match options.trace_mmio_filter.as_deref() {
            Some(spec) => MmioTraceFilter::parse(spec)
                .map_err(|e| format!("invalid --trace-mmio-filter: {e}"))?,
            None => MmioTraceFilter::All,
        };
        let file = open_output_file_no_alias("--trace-mmio", trace_path, &forbidden)
            .map_err(|e| e.to_string())?;
        let sink = Arc::new(FileMmioTraceSink::from_file(file, trace_filter));
        Some((trace_path.clone(), sink))
    } else {
        if options.trace_mmio_filter.is_some() {
            return Err("--trace-mmio-filter requires --trace-mmio".to_string());
        }
        None
    };
    let uart_rx = options.console.then(spawn_console_uart_rx);
    let hosts = RestoreHosts {
        uart_output: Some(host_uart_output(options.console)),
        htif_write: None,
        mmio_trace: trace_sink
            .as_ref()
            .map(|(_, sink)| sink.clone() as Arc<dyn ruscv_sim::platform::MmioTraceSink>),
        warn_mmio: options.warn_mmio,
    };
    let file = std::fs::File::open(&restore_path).map_err(|e| {
        format!(
            "Failed to open checkpoint '{}': {e}",
            restore_path.display()
        )
    })?;
    let run_result = load_and_run_restored_checkpoint(
        std::io::BufReader::new(file),
        hosts,
        options.max_cycles,
        options.log_commits.clone(),
        options.verbose,
        uart_rx,
        options.fast_path_stats.clone(),
    );
    let trace_err = trace_sink.and_then(|(trace_path, sink)| {
        sink.finish().err().map(|e| {
            format!(
                "Failed to write MMIO trace file '{}': {e}",
                trace_path.display()
            )
        })
    });
    match (run_result, trace_err) {
        (Ok((result, outcome)), None) => Ok(CliRunOutput {
            result,
            checkpoint_outcome: Some(outcome),
            checkpoint_requested: false,
            checkpoint_out: None,
            restore_in: Some(restore_path),
        }),
        (Ok(_), Some(err)) => Err(err),
        (Err(e), Some(err)) => Err(format!("Execution failed: {e}; {err}")),
        (Err(e), None) => Err(format!("Execution failed: {e}")),
    }
}

fn format_u64_list(values: &[u64]) -> String {
    values
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn format_bool_list(values: &[bool]) -> String {
    values
        .iter()
        .map(bool::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn finish_cli_run(output: CliRunOutput, signature: Option<(PathBuf, usize)>) -> ! {
    if let Some((sig_path, granularity)) = signature {
        let Some(bytes) = output.result.signature_data.as_ref() else {
            eprintln!("Error: --signature requested, but no signature data was produced");
            std::process::exit(1);
        };
        if let Err(err) = write_signature_file(&sig_path, bytes, granularity) {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    }
    print_result(&output.result);
    if let Some(outcome) = &output.checkpoint_outcome {
        if let Some(path) = &output.restore_in {
            println!(
                "Restore start: path={} virtual_time={} completed_turns={} virtualized={}",
                path.display(),
                outcome.restored_start_virtual_time.unwrap_or(0),
                format_u64_list(
                    outcome
                        .restored_start_completed_turns
                        .as_deref()
                        .unwrap_or(&[])
                ),
                format_bool_list(outcome.restored_start_virtualized.as_deref().unwrap_or(&[])),
            );
            println!(
                "Restore final: virtual_time={} completed_turns={} virtualized={}",
                outcome.final_virtual_time,
                format_u64_list(&outcome.final_completed_turns),
                format_bool_list(&outcome.final_virtualized),
            );
        }
        if let Some(summary) = &outcome.checkpoint {
            println!(
                "Checkpoint written: path={} virtual_time={} completed_turns={} deferral_steps={} bytes={} sha256={} virtualized={}",
                output
                    .checkpoint_out
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                summary.virtual_time,
                format_u64_list(&summary.completed_turns),
                summary.deferral_steps,
                summary.bytes_written,
                summary.sha256,
                format_bool_list(&outcome.final_virtualized),
            );
        } else if output.checkpoint_requested {
            println!(
                "Checkpoint not taken: requested checkpoint was not taken before the run ended"
            );
        }
    }
    std::process::exit(process_exit_code(&output.result));
}

fn main() {
    let matches = Args::command().get_matches();
    let args = match Args::from_arg_matches(&matches) {
        Ok(args) => args,
        Err(err) => err.exit(),
    };
    let run_matches = matches.subcommand_matches("run");

    match args.command {
        Commands::Run {
            elf,
            board,
            bootrom,
            boot_flash,
            boot_straps,
            max_cycles,
            tohost,
            verbose,
            log_commits,
            rbb_port,
            halted,
            isa,
            rvv,
            vlen,
            zvbb,
            zvfhmin,
            transport,
            direct_mem,
            quantum,
            ram_size,
            dtb,
            dtb_addr,
            kernel,
            kernel_addr,
            initrd,
            initrd_addr,
            console,
            raw,
            load_addr,
            disk,
            disk_ro,
            signature,
            signature_granularity,
            max_paging,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            aia,
            aia_guests,
            fast_path_stats,
            trace_mmio,
            trace_mmio_filter,
            warn_mmio,
            cpus,
            smp_slice,
            boot_a2,
            fw_dynamic_info,
            record_inputs,
            replay_inputs,
            checkpoint_out,
            checkpoint_at_vtime,
            checkpoint_on_uart,
            restore,
        } => {
            if let Some(restore_path) = restore {
                let explicit = |name: &str| {
                    run_matches
                        .is_some_and(|m| m.value_source(name) == Some(ValueSource::CommandLine))
                };
                if elf.is_some() {
                    fail_arg("--restore does not accept a positional ELF input");
                }
                if explicit("board") {
                    fail_arg("--restore does not accept --board");
                }
                if bootrom.is_some() || boot_flash.is_some() || boot_straps.is_some() {
                    fail_arg("--restore does not accept --bootrom, --boot-flash, or --boot-straps");
                }
                if tohost.is_some() {
                    fail_arg("--restore does not accept --tohost");
                }
                if rbb_port.is_some() || halted {
                    fail_arg("--restore cannot be combined with --rbb-port or --halted");
                }
                if record_inputs.is_some() {
                    fail_arg("--restore cannot be combined with --record-inputs");
                }
                if replay_inputs.is_some() {
                    fail_arg("--restore cannot be combined with --replay-inputs");
                }
                if checkpoint_out.is_some()
                    || checkpoint_at_vtime.is_some()
                    || checkpoint_on_uart.is_some()
                {
                    fail_arg("--restore cannot be combined with checkpoint flags");
                }
                if transport == TransportArg::Tlm {
                    fail_arg("--restore cannot use --transport tlm (TLM is not checkpointable)");
                }
                if explicit("transport") {
                    fail_arg("--restore does not accept --transport");
                }
                if explicit("isa") {
                    fail_arg("--restore does not accept --isa");
                }
                if explicit("cpus") {
                    fail_arg("--restore does not accept --cpus");
                }
                if direct_mem {
                    fail_arg("--restore does not accept --dmi");
                }
                if quantum.is_some() {
                    fail_arg("--restore does not accept --quantum");
                }
                if ram_size.is_some() {
                    fail_arg("--restore does not accept --ram-size");
                }
                if dtb.is_some() || dtb_addr.is_some() {
                    fail_arg("--restore does not accept --dtb or --dtb-addr");
                }
                if kernel.is_some() || kernel_addr.is_some() {
                    fail_arg("--restore does not accept --kernel or --kernel-addr");
                }
                if initrd.is_some() || initrd_addr.is_some() {
                    fail_arg("--restore does not accept --initrd or --initrd-addr");
                }
                if raw || load_addr.is_some() {
                    fail_arg("--restore does not accept --raw or --load-addr");
                }
                if disk.is_some() || disk_ro {
                    fail_arg("--restore does not accept --disk or --disk-ro");
                }
                if rvv || vlen.is_some() || zvbb || zvfhmin {
                    fail_arg("--restore does not accept RVV flags");
                }
                if max_paging.is_some()
                    || pmp_entries.is_some()
                    || pointer_masking.is_some()
                    || svinval.is_some()
                    || svnapot.is_some()
                    || svade.is_some()
                    || svadu.is_some()
                    || ssstateen.is_some()
                    || sscofpmf.is_some()
                    || hypervisor.is_some()
                {
                    fail_arg("--restore does not accept ISA capability flags");
                }
                if explicit("aia") || explicit("aia_guests") {
                    fail_arg("--restore does not accept --aia or --aia-guests");
                }
                if smp_slice.is_some() {
                    fail_arg("--restore does not accept --smp-slice");
                }
                if boot_a2.is_some() || fw_dynamic_info {
                    fail_arg("--restore does not accept --boot-a2 or --fw-dynamic-info");
                }
                if signature_granularity.is_some() && signature.is_none() {
                    fail_arg("--signature-granularity requires --signature");
                }
                let effective_sig_granularity = signature_granularity.unwrap_or(8);
                if !matches!(effective_sig_granularity, 1 | 2 | 4 | 8 | 16) {
                    fail_arg(format!(
                        "invalid signature granularity '{effective_sig_granularity}': expected 1, 2, 4, 8, or 16"
                    ));
                }
                let output = match run_restore_cli(RestoreCliOptions {
                    restore: restore_path,
                    max_cycles,
                    log_commits,
                    verbose,
                    console,
                    signature: signature.clone(),
                    fast_path_stats,
                    trace_mmio,
                    trace_mmio_filter,
                    warn_mmio,
                }) {
                    Ok(output) => output,
                    Err(e) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                };
                finish_cli_run(output, signature.map(|p| (p, effective_sig_granularity)));
            }

            if checkpoint_out.is_some()
                || checkpoint_at_vtime.is_some()
                || checkpoint_on_uart.is_some()
            {
                if checkpoint_out.is_none() {
                    fail_arg(
                        "--checkpoint-at-vtime and --checkpoint-on-uart require --checkpoint-out",
                    );
                }
                match (checkpoint_at_vtime.is_some(), checkpoint_on_uart.is_some()) {
                    (false, false) => fail_arg(
                        "--checkpoint-out requires exactly one of --checkpoint-at-vtime or --checkpoint-on-uart",
                    ),
                    (true, true) => fail_arg(
                        "--checkpoint-at-vtime and --checkpoint-on-uart cannot be used together",
                    ),
                    _ => {}
                }
                if record_inputs.is_some() {
                    fail_arg("--checkpoint-out cannot be combined with --record-inputs");
                }
                if replay_inputs.is_some() {
                    fail_arg("--checkpoint-out cannot be combined with --replay-inputs");
                }
                if rbb_port.is_some() || halted {
                    fail_arg("--checkpoint-out cannot be combined with --rbb-port or --halted");
                }
                if transport == TransportArg::Tlm {
                    fail_arg(
                        "--checkpoint-out cannot be combined with --transport tlm (TLM is not checkpointable)",
                    );
                }
            }
            let checkpoint_trigger = if checkpoint_out.is_some() {
                match (checkpoint_at_vtime, checkpoint_on_uart.as_deref()) {
                    (Some(target), None) => Some(CheckpointTrigger::virtual_time(target)),
                    (None, Some(pattern)) => match parse_uart_pattern(pattern) {
                        Ok(bytes) => Some(CheckpointTrigger::uart_pattern(bytes)),
                        Err(error) => fail_arg(error),
                    },
                    _ => unreachable!("checkpoint trigger combination validated above"),
                }
            } else {
                None
            };

            if board == BoardArg::RuscvVirt {
                if elf.is_none() {
                    eprintln!("error: ELF_FILE is required for --board ruscv-virt");
                    std::process::exit(2);
                }
                if bootrom.is_some() || boot_flash.is_some() || boot_straps.is_some() {
                    eprintln!(
                        "error: --bootrom, --boot-flash, and --boot-straps are only valid with --board ruscv-ref-soc"
                    );
                    std::process::exit(2);
                }
            } else {
                if bootrom.is_none() {
                    eprintln!("error: --board ruscv-ref-soc requires --bootrom <FILE>");
                    std::process::exit(2);
                }
                if transport == TransportArg::Tlm {
                    eprintln!(
                        "error: --board ruscv-ref-soc requires --transport native (TLM-2.0 is ruscv-virt single-hart only)"
                    );
                    std::process::exit(2);
                }
                if elf.is_none() && raw {
                    eprintln!("error: --raw requires a positional input file");
                    std::process::exit(2);
                }
            }
            if cpus == 0 || cpus as usize > MAX_SMP_HARTS {
                eprintln!("error: invalid --cpus '{cpus}': expected 1..={MAX_SMP_HARTS}");
                std::process::exit(2);
            }
            if cpus > 1 && transport == TransportArg::Tlm {
                eprintln!(
                    "error: --cpus > 1 requires --transport native (TLM-2.0 is single-hart only)"
                );
                std::process::exit(2);
            }
            if let Some(turns) = smp_slice {
                if turns == 0 {
                    eprintln!("error: invalid --smp-slice '0': must be >= 1");
                    std::process::exit(2);
                }
            }
            if record_inputs.is_some() && replay_inputs.is_some() {
                eprintln!("error: --record-inputs and --replay-inputs cannot be used together");
                std::process::exit(2);
            }
            if (record_inputs.is_some() || replay_inputs.is_some())
                && transport == TransportArg::Tlm
            {
                eprintln!(
                    "error: --record-inputs/--replay-inputs require --transport native (incompatible with --transport tlm / --dmi)"
                );
                std::process::exit(2);
            }
            if (record_inputs.is_some() || replay_inputs.is_some())
                && (rbb_port.is_some() || halted)
            {
                eprintln!(
                    "error: --record-inputs/--replay-inputs cannot be combined with --rbb-port or --halted"
                );
                std::process::exit(2);
            }
            if fw_dynamic_info && kernel.is_none() && !raw {
                eprintln!("error: --fw-dynamic-info requires --kernel (and typically --raw fw_dynamic.bin)");
                std::process::exit(2);
            }
            if isa.0 != IsaProfile::Rva23S64
                && (svade.is_some_and(|v| v.0) || svadu.is_some_and(|v| v.0))
            {
                eprintln!("error: enabling --svade or --svadu requires --isa rva23s64");
                std::process::exit(2);
            }
            if disk_ro && disk.is_none() {
                eprintln!("error: --disk-ro requires --disk");
                std::process::exit(2);
            }
            if dtb_addr.is_some() && dtb.is_none() {
                eprintln!("error: --dtb-addr requires --dtb");
                std::process::exit(2);
            }
            if kernel_addr.is_some() && kernel.is_none() {
                eprintln!("error: --kernel-addr requires --kernel");
                std::process::exit(2);
            }
            if initrd_addr.is_some() && initrd.is_none() {
                eprintln!("error: --initrd-addr requires --initrd");
                std::process::exit(2);
            }
            if load_addr.is_some() && !raw {
                eprintln!("error: --load-addr requires --raw");
                std::process::exit(2);
            }
            let has_rvv = rvv || isa.0.has_rva23_vector();
            if vlen.is_some() && !has_rvv {
                eprintln!("error: --vlen requires --rvv (or --isa rva23u64 / --isa rva23s64)");
                std::process::exit(2);
            }
            if zvbb && !has_rvv {
                eprintln!("error: --zvbb requires --rvv (or --isa rva23u64 / --isa rva23s64)");
                std::process::exit(2);
            }
            if zvfhmin && !has_rvv {
                eprintln!("error: --zvfhmin requires --rvv (or --isa rva23u64 / --isa rva23s64)");
                std::process::exit(2);
            }
            if signature_granularity.is_some() && signature.is_none() {
                eprintln!("error: --signature-granularity requires --signature");
                std::process::exit(2);
            }
            let effective_sig_granularity = signature_granularity.unwrap_or(8);
            if !matches!(effective_sig_granularity, 1 | 2 | 4 | 8 | 16) {
                eprintln!(
                    "error: invalid signature granularity '{effective_sig_granularity}': expected 1, 2, 4, 8, or 16"
                );
                std::process::exit(2);
            }
            if let Some(bits) = vlen {
                if !is_valid_vlen(bits) {
                    eprintln!(
                        "error: invalid RVV VLEN '{bits}': expected a power of two in 128..=65536"
                    );
                    std::process::exit(2);
                }
            }
            let effective_vlen = vlen.unwrap_or(RVV_DEFAULT_VLEN);
            if halted && rbb_port.is_none() {
                eprintln!("error: --halted requires --rbb-port");
                std::process::exit(2);
            }
            if direct_mem && transport != TransportArg::Tlm {
                eprintln!("error: --dmi requires --transport tlm");
                std::process::exit(2);
            }
            // quantum D2: the native route has no local offset, so the option
            // is a CLI error whenever the TLM route is not selected, including
            // `--quantum 0` (which selects nothing but was still given).
            if quantum.is_some() && transport != TransportArg::Tlm {
                eprintln!("error: --quantum requires --transport tlm");
                std::process::exit(2);
            }

            if verbose {
                eprintln!("Loading ELF file: {:?}", elf);
                eprintln!("Board: {:?}", board);
                eprintln!("Max cycles: {:?}", max_cycles);
                eprintln!("Tohost address: 0x{:016x}", tohost.unwrap_or(0));
                if let Some(ref path) = log_commits {
                    eprintln!("Commit log: {:?}", path);
                }
                if rvv {
                    eprintln!(
                        "RVV 1.0: enabled (VLEN={effective_vlen}, zvbb={zvbb}, zvfhmin={zvfhmin})"
                    );
                }
                eprintln!("Transport: {:?}", transport);
                if direct_mem {
                    eprintln!("Direct memory: enabled");
                }
                if let Some(ticks) = quantum {
                    eprintln!("Quantum: {} ticks", ticks);
                }
                if let Some(port) = rbb_port {
                    eprintln!("remote_bitbang port: {port}");
                    if halted {
                        eprintln!("Halting before the first instruction");
                    }
                }
            }

            match run_elf(
                elf.as_deref(),
                RunOptions {
                    board,
                    bootrom,
                    boot_flash,
                    boot_straps: boot_straps.unwrap_or(0),
                    max_cycles,
                    tohost,
                    log_commits,
                    verbose,
                    rbb_port,
                    halted,
                    isa: isa.0,
                    max_paging: max_paging.map(|m| m.0),
                    pmp_entries: pmp_entries.map(|p| p.0),
                    pointer_masking: pointer_masking.map(|p| p.0),
                    svinval: svinval.map(|v| v.0),
                    svnapot: svnapot.map(|v| v.0),
                    svade: svade.map(|v| v.0),
                    svadu: svadu.map(|v| v.0),
                    ssstateen: ssstateen.map(|v| v.0),
                    sscofpmf: sscofpmf.map(|v| v.0),
                    hypervisor: hypervisor.map(|v| v.0),
                    aia: aia.0,
                    aia_guests,
                    rvv,
                    vlen: effective_vlen,
                    rvv_features: RvvFeatures { zvbb, zvfhmin },
                    transport,
                    direct_mem,
                    quantum: quantum.unwrap_or(0),
                    ram_size,
                    dtb,
                    dtb_addr,
                    kernel,
                    kernel_addr,
                    initrd,
                    initrd_addr,
                    console,
                    raw,
                    load_addr,
                    disk,
                    disk_ro,
                    fast_path_stats,
                    trace_mmio,
                    trace_mmio_filter,
                    warn_mmio,
                    cpus,
                    smp_slice,
                    boot_a2,
                    fw_dynamic_info,
                    record_inputs,
                    replay_inputs,
                    signature: signature.clone(),
                    checkpoint_out,
                    checkpoint_trigger,
                },
            ) {
                Ok(output) => {
                    finish_cli_run(output, signature.map(|p| (p, effective_sig_granularity)))
                }
                Err(e) => {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }
}

/// Optional run knobs beyond the ELF path.
struct RunOptions {
    board: BoardArg,
    bootrom: Option<PathBuf>,
    boot_flash: Option<PathBuf>,
    boot_straps: u64,
    max_cycles: Option<u64>,
    tohost: Option<u64>,
    log_commits: Option<PathBuf>,
    verbose: bool,
    rbb_port: Option<u16>,
    halted: bool,
    isa: IsaProfile,
    max_paging: Option<MaxPagingMode>,
    pmp_entries: Option<PmpEntries>,
    pointer_masking: Option<bool>,
    svinval: Option<bool>,
    svnapot: Option<bool>,
    svade: Option<bool>,
    svadu: Option<bool>,
    ssstateen: Option<bool>,
    sscofpmf: Option<bool>,
    hypervisor: Option<bool>,
    aia: AiaMode,
    aia_guests: u8,
    rvv: bool,
    vlen: u32,
    rvv_features: RvvFeatures,
    transport: TransportArg,
    direct_mem: bool,
    /// quantum D2: the selected quantum in Platform ticks; zero is off.
    quantum: u64,
    ram_size: Option<usize>,
    dtb: Option<PathBuf>,
    dtb_addr: Option<u64>,
    kernel: Option<PathBuf>,
    kernel_addr: Option<u64>,
    initrd: Option<PathBuf>,
    initrd_addr: Option<u64>,
    console: bool,
    raw: bool,
    load_addr: Option<u64>,
    disk: Option<PathBuf>,
    disk_ro: bool,
    fast_path_stats: Option<PathBuf>,
    trace_mmio: Option<PathBuf>,
    trace_mmio_filter: Option<String>,
    warn_mmio: bool,
    cpus: u32,
    smp_slice: Option<u64>,
    boot_a2: Option<u64>,
    fw_dynamic_info: bool,
    record_inputs: Option<PathBuf>,
    replay_inputs: Option<PathBuf>,
    signature: Option<PathBuf>,
    checkpoint_out: Option<PathBuf>,
    checkpoint_trigger: Option<CheckpointTrigger>,
}

/// Computes a 4 KiB-aligned high-RAM placement address for a boot blob of
/// `len` bytes ending at or below `high_cursor` and staying at or above
/// `ram_base`.
fn default_high_blob_addr(ram_base: u64, high_cursor: u64, len: usize) -> Option<u64> {
    let addr = high_cursor.checked_sub(len as u64)? & !0xFFFu64;
    (addr >= ram_base).then_some(addr)
}

/// Finds the highest `align`-aligned slot of `len` bytes in `[ram_base, ram_end)`
/// that does not overlap any occupied `(start, end)` half-open span.
fn find_free_high_addr_aligned(
    ram_base: u64,
    ram_end: u64,
    len: usize,
    occupied: &[(u64, u64)],
    align: u64,
) -> Option<u64> {
    let len_u64 = len as u64;
    let align_mask = !(align - 1);
    let mut candidate = ram_end.checked_sub(len_u64)? & align_mask;
    while candidate >= ram_base {
        let cand_end = candidate.checked_add(len_u64)?;
        let conflict = occupied
            .iter()
            .filter(|&&(start, end)| start < cand_end && candidate < end)
            .map(|&(start, _)| start)
            .min();
        match conflict {
            None => return Some(candidate),
            Some(conflict_start) => {
                let next = conflict_start.checked_sub(len_u64)? & align_mask;
                if next >= candidate {
                    return None;
                }
                candidate = next;
            }
        }
    }
    None
}

/// Computes a high-RAM placement address for a boot blob avoiding all occupied
/// spans (primary image segments, kernel, initrd, DTB, and any other blobs).
/// Prefers 4 KiB alignment and falls back to 8-byte alignment if tightly packed.
fn default_free_high_blob_addr(
    ram_base: u64,
    ram_end: u64,
    len: usize,
    occupied: &[(u64, u64)],
) -> Option<u64> {
    find_free_high_addr_aligned(ram_base, ram_end, len, occupied, 0x1000)
        .or_else(|| find_free_high_addr_aligned(ram_base, ram_end, len, occupied, 8))
}

fn run_elf(
    elf_path: Option<&std::path::Path>,
    options: RunOptions,
) -> Result<CliRunOutput, String> {
    let cli_forbidden_inputs: Vec<PathBuf> = {
        let mut paths = Vec::new();
        if let Some(p) = elf_path {
            paths.push(p.to_path_buf());
        }
        if let Some(ref p) = options.bootrom {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.boot_flash {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.dtb {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.initrd {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.kernel {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.disk {
            paths.push(p.clone());
        }
        if let Some(ref p) = options.replay_inputs {
            paths.push(p.clone());
        }
        paths
    };
    if !cli_forbidden_inputs.is_empty() {
        let input_paths: Vec<&std::path::Path> = cli_forbidden_inputs
            .iter()
            .map(std::path::PathBuf::as_path)
            .collect();
        if let Some(ref record_path) = options.record_inputs {
            check_record_path_no_alias(record_path, &input_paths).map_err(|e| e.to_string())?;
        }
    }
    if let Some(ref trace_path) = options.trace_mmio {
        let mut trace_forbidden = cli_forbidden_inputs.clone();
        if let Some(ref checkpoint_path) = options.checkpoint_out {
            trace_forbidden.push(checkpoint_path.clone());
        }
        let trace_paths: Vec<&std::path::Path> = trace_forbidden
            .iter()
            .map(std::path::PathBuf::as_path)
            .collect();
        check_output_path_no_alias("--trace-mmio", trace_path, &trace_paths)
            .map_err(|e| e.to_string())?;
    }
    if let (Some(ref record_path), Some(ref trace_path)) =
        (&options.record_inputs, &options.trace_mmio)
    {
        check_output_path_no_alias("--trace-mmio", trace_path, &[record_path.as_path()])
            .map_err(|e| e.to_string())?;
    }
    let checkpoint_forbidden: Vec<PathBuf> = {
        let mut paths = cli_forbidden_inputs.clone();
        for path in [
            &options.record_inputs,
            &options.trace_mmio,
            &options.log_commits,
            &options.signature,
            &options.fast_path_stats,
        ]
        .into_iter()
        .flatten()
        {
            paths.push(path.clone());
        }
        paths
    };
    if let Some(ref checkpoint_path) = options.checkpoint_out {
        let refs: Vec<&std::path::Path> = checkpoint_forbidden
            .iter()
            .map(std::path::PathBuf::as_path)
            .collect();
        check_output_path_no_alias("--checkpoint-out", checkpoint_path, &refs)
            .map_err(|e| e.to_string())?;
    }
    let has_boot_options = options.ram_size.is_some()
        || options.dtb.is_some()
        || options.kernel.is_some()
        || options.initrd.is_some()
        || options.console
        || options.raw
        || options.disk.is_some();

    if options.board == BoardArg::RuscvVirt
        && options.transport == TransportArg::Native
        && !has_boot_options
        && !options.rvv
        && options.vlen == RVV_DEFAULT_VLEN
        && options.max_paging.is_none()
        && options.pmp_entries.is_none()
        && options.pointer_masking.is_none()
        && options.svinval.is_none()
        && options.svnapot.is_none()
        && options.svade.is_none()
        && options.svadu.is_none()
        && options.ssstateen.is_none()
        && options.sscofpmf.is_none()
        && options.hypervisor.is_none()
        && options.aia == AiaMode::None
        && options.aia_guests == 0
        && options.fast_path_stats.is_none()
        && options.trace_mmio.is_none()
        && options.trace_mmio_filter.is_none()
        && !options.warn_mmio
        && options.cpus == 1
        && options.smp_slice.is_none()
        && options.boot_a2.is_none()
        && !options.fw_dynamic_info
        && options.record_inputs.is_none()
        && options.replay_inputs.is_none()
        && options.checkpoint_out.is_none()
    {
        let path =
            elf_path.ok_or_else(|| "ELF_FILE is required for --board ruscv-virt".to_string())?;
        return std::fs::read(path)
            .map_err(|e| ExecutorError::ElfLoadError(ElfError::IoError(e.to_string())))
            .and_then(|elf_data| match options.rbb_port {
                Some(port) => load_and_run_with_debug_isa(
                    &elf_data,
                    options.max_cycles,
                    options.tohost,
                    options.log_commits.as_deref(),
                    options.verbose,
                    RemoteBitbangConfig::listen(port).halted(options.halted),
                    options.isa,
                ),
                None => load_and_run_with_isa(
                    &elf_data,
                    options.max_cycles,
                    options.tohost,
                    options.log_commits.as_deref(),
                    options.verbose,
                    options.isa,
                ),
            })
            .map(CliRunOutput::plain)
            .map_err(|e| format!("Execution failed: {}", e));
    }

    let mut config = MachineConfig::new(PlatformKind::Native);
    if options.board == BoardArg::RuscvRefSoc {
        let rom_path = options
            .bootrom
            .as_ref()
            .ok_or_else(|| "--board ruscv-ref-soc requires --bootrom <FILE>".to_string())?;
        let rom_bytes = std::fs::read(rom_path)
            .map_err(|e| format!("Failed to read --bootrom '{}': {e}", rom_path.display()))?;
        if rom_bytes.len() > REF_SOC_BOOT_ROM_SIZE {
            return Err(format!(
                "BootRom '{}' size {} bytes exceeds {REF_SOC_BOOT_ROM_SIZE}-byte window",
                rom_path.display(),
                rom_bytes.len()
            ));
        }
        let flash_bytes = match options.boot_flash {
            Some(ref flash_path) => {
                let bytes = std::fs::read(flash_path).map_err(|e| {
                    format!(
                        "Failed to read --boot-flash '{}': {e}",
                        flash_path.display()
                    )
                })?;
                if bytes.len() > REF_SOC_BOOT_FLASH_SIZE {
                    return Err(format!(
                        "BootFlash '{}' size {} bytes exceeds {REF_SOC_BOOT_FLASH_SIZE}-byte window",
                        flash_path.display(),
                        bytes.len()
                    ));
                }
                Some(Arc::from(bytes))
            }
            None => None,
        };
        let board_desc =
            BoardDescriptor::ruscv_ref_soc(Arc::from(rom_bytes), flash_bytes, options.boot_straps)?;
        config = config.with_board(board_desc);
    }
    config.isa = options.isa;
    config.max_paging_mode = options.max_paging;
    config.pmp_entries = options.pmp_entries;
    config.pointer_masking = options.pointer_masking;
    config.svinval = options.svinval;
    config.svnapot = options.svnapot;
    config.svade = options.svade;
    config.svadu = options.svadu;
    config.ssstateen = options.ssstateen;
    config.sscofpmf = options.sscofpmf;
    config.hypervisor = options.hypervisor;
    config.aia = options.aia;
    config.geilen = options.aia_guests;
    if options.isa.has_rva23_vector() {
        if options.vlen != RVV_DEFAULT_VLEN {
            config = config
                .with_rvv_with_features(options.vlen, RvvFeatures::RVA23)
                .map_err(|e| format!("Invalid RVV configuration: {e}"))?;
        }
    } else if options.rvv {
        config = config
            .with_rvv_with_features(options.vlen, options.rvv_features)
            .map_err(|e| format!("Invalid RVV configuration: {e}"))?;
    }
    config.verbose = options.verbose;
    config.tohost_override = options.tohost;
    config.warn_mmio = options.warn_mmio;
    config.num_harts = options.cpus;
    if let Some(turns) = options.smp_slice {
        let nz = std::num::NonZeroU64::new(turns)
            .ok_or_else(|| "Invalid --smp-slice '0': must be >= 1".to_string())?;
        config = config.with_smp_slice_turns(nz);
    }
    config.boot_a2 = options.boot_a2;
    config.record_inputs = options.record_inputs;
    config.record_forbidden_inputs = cli_forbidden_inputs;
    config.replay_inputs = options.replay_inputs;
    let trace_sink = if let Some(ref trace_path) = options.trace_mmio {
        let trace_filter = match options.trace_mmio_filter.as_deref() {
            Some(spec) => MmioTraceFilter::parse(spec)
                .map_err(|e| format!("invalid --trace-mmio-filter: {e}"))?,
            None => MmioTraceFilter::All,
        };
        let mut input_paths: Vec<&std::path::Path> = config
            .record_forbidden_inputs
            .iter()
            .map(std::path::PathBuf::as_path)
            .collect();
        if let Some(ref record_path) = config.record_inputs {
            input_paths.push(record_path.as_path());
        }
        let file = open_output_file_no_alias("--trace-mmio", trace_path, &input_paths)
            .map_err(|e| e.to_string())?;
        config.record_forbidden_inputs.push(trace_path.clone());
        let sink = Arc::new(FileMmioTraceSink::from_file(file, trace_filter));
        config.mmio_trace = Some(sink.clone());
        Some((trace_path.clone(), sink))
    } else {
        if options.trace_mmio_filter.is_some() {
            return Err("--trace-mmio-filter requires --trace-mmio".to_string());
        }
        None
    };
    config.uart_output = Some(host_uart_output(options.console));
    if options.transport == TransportArg::Tlm {
        config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        config.dmi = options.direct_mem;
        config.quantum = options.quantum;
    }
    if let Some(disk_path) = options.disk {
        if options.verbose {
            eprintln!(
                "[DEBUG] Attaching virtio-blk disk '{}' (read_only={})",
                disk_path.display(),
                options.disk_ro
            );
        }
        config.virtio_blk = Some(VirtioBlkConfig {
            backend: VirtioBlkBackend::File(disk_path),
            read_only: options.disk_ro,
        });
    }

    let image = Arc::new(match elf_path {
        Some(path) => {
            let file_bytes =
                std::fs::read(path).map_err(|e| format!("Failed to read input image: {e}"))?;
            if options.raw {
                let base = options.load_addr.unwrap_or(REF_SOC_RAM_BASE);
                LoadImage::from_raw_binary(base, base, &file_bytes)
                    .map_err(|e| format!("Failed to load raw binary: {e}"))?
            } else {
                LoadImage::parse(&file_bytes)
                    .map_err(|e| format!("Failed to parse ELF file: {e}"))?
            }
        }
        None => LoadImage::empty_at(REF_SOC_RAM_BASE),
    });

    if options.board == BoardArg::RuscvRefSoc
        || options.ram_size.is_some()
        || options.dtb.is_some()
        || options.kernel.is_some()
        || options.initrd.is_some()
        || options.raw
        || options.fw_dynamic_info
    {
        let ram_base = config
            .board
            .fixed_ram_base()
            .unwrap_or_else(|| image.base_addr());
        let default_os_ram = (128usize * 1024 * 1024).max(image.memory_size());
        let ram_size = match options.ram_size {
            Some(explicit) => explicit,
            None => default_os_ram,
        };
        config.ram_size_override = Some(ram_size);
        let ram_end = ram_base
            .checked_add(ram_size as u64)
            .ok_or_else(|| "RAM window overflows 64-bit address space".to_string())?;

        let mut high_cursor = ram_end;
        if let Some(dtb_path) = options.dtb {
            let dtb_bytes = std::fs::read(&dtb_path)
                .map_err(|e| format!("Failed to read DTB '{}': {e}", dtb_path.display()))?;
            let dtb_addr = match options.dtb_addr {
                Some(addr) => addr,
                None => default_high_blob_addr(ram_base, high_cursor, dtb_bytes.len())
                    .ok_or_else(|| "DTB does not fit in guest RAM".to_string())?,
            };
            high_cursor = high_cursor.min(dtb_addr);
            if options.verbose {
                eprintln!(
                    "[DEBUG] Loading DTB '{}' ({} bytes) at 0x{:016x}",
                    dtb_path.display(),
                    dtb_bytes.len(),
                    dtb_addr
                );
            }
            config.boot_blobs.push(BootBlob {
                paddr: dtb_addr,
                bytes: dtb_bytes,
            });
            config.boot_regs = Some(BootRegs {
                a0: 0,
                a1: dtb_addr,
            });
        }
        if let Some(initrd_path) = options.initrd {
            let initrd_bytes = std::fs::read(&initrd_path)
                .map_err(|e| format!("Failed to read initrd '{}': {e}", initrd_path.display()))?;
            let initrd_addr = match options.initrd_addr {
                Some(addr) => addr,
                None => default_high_blob_addr(ram_base, high_cursor, initrd_bytes.len())
                    .ok_or_else(|| "initrd does not fit in guest RAM".to_string())?,
            };
            if options.verbose {
                eprintln!(
                    "[DEBUG] Loading initrd '{}' ({} bytes) at 0x{:016x}",
                    initrd_path.display(),
                    initrd_bytes.len(),
                    initrd_addr
                );
            }
            config.boot_blobs.push(BootBlob {
                paddr: initrd_addr,
                bytes: initrd_bytes,
            });
        }
        if let Some(kernel_path) = options.kernel {
            let kernel_bytes = std::fs::read(&kernel_path)
                .map_err(|e| format!("Failed to read kernel '{}': {e}", kernel_path.display()))?;
            let kernel_addr = options
                .kernel_addr
                .unwrap_or_else(|| ram_base.saturating_add(0x0020_0000));
            if options.verbose {
                eprintln!(
                    "[DEBUG] Loading kernel '{}' ({} bytes) at 0x{:016x}",
                    kernel_path.display(),
                    kernel_bytes.len(),
                    kernel_addr
                );
            }
            config.boot_blobs.push(BootBlob {
                paddr: kernel_addr,
                bytes: kernel_bytes,
            });
        }
        if options.fw_dynamic_info {
            let next_addr = options
                .kernel_addr
                .unwrap_or_else(|| ram_base.saturating_add(0x0020_0000));
            let info = FwDynamicInfo::new_supervisor(next_addr);
            let info_bytes = info.to_bytes();
            let info_addr = match options.boot_a2 {
                Some(addr) => addr,
                None => {
                    let mut occupied: Vec<(u64, u64)> = Vec::new();
                    for seg in image.segments() {
                        let seg_len = seg.file_bytes.len().saturating_add(seg.zero_fill) as u64;
                        if seg_len > 0 {
                            let end = seg.guest_address.saturating_add(seg_len);
                            occupied.push((seg.guest_address, end));
                        }
                    }
                    for blob in &config.boot_blobs {
                        if !blob.bytes.is_empty() {
                            let end = blob.paddr.saturating_add(blob.bytes.len() as u64);
                            occupied.push((blob.paddr, end));
                        }
                    }
                    default_free_high_blob_addr(ram_base, ram_end, info_bytes.len(), &occupied)
                        .ok_or_else(|| "fw_dynamic_info does not fit in guest RAM".to_string())?
                }
            };
            if options.verbose {
                eprintln!(
                    "[DEBUG] Loading OpenSBI fw_dynamic_info (48 bytes, next_addr=0x{:016x}) at 0x{:016x}",
                    next_addr, info_addr
                );
            }
            config.boot_blobs.push(info.into_boot_blob(info_addr));
            config.boot_a2 = Some(info_addr);
        }
    }

    let uart_rx = options.console.then(spawn_console_uart_rx);

    let debug = options
        .rbb_port
        .map(|port| RemoteBitbangConfig::listen(port).halted(options.halted));
    let checkpoint_request = options.checkpoint_trigger.map(CheckpointRequest::new);
    let run_result = if let Some(request) = checkpoint_request {
        load_and_run_image_with_checkpoint(
            image,
            config,
            request,
            options.max_cycles,
            options.tohost,
            options.log_commits,
            options.verbose,
            uart_rx,
            options.fast_path_stats,
        )
        .map(|(result, outcome)| (result, Some(outcome)))
    } else {
        load_and_run_image_with_config_and_stats(
            image,
            config,
            options.max_cycles,
            options.tohost,
            options.log_commits,
            options.verbose,
            debug,
            uart_rx,
            options.fast_path_stats,
        )
        .map(|result| (result, None))
    };
    let trace_err = trace_sink.and_then(|(trace_path, sink)| {
        sink.finish().err().map(|e| {
            format!(
                "Failed to write MMIO trace file '{}': {e}",
                trace_path.display()
            )
        })
    });
    match (run_result, trace_err) {
        (Ok((result, outcome)), None) => {
            if let (Some(checkpoint_path), Some(outcome)) =
                (options.checkpoint_out.as_ref(), outcome.as_ref())
            {
                if let Some(bytes) = outcome.checkpoint_bytes.as_ref() {
                    let refs: Vec<&std::path::Path> = checkpoint_forbidden
                        .iter()
                        .map(std::path::PathBuf::as_path)
                        .collect();
                    check_output_path_no_alias("--checkpoint-out", checkpoint_path, &refs)
                        .map_err(|e| e.to_string())?;
                    write_checkpoint_atomically(checkpoint_path, bytes).map_err(|e| {
                        format!(
                            "Failed to write checkpoint '{}': {e}",
                            checkpoint_path.display()
                        )
                    })?;
                }
            }
            Ok(CliRunOutput {
                result,
                checkpoint_outcome: outcome,
                checkpoint_requested: options.checkpoint_out.is_some(),
                checkpoint_out: options.checkpoint_out,
                restore_in: None,
            })
        }
        (Ok(_), Some(err)) => Err(err),
        (Err(e), Some(err)) => Err(format!("Execution failed: {e}; {err}")),
        (Err(e), None) => Err(format!("Execution failed: {e}")),
    }
}

/// Whether the run is reported as `Status:     SUCCESS`.
fn is_success(result: &ExecutionResult) -> bool {
    !result.timed_out && result.exit_code == 0 && result.error.is_none()
}

/// Map a run result to the host process exit status.
///
/// The process status is zero exactly when the run is reported as SUCCESS.
/// A host keeps only the low 8 bits of the status, so a failing 32-bit guest
/// code whose low byte is zero (for example `0x10000400`) would otherwise exit
/// 0. Such codes, and failures that retain a zero guest code (a reporting
/// error), exit 1; any other failing code keeps its low byte. The full guest
/// code is still printed on the `Exit Code:` line.
fn process_exit_code(result: &ExecutionResult) -> i32 {
    if is_success(result) {
        return 0;
    }
    match result.exit_code & 0xff {
        0 => 1,
        low => low as i32,
    }
}

fn format_signature_hex(bytes: &[u8], granularity: usize) -> Result<String, String> {
    if !matches!(granularity, 1 | 2 | 4 | 8 | 16) {
        return Err(format!(
            "Invalid signature granularity '{granularity}': expected 1, 2, 4, 8, or 16"
        ));
    }
    if !bytes.len().is_multiple_of(granularity) {
        return Err(format!(
            "Signature size ({} bytes) is not a multiple of granularity ({granularity} bytes)",
            bytes.len()
        ));
    }
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2 + bytes.len() / granularity);
    for chunk in bytes.chunks_exact(granularity) {
        for &b in chunk.iter().rev() {
            let _ = write!(out, "{b:02x}");
        }
        out.push('\n');
    }
    Ok(out)
}

fn write_signature_file(
    path: &std::path::Path,
    bytes: &[u8],
    granularity: usize,
) -> Result<(), String> {
    let text = format_signature_hex(bytes, granularity)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create signature parent dir '{}': {e}",
                parent.display()
            )
        })?;
    }
    std::fs::write(path, text)
        .map_err(|e| format!("Failed to write signature file '{}': {e}", path.display()))
}

fn print_result(result: &ExecutionResult) {
    println!();
    println!("========== Execution Result ==========");
    println!("Exit Code:  {}", result.exit_code);
    println!("Cycles:     {}", result.cycles);
    println!("Final PC:   0x{:016x}", result.final_pc);

    if result.timed_out {
        println!("Status:     TIMEOUT");
    } else if is_success(result) {
        println!("Status:     SUCCESS");
    } else {
        println!("Status:     FAILED");
    }

    if let Some(ref error) = result.error {
        println!("Error:      {}", error);
    }

    // quantum D10: one line, only when a quantum was selected, so a run with
    // the quantum off keeps byte-identical stdout.
    if let Some(line) = quantum_report_line(&result.quantum) {
        println!("{line}");
    }

    if let Some(addr) = result.signature_addr {
        println!(
            "Signature:  0x{:016x} ({} bytes)",
            addr,
            result.signature_data.as_ref().map(|d| d.len()).unwrap_or(0)
        );
    }

    println!("=====================================");
}

/// Writes a checkpoint so that a failure never leaves a partial file at
/// `path` (ADR-0007 §9): the bytes go to a sibling temporary file, which is
/// synced and then renamed over `path`. The temporary file is removed on
/// failure. Renaming replaces the directory entry, so even a symlink or hard
/// link at `path` cannot cause an input artifact to be overwritten.
fn write_checkpoint_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name"))?;
    // Find a temporary name this call creates itself (`create_new`), retrying
    // on collision, so cleanup can never remove a file owned by someone else.
    let mut created = None;
    for attempt in 0u32..64 {
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(file_name);
        tmp_name.push(format!(".tmp-{}-{attempt}", std::process::id()));
        let tmp_path = parent.join(tmp_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let (tmp_path, mut file) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temporary checkpoint name",
        )
    })?;
    let result = (|| {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)
    })();
    if result.is_err() {
        // Only the temporary file this call created is removed.
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// quantum D10: the single `Quantum:` report line, or `None` when the run has
/// no quantum fact so the stdout stays byte-identical.
fn quantum_report_line(quantum: &Option<ruscv_sim::machine::QuantumFacts>) -> Option<String> {
    quantum.as_ref().map(|quantum| {
        format!(
            "Quantum:    {} ticks, {} syncs, latency bound {} ticks{}",
            quantum.ticks,
            quantum.syncs,
            quantum.interrupt_latency_bound_ticks,
            if quantum.reduced_accuracy {
                " (reduced accuracy)"
            } else {
                ""
            }
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_write_leaves_no_partial_or_temp_file_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        // The destination is a non-empty directory, so the final rename fails
        // after the bytes were written to the temporary sibling.
        let dest = dir.path().join("ckpt");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), b"x").unwrap();
        assert!(write_checkpoint_atomically(&dest, b"checkpoint-bytes").is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("ckpt")]);
        assert_eq!(std::fs::read(dest.join("keep")).unwrap(), b"x");
    }

    #[test]
    fn checkpoint_write_never_removes_a_colliding_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("ckpt");
        let pid = std::process::id();
        // Someone else already owns candidate temporary names (both the bare
        // `.ckpt.tmp-<pid>` and the first numbered one).
        let foreign: Vec<String> = vec![format!(".ckpt.tmp-{pid}"), format!(".ckpt.tmp-{pid}-0")];
        for name in &foreign {
            std::fs::write(dir.path().join(name), b"foreign").unwrap();
        }
        // Make the write fail after a temporary file is created, so cleanup runs.
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), b"x").unwrap();
        assert!(write_checkpoint_atomically(&dest, b"checkpoint-bytes").is_err());
        for name in &foreign {
            assert_eq!(
                std::fs::read(dir.path().join(name)).unwrap(),
                b"foreign",
                "{name}"
            );
        }
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut expected = foreign.clone();
        expected.push("ckpt".into());
        expected.sort();
        assert_eq!(names, expected);
    }

    #[test]
    fn checkpoint_write_replaces_existing_file_only_when_complete() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("ckpt");
        std::fs::write(&dest, b"old").unwrap();
        write_checkpoint_atomically(&dest, b"new-checkpoint").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new-checkpoint");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn result(exit_code: u32, timed_out: bool, error: Option<&str>) -> ExecutionResult {
        ExecutionResult {
            exit_code,
            timed_out,
            error: error.map(str::to_string),
            ..ExecutionResult::default()
        }
    }

    // quantum D10: the `Quantum:` line exists only when the run has a
    // quantum fact, and it reports the selected facts exactly.
    #[test]
    fn no_quantum_line_is_reported_when_the_fact_is_absent() {
        assert_eq!(quantum_report_line(&None), None);
        assert_eq!(quantum_report_line(&result(0, false, None).quantum), None);
    }

    #[test]
    fn the_quantum_line_reports_the_selected_facts() {
        let facts = ruscv_sim::machine::QuantumFacts {
            ticks: 1024,
            interrupt_latency_bound_ticks: 1041,
            reduced_accuracy: true,
            syncs: 3,
            reached: true,
        };
        let line = quantum_report_line(&Some(facts)).expect("a quantum fact must print");
        assert!(line.starts_with("Quantum:    "), "{line}");
        assert!(line.contains("1024 ticks"), "{line}");
        assert!(line.contains("3 syncs"), "{line}");
        assert!(line.contains("1041 ticks"), "{line}");
        assert!(line.contains("reduced accuracy"), "{line}");
        let precise = ruscv_sim::machine::QuantumFacts {
            ticks: 1,
            interrupt_latency_bound_ticks: 0,
            reduced_accuracy: false,
            syncs: 2,
            reached: true,
        };
        let line = quantum_report_line(&Some(precise)).expect("a quantum fact must print");
        assert!(!line.contains("reduced accuracy"), "{line}");
    }

    // quantum D2: the option is documented with its TLM requirement, so
    // `run --help` is the discoverable statement of the refusal below.
    #[test]
    fn the_run_help_documents_the_quantum_option() {
        use clap::CommandFactory;
        let mut command = Args::command();
        let help = command
            .find_subcommand_mut("run")
            .expect("run subcommand")
            .render_long_help()
            .to_string();
        assert!(help.contains("--quantum <TICKS>"), "{help}");
        assert!(help.contains("Requires `--transport tlm`"), "{help}");
    }

    #[test]
    fn the_run_help_documents_the_rvv_and_vlen_options() {
        use clap::CommandFactory;
        let mut command = Args::command();
        let help = command
            .find_subcommand_mut("run")
            .expect("run subcommand")
            .render_long_help()
            .to_string();
        assert!(help.contains("--rvv"), "{help}");
        assert!(help.contains("--vlen <BITS>"), "{help}");
        assert!(help.contains("--zvbb"), "{help}");
        assert!(help.contains("--zvfhmin"), "{help}");
        assert!(help.contains("Requires `--rvv`"), "{help}");
        assert!(help.contains("--signature <FILE>"), "{help}");
        assert!(help.contains("--signature-granularity <BYTES>"), "{help}");
        assert!(help.contains("--ssstateen"), "{help}");
        assert!(help.contains("--sscofpmf"), "{help}");
        assert!(help.contains("--hypervisor"), "{help}");
        assert!(help.contains("--fast-path-stats <FILE>"), "{help}");
    }

    #[test]
    fn format_signature_hex_matches_sail_endianness_and_granularity() {
        let bytes = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xbe, 0xba, 0xfe, 0xca, 0xef, 0xbe,
            0xad, 0xde,
        ];
        assert_eq!(
            format_signature_hex(&bytes, 8).unwrap(),
            "1122334455667788\ndeadbeefcafebabe\n"
        );
        assert_eq!(
            format_signature_hex(&bytes, 4).unwrap(),
            "55667788\n11223344\ncafebabe\ndeadbeef\n"
        );
        assert_eq!(
            format_signature_hex(&bytes, 16).unwrap(),
            "deadbeefcafebabe1122334455667788\n"
        );
        assert!(format_signature_hex(&bytes[..3], 8).is_err());
        assert!(format_signature_hex(&bytes, 3).is_err());
    }

    #[test]
    fn only_success_exits_zero() {
        assert_eq!(process_exit_code(&result(0, false, None)), 0);
        assert_eq!(process_exit_code(&result(0, false, Some("log"))), 1);
        assert_eq!(process_exit_code(&result(1, true, Some("Timeout"))), 1);
    }

    #[test]
    fn failing_code_with_zero_low_byte_exits_nonzero() {
        for code in [0x100, 0x400, 0x1000_0400, 0xffff_ff00] {
            assert!(!is_success(&result(code, false, None)));
            assert_eq!(
                process_exit_code(&result(code, false, None)),
                1,
                "{code:#x}"
            );
        }
    }

    #[test]
    fn failing_code_keeps_nonzero_low_byte() {
        assert_eq!(process_exit_code(&result(3, false, None)), 3);
        assert_eq!(process_exit_code(&result(0xff, false, None)), 0xff);
        assert_eq!(process_exit_code(&result(0x1234_5605, false, None)), 5);
    }

    #[test]
    fn default_high_blob_addr_always_aligns_down_to_4k_within_ram() {
        let ram_base = 0x8000_0000u64;
        // Unaligned RAM size (0x800001): DTB must still land on a 4 KiB boundary.
        let unaligned_end = ram_base + 0x0080_0001;
        let dtb = default_high_blob_addr(ram_base, unaligned_end, 0x234).expect("dtb fits");
        assert_eq!(dtb & 0xFFF, 0, "dtb addr must be 4 KiB aligned: {dtb:#x}");
        assert!(dtb >= ram_base && dtb + 0x234 <= unaligned_end);

        // Unaligned explicit DTB address propagates as high_cursor to initrd:
        // default initrd address must still be 4 KiB aligned and not overlap DTB.
        let explicit_unaligned_dtb = ram_base + 0x007F_F123;
        let initrd =
            default_high_blob_addr(ram_base, explicit_unaligned_dtb, 0x5678).expect("initrd fits");
        assert_eq!(
            initrd & 0xFFF,
            0,
            "initrd addr must be 4 KiB aligned: {initrd:#x}"
        );
        assert!(initrd >= ram_base && initrd + 0x5678 <= explicit_unaligned_dtb);

        // Rejects blobs that would align down below ram_base.
        assert_eq!(
            default_high_blob_addr(ram_base, ram_base + 0x100, 0x200),
            None
        );
    }
}
