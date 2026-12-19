//! N=1 composition and explicit lifecycle, separate from Runner budgets/results.
//! Shared and exclusive ownership adapters use the same composition/turn path.
//! Returned boundary receipts
//! keep accepted control/observation work admitted until consumed (dropped).
mod admission;
mod debug_hub;
mod host_memory;
mod host_port;
mod inbound;
mod owned;
mod platform;
mod replay;
mod smp;
use debug_hub::DebugHub;
pub(crate) use owned::OwnedMachine;
#[cfg(test)]
pub(crate) use owned::SignalOperation;
pub use replay::{
    check_output_path_no_alias, check_record_path_no_alias, open_output_file_no_alias, ReplayEvent,
    ReplayHeader, ReplayPayload, REPLAY_FORMAT_VERSION, REPLAY_SOURCE_EXTERNAL_IRQ,
    REPLAY_SOURCE_FROMHOST, REPLAY_SOURCE_UART_RX,
};

use crate::blocking::{DeviceTargets, TickPeriod, Transport};
use crate::core::observation::{HartTransition, ObservationSink};
use crate::core::{CoreState, RiscvCore, StepOutcome};
use crate::elf::LoadImage;
pub use crate::isa::{InvalidPmpEntriesError, IsaProfile, MaxPagingMode, PmpEntries};
pub use crate::memory::MAX_SMP_HARTS;
use crate::memory::{MemoryError, MemoryInterface};
use crate::peripherals::uart16550::UartInspection;
use crate::physical::PhysicalBackendError;
pub use crate::platform::{
    BoardDescriptor, HartControlAction, MmioTraceSink, PlatformEvent, ResetKind,
    SecondaryHartResetPolicy,
};
use admission::{lock, Admission, Gate, Lease};
pub use admission::{Lifecycle, WorkCounts};
use host_memory::HostMemory;
use platform::{Platform, SharedMemory};
use std::num::NonZeroU64;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformKind {
    Native,
    Flat,
}

/// A physical-memory blob installed into guest RAM on every Platform build and
/// reset (e.g. DTB, raw kernel payload, or `initrd`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootBlob {
    /// Physical address inside the guest-RAM window.
    pub paddr: u64,
    /// Bytes to place at `paddr`.
    pub bytes: Vec<u8>,
}

/// Initial RISC-V boot handoff registers applied on install and `fresh_reset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRegs {
    /// Initial `a0` (`x10`): boot hart ID (typically `0`; overridden to `mhartid` when `num_harts > 1`).
    pub a0: u64,
    /// Initial `a1` (`x11`): physical address of the flattened device tree (DTB).
    pub a1: u64,
}

/// OpenSBI `fw_dynamic_info` magic (`"OSBI"`, little-endian).
pub const OPENSBI_FW_DYNAMIC_INFO_MAGIC: u64 = 0x4942_534f;
/// OpenSBI `fw_dynamic_info` struct version 2.
pub const OPENSBI_FW_DYNAMIC_INFO_VERSION: u64 = 2;

/// 48-byte little-endian OpenSBI v1.9 `struct fw_dynamic_info` handoff payload
/// passed via `a2` when booting `fw_dynamic.bin` (ADR-0006 §3.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FwDynamicInfo {
    /// Next-stage entry physical address (e.g. Linux `Image` at `0x8020_0000`).
    pub next_addr: u64,
    /// Next-stage privilege mode (`0` = U, `1` = S, `3` = M).
    pub next_mode: u64,
    /// OpenSBI `options` bitmask (typically `0`).
    pub options: u64,
    /// Preferred boot hart ID (typically `0`).
    pub boot_hart: u64,
}

impl FwDynamicInfo {
    /// Default S-mode handoff targeting `next_addr` on boot hart `0`.
    pub const fn new_supervisor(next_addr: u64) -> Self {
        Self {
            next_addr,
            next_mode: 1,
            options: 0,
            boot_hart: 0,
        }
    }

    /// Encodes the 48-byte little-endian `struct fw_dynamic_info`.
    pub const fn to_bytes(self) -> [u8; 48] {
        let mut out = [0u8; 48];
        let words = [
            OPENSBI_FW_DYNAMIC_INFO_MAGIC,
            OPENSBI_FW_DYNAMIC_INFO_VERSION,
            self.next_addr,
            self.next_mode,
            self.options,
            self.boot_hart,
        ];
        let mut i = 0;
        while i < 6 {
            let b = words[i].to_le_bytes();
            let base = i * 8;
            out[base] = b[0];
            out[base + 1] = b[1];
            out[base + 2] = b[2];
            out[base + 3] = b[3];
            out[base + 4] = b[4];
            out[base + 5] = b[5];
            out[base + 6] = b[6];
            out[base + 7] = b[7];
            i += 1;
        }
        out
    }

    /// Wraps this struct as a [`BootBlob`] loaded at `paddr`.
    pub fn into_boot_blob(self, paddr: u64) -> BootBlob {
        BootBlob {
            paddr,
            bytes: self.to_bytes().to_vec(),
        }
    }
}

/// Per-hart scheduling lifecycle state (ADR-0006 §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HartLifecycle {
    #[default]
    Running,
    Parked,
}

/// Per-hart slot owned by [`Machine`] (ADR-0006 §2.2).
pub struct HartSlot {
    pub(crate) core: RiscvCore,
    pub(crate) lifecycle: HartLifecycle,
    pub(crate) reset_pc: u64,
    pub(crate) completed_turns: u64,
    pub(crate) retired_instructions: u64,
    /// Authoritative DM `haltreq` latch mirrored from `DebugModule` so warm
    /// watchdog resets and parked-hart releases never lose a halt request
    /// without locking `debug.dm` during a turn.
    pub(crate) dm_haltreq: bool,
}

/// Backing storage for an optional VirtIO-MMIO block device (`virtio-blk`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtioBlkBackend {
    /// In-memory disk image bytes (restored to initial contents on `fresh_reset`).
    Memory(Vec<u8>),
    /// Persistent host disk image file path (flushed on `VIRTIO_BLK_T_FLUSH`).
    File(std::path::PathBuf),
}

/// Configuration for the optional native Platform VirtIO-MMIO block device
/// mapped at `0x1000_1000` (PLIC source `8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtioBlkConfig {
    pub backend: VirtioBlkBackend,
    pub read_only: bool,
}

/// Static topology is restricted to the existing native bus or flat RAM.
/// Callbacks are synchronous host connections, not asynchronous transports.
#[derive(Clone)]
pub struct MachineConfig {
    pub platform: PlatformKind,
    /// Machine-owned ISA profile; the Hart applies it at construction.
    pub isa: IsaProfile,
    /// Guest-RAM transport selection (dev-plan D2).
    ///
    /// [`Transport::Native`] keeps the existing `SimpleMemory` route and is the
    /// default.  [`Transport::Tlm`] shares a caller-supplied blocking target and
    /// requires [`PlatformKind::Native`].
    pub transport: Transport,
    /// Direct-memory selection for the selected guest-RAM target
    /// (direct-memory D2).
    ///
    /// The default is `false`, which keeps the blocking route exactly as it was:
    /// the adapter issues no direct-memory query and ignores every
    /// `dmi_allowed` hint.  `true` requires a [`Transport::Tlm`] selection;
    /// [`MachineError::UnsupportedTransport`] reports a native combination.
    pub dmi: bool,
    /// The temporal-coupling quantum in Platform ticks (quantum D2).
    ///
    /// Zero (the default) is off: every turn advances committed time directly
    /// on exactly the pre-quantum path.  A non-zero selection lets the Hart
    /// lead committed time by a bounded local offset that synchronizes at the
    /// threshold and at the contract's forced points (quantum D3–D5).
    ///
    /// A non-zero value requires a [`Transport::Tlm`] selection and
    /// [`MachineError::Placement`] reports a bound that does not fit the
    /// declared tick period.
    pub quantum: u64,
    /// The Platform's device-target selection (device D2, htif D2).
    ///
    /// [`DeviceTargets::none`], the default, answers each device window with
    /// its in-tree target, so a run without a host device target is exactly
    /// today's run on either route.  Each window is selected independently, so
    /// a host UART target composes with the in-tree HTIF endpoint and the
    /// reverse.  A selection requires a [`Transport::Tlm`] route on
    /// [`PlatformKind::Native`]; [`MachineError::UnsupportedTransport`]
    /// reports the native route and a flat Platform, exactly as it reports the
    /// other mismatched combinations.  The field is public, so adding it breaks
    /// struct-literal construction by external code.
    pub devices: DeviceTargets,
    /// The declared Platform tick period (dev-plan D7).
    ///
    /// One tick is one virtual-time unit and one `mtime` unit.  A blocking
    /// target's annotated delays and its declared per-transaction maximum are
    /// converted under this period (ADR-0004 §5.2), so a host that declares a
    /// different unit gets the same conversion the response uses.  The default
    /// is 1 ns; the C ABI (unit U5) takes it from its create call.
    pub tick_period: TickPeriod,
    pub verbose: bool,
    /// Native guest/bus address; flat storage offset used only without ELF tohost.
    pub tohost_override: Option<u64>,
    pub uart_output: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    pub htif_write: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// Native guest/bus address; flat storage offset used only without ELF fromhost.
    pub fromhost_override: Option<u64>,
    /// Optional guest-RAM backing size override (`>= image.memory_size()`).
    pub ram_size_override: Option<usize>,
    /// Physical-memory boot blobs (DTB, raw payload, `initrd`) installed on build/reset.
    pub boot_blobs: Vec<BootBlob>,
    /// Optional RISC-V boot handoff registers (`a0`, `a1`) applied on install/reset.
    pub boot_regs: Option<BootRegs>,
    /// Optional VirtIO-MMIO block device attached at `0x1000_1000` (PLIC source `8`).
    pub virtio_blk: Option<VirtioBlkConfig>,
    /// Pluggable ISA/CSR extensions composed at Machine build time (ADR-0005 §2.1).
    pub extensions: Vec<Arc<dyn crate::ext::IsaExtension>>,
    /// Explicitly opts native-only composition into extensions whose declared worst-case
    /// transaction budget exceeds the bounded per-turn limit (`18` / `33`). Ignored on
    /// TLM/bounded routes, which always enforce the bounded limit (ADR-0005 §2.1.6).
    pub allow_unbounded_native_extensions: bool,
    /// Optional override for the highest hardware paging mode permitted in `satp.MODE`.
    /// When `None`, defaults to [`IsaProfile::default_max_paging_mode`] (`Sv57` for
    /// `Rva23Scalar`, `Rva23U64`, and `Rva23S64`; `Sv39` for legacy profiles).
    pub max_paging_mode: Option<MaxPagingMode>,
    /// Optional override for the configured hardware Physical Memory Protection (PMP)
    /// entry count (`Disabled` = 0, `Sixteen` = 16 entries at granularity `G = 0`).
    /// When `None`, defaults to [`IsaProfile::default_pmp_entries`] (`Sixteen` for
    /// `Rva23S64`, `Disabled` for all other profiles).
    pub pmp_entries: Option<PmpEntries>,
    /// Optional override for Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`). When `None`,
    /// defaults to [`IsaProfile::default_pointer_masking`] (`true` for `Rva23U64`
    /// and `Rva23S64`, `false` for all other profiles).
    pub pointer_masking: Option<bool>,
    /// Optional override for `Svinval` 1.0 (`sinval.vma`, `sfence.w.inval`,
    /// `sfence.inval.ir`). When `None`, defaults to [`IsaProfile::default_svinval`]
    /// (`true` for `Rva23S64`, `false` otherwise).
    pub svinval: Option<bool>,
    /// Optional override for `Svnapot` 1.0 (64 KiB contiguous NAPOT leaf PTEs).
    /// When `None`, defaults to [`IsaProfile::default_svnapot`] (`true` for
    /// `Rva23S64`, `false` otherwise).
    pub svnapot: Option<bool>,
    /// Override `Svade` A/D page faults (enabled by default only on `Rva23S64`).
    pub svade: Option<bool>,
    /// Override `Svadu` ADUE control (disabled by default).
    pub svadu: Option<bool>,
    /// Optional override for `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`).
    /// When `None`, defaults to [`IsaProfile::default_ssstateen`] (`true` for
    /// `Rva23S64`, `false` otherwise).
    pub ssstateen: Option<bool>,
    /// Optional override for `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`,
    /// `LCOFI`). When `None`, defaults to [`IsaProfile::default_sscofpmf`] (`true` for
    /// `Rva23S64`, `false` otherwise).
    pub sscofpmf: Option<bool>,
    /// Optional override for `H` (Hypervisor 1.0) virtualization state, `h*`/`vs*`
    /// CSRs, and traps. When `None`, defaults to [`IsaProfile::default_hypervisor`]
    /// (`true` for `Rva23S64`, `false` otherwise).
    pub hypervisor: Option<bool>,
    /// Declarative board descriptor (defaults to built-in `ruscv-virt`).
    ///
    /// Custom boards reject `Transport::Tlm` and `PlatformKind::Flat` with
    /// [`MachineError::UnsupportedTransport`] and disallow RAM/MMIO overlap.
    pub board: BoardDescriptor,
    /// Maximum consecutive device-only zero-wake idle jumps allowed in
    /// `settle_wait` before reporting `NoProgress` (or `DebugHalted` when
    /// Hart `0` is debug-halted). Defaults to `1`.
    pub max_consecutive_idle_jumps: NonZeroU64,
    /// Opt-in structured MMIO trace sink (disabled by default).
    pub mmio_trace: Option<Arc<dyn MmioTraceSink>>,
    /// Opt-in structured stderr warnings on unmapped/faulted MMIO accesses.
    pub warn_mmio: bool,
    /// Number of architectural harts (`1..=MAX_SMP_HARTS`, default `1`).
    pub num_harts: u32,
    /// Round-robin slice grant in completed guest turns when `num_harts > 1` (default `64`).
    pub smp_slice_turns: NonZeroU64,
    /// Optional `a2` (`x12`) boot handoff register (e.g. `fw_dynamic_info` address).
    pub boot_a2: Option<u64>,
    /// Reset lifecycle policy for secondary harts `1..num_harts`.
    pub secondary_hart_reset_policy: SecondaryHartResetPolicy,
    /// Optional deterministic input recording destination path (ADR-0006 §6.3.3).
    pub record_inputs: Option<std::path::PathBuf>,
    /// Additional input artifact paths that `--record-inputs` must refuse to alias/truncate.
    pub record_forbidden_inputs: Vec<std::path::PathBuf>,
    /// Optional deterministic input replay source path (ADR-0006 §6.3.3).
    pub replay_inputs: Option<std::path::PathBuf>,
}
impl MachineConfig {
    pub fn new(platform: PlatformKind) -> Self {
        Self {
            platform,
            // Machine composition default is `rv64imafdc` (contract D2).
            isa: IsaProfile::default(),
            transport: Transport::Native,
            dmi: false,
            quantum: 0,
            devices: DeviceTargets::none(),
            tick_period: TickPeriod::DEFAULT,
            verbose: false,
            tohost_override: None,
            uart_output: None,
            htif_write: None,
            fromhost_override: None,
            ram_size_override: None,
            boot_blobs: Vec::new(),
            boot_regs: None,
            virtio_blk: None,
            extensions: Vec::new(),
            allow_unbounded_native_extensions: false,
            max_paging_mode: None,
            pmp_entries: None,
            pointer_masking: None,
            svinval: None,
            svnapot: None,
            svade: None,
            svadu: None,
            ssstateen: None,
            sscofpmf: None,
            hypervisor: None,
            board: BoardDescriptor::ruscv_virt(),
            max_consecutive_idle_jumps: NonZeroU64::MIN,
            mmio_trace: None,
            warn_mmio: false,
            num_harts: 1,
            smp_slice_turns: NonZeroU64::new(64).expect("64 is non-zero"),
            boot_a2: None,
            secondary_hart_reset_policy: SecondaryHartResetPolicy::AllRunnableAtReset,
            record_inputs: None,
            record_forbidden_inputs: Vec::new(),
            replay_inputs: None,
        }
    }

    /// Configures deterministic input recording to `path` (native-only, no debugger/DMI).
    pub fn with_record_inputs(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.record_inputs = Some(path.into());
        self
    }

    /// Configures deterministic input replay from `path` (native-only, no debugger/DMI).
    pub fn with_replay_inputs(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.replay_inputs = Some(path.into());
        self
    }

    /// Returns `true` when either deterministic input recording or replay is configured.
    pub const fn has_replay_mode(&self) -> bool {
        self.record_inputs.is_some() || self.replay_inputs.is_some()
    }

    /// Configures the hart count (`1..=MAX_SMP_HARTS`).
    pub fn with_num_harts(mut self, num_harts: u32) -> Self {
        self.num_harts = num_harts;
        self
    }

    /// Configures the round-robin SMP slice length in completed guest turns.
    pub fn with_smp_slice_turns(mut self, turns: NonZeroU64) -> Self {
        self.smp_slice_turns = turns;
        self
    }

    /// Configures an optional `a2` (`x12`) boot handoff value.
    pub fn with_boot_a2(mut self, a2: Option<u64>) -> Self {
        self.boot_a2 = a2;
        self
    }

    /// Configures the reset lifecycle policy for secondary harts `1..num_harts`.
    pub fn with_secondary_hart_reset_policy(mut self, policy: SecondaryHartResetPolicy) -> Self {
        self.secondary_hart_reset_policy = policy;
        self
    }

    /// Selects a declarative [`BoardDescriptor`] (`ruscv-virt`, `ruscv-ref-soc`, or custom board).
    ///
    /// Applies the board's declared default `secondary_hart_reset_policy` when
    /// explicitly set (including built-in `ruscv-virt` and `ruscv-ref-soc`).
    pub fn with_board(mut self, board: BoardDescriptor) -> Self {
        if board.has_explicit_reset_policy() {
            self.secondary_hart_reset_policy = board.secondary_hart_reset_policy();
        }
        self.board = board;
        self
    }

    /// Sets the maximum consecutive device-only zero-wake idle jumps allowed
    /// before stopping with `NoProgress` (or `DebugHalted`).
    pub fn with_max_consecutive_idle_jumps(mut self, max: NonZeroU64) -> Self {
        self.max_consecutive_idle_jumps = max;
        self
    }

    /// Attaches an opt-in structured [`MmioTraceSink`].
    pub fn with_mmio_trace(mut self, sink: Arc<dyn MmioTraceSink>) -> Self {
        self.mmio_trace = Some(sink);
        self
    }

    /// Enables or disables structured stderr warnings for unmapped/faulted MMIO accesses.
    pub fn with_warn_mmio(mut self, enabled: bool) -> Self {
        self.warn_mmio = enabled;
        self
    }

    /// Sets an explicit maximum hardware paging mode (`Sv39`, `Sv48`, `Sv57`).
    pub fn with_max_paging_mode(mut self, mode: MaxPagingMode) -> Self {
        self.max_paging_mode = Some(mode);
        self
    }

    /// Sets the hardware PMP entry count (`Disabled` = 0, `Sixteen` = 16 at `G = 0`).
    pub fn with_pmp_entries(mut self, entries: PmpEntries) -> Self {
        self.pmp_entries = Some(entries);
        self
    }

    /// Explicitly enables or disables Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`).
    pub fn with_pointer_masking(mut self, enabled: bool) -> Self {
        self.pointer_masking = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Svinval` 1.0 (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`).
    pub fn with_svinval(mut self, enabled: bool) -> Self {
        self.svinval = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Svnapot` 1.0 (64 KiB contiguous NAPOT leaf PTEs).
    pub fn with_svnapot(mut self, enabled: bool) -> Self {
        self.svnapot = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Svade`. Enabling requires `Rva23S64` at install.
    pub fn with_svade(mut self, enabled: bool) -> Self {
        self.svade = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Svadu`. Enabling requires `Rva23S64` at install.
    pub fn with_svadu(mut self, enabled: bool) -> Self {
        self.svadu = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Smstateen`/`Ssstateen` 1.0 (`mstateen0..3`, `sstateen0..3`).
    pub fn with_ssstateen(mut self, enabled: bool) -> Self {
        self.ssstateen = Some(enabled);
        self
    }

    /// Explicitly enables or disables `Sscofpmf` 1.0 (`scountovf`, `mhpmevent*` `OF`/`xINH`, `LCOFI`).
    pub fn with_sscofpmf(mut self, enabled: bool) -> Self {
        self.sscofpmf = Some(enabled);
        self
    }

    /// Explicitly enables or disables `H` (Hypervisor 1.0).
    pub fn with_hypervisor(mut self, enabled: bool) -> Self {
        self.hypervisor = Some(enabled);
        self
    }

    /// Returns the effective maximum paging mode for this configuration.
    pub const fn effective_max_paging_mode(&self) -> MaxPagingMode {
        match self.max_paging_mode {
            Some(mode) => mode,
            None => self.isa.default_max_paging_mode(),
        }
    }

    /// Returns the effective PMP entry count for this configuration.
    pub const fn effective_pmp_entries(&self) -> PmpEntries {
        match self.pmp_entries {
            Some(entries) => entries,
            None => self.isa.default_pmp_entries(),
        }
    }

    /// Returns the effective Pointer Masking capability for this configuration.
    pub const fn effective_pointer_masking(&self) -> bool {
        match self.pointer_masking {
            Some(enabled) => enabled,
            None => self.isa.default_pointer_masking(),
        }
    }

    /// Returns the effective `Svinval` capability for this configuration.
    pub const fn effective_svinval(&self) -> bool {
        match self.svinval {
            Some(enabled) => enabled,
            None => self.isa.default_svinval(),
        }
    }

    /// Returns the effective `Svnapot` capability for this configuration.
    pub const fn effective_svnapot(&self) -> bool {
        match self.svnapot {
            Some(enabled) => enabled,
            None => self.isa.default_svnapot(),
        }
    }

    /// Returns the effective `Smstateen`/`Ssstateen` capability for this configuration.
    pub const fn effective_ssstateen(&self) -> bool {
        match self.ssstateen {
            Some(enabled) => enabled,
            None => self.isa.default_ssstateen(),
        }
    }

    /// Returns the effective `Sscofpmf` capability for this configuration.
    pub const fn effective_sscofpmf(&self) -> bool {
        match self.sscofpmf {
            Some(enabled) => enabled,
            None => self.isa.default_sscofpmf(),
        }
    }

    /// Returns the effective `H` Hypervisor capability for this configuration.
    pub const fn effective_hypervisor(&self) -> bool {
        match self.hypervisor {
            Some(enabled) => enabled,
            None => self.isa.default_hypervisor(),
        }
    }

    /// Enables the ratified RISC-V Vector 1.0 (`V`) extension with the given
    /// `vlen` in bits (power of two in `128..=65536`).
    ///
    /// When `self.isa` is `Rva23U64`, mandatory `Zvbb` and `Zvfhmin` features
    /// are preserved while overriding `VLEN`.
    pub fn with_rvv(mut self, vlen: u32) -> Result<Self, crate::ext::ExtensionConfigError> {
        let ext = if self.isa.has_rva23_vector() {
            crate::ext::rvv_rva23_extension(vlen)?
        } else {
            crate::ext::rvv_extension(vlen)?
        };
        self.extensions.push(ext);
        Ok(self)
    }

    /// Enables the ratified RISC-V Vector 1.0 (`V`) extension with the given
    /// `vlen` in bits and optional sub-extension features (`Zvbb`, `Zvfhmin`).
    pub fn with_rvv_with_features(
        mut self,
        vlen: u32,
        features: crate::ext::RvvFeatures,
    ) -> Result<Self, crate::ext::ExtensionConfigError> {
        self.extensions
            .push(crate::ext::rvv_extension_with_features(vlen, features)?);
        Ok(self)
    }

    /// Enables the ratified RISC-V Vector 1.0 (`V`) extension with the default
    /// `VLEN = 128`.
    ///
    /// When `self.isa` already bundles mandatory RVA23 vector features (`Rva23U64` /
    /// `Rva23S64`), mandatory `Zvbb` and `Zvfhmin` features are preserved instead of
    /// colliding with the built-in module.
    pub fn with_rvv_128(mut self) -> Self {
        let ext = if self.isa.has_rva23_vector() {
            crate::ext::rvv_rva23_extension(128).expect("VLEN=128 is always valid")
        } else {
            crate::ext::rvv_extension_128()
        };
        self.extensions.push(ext);
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MachineError {
    #[error("Machine work is still admitted/in flight")]
    Busy,
    #[error("explicit quiesce/drain is required before lifecycle mutation")]
    NotDrained,
    #[error("Machine is not admitting ordinary work")]
    NotRunning,
    #[error(
        "unknown completion: no adapter proof excludes late effects; drain/reset/reuse refused"
    )]
    UnknownCompletion,
    #[error("failed run must be drained and freshly reset before another turn")]
    NeedsFreshReset,
    #[error("Machine has no installed image")]
    NoImage,
    #[error("Machine has been torn down")]
    TornDown,
    #[error("poisoned Machine/Platform resource; cannot prove safe lifecycle")]
    Poisoned,
    #[error("placement failed: {0}")]
    Placement(String),
    #[error("enabling Svade or Svadu requires rva23s64")]
    UnsupportedAdCapabilities,
    #[error(
        "unsupported transport configuration: a TLM transport requires PlatformKind::Native (Flat \
         has no TLM route), direct memory requires a TLM transport (the native route has no direct \
         memory), a quantum requires a TLM transport (the native route has no local offset), a \
         target that suspends host time cannot be combined with a non-zero quantum (host time \
         passing inside a grant would stop the kernel's clock from being the quantum anchor for \
         the whole grant), and a device target requires a TLM transport on the native Platform (a \
         flat Platform has no device window and the native route has no device target)"
    )]
    UnsupportedTransport,
    #[error("this configuration has no UART")]
    NoUart,
    #[error("this configuration has no PLIC")]
    NoPlic,
    #[error("invalid PLIC external interrupt source {0}; valid sources are 1..32")]
    InvalidExternalIrq(u32),
    #[error("ambiguous hart selection on multi-hart Machine; use the hart-indexed API")]
    AmbiguousHartSelection,
    #[error("invalid hart ID {0}")]
    InvalidHartId(u32),
    #[error("no RAM-backed selected tohost")]
    NoRamTohost,
    #[error("no RAM-backed fromhost")]
    NoRamFromhost,
    #[error("simulator failure at PC {:#018x} ({:?}): {}", .0.pc, .0.kind, .0.message)]
    SimulatorFailure(crate::core::SimulatorFailure),
    #[error("{0}")]
    Debug(String),
    #[error("replay error: {0}")]
    Replay(String),
    #[error(transparent)]
    Extension(#[from] crate::ext::ExtensionConfigError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
}

/// Raw selected signal, without guest-exit decoding or run-stop classification.
#[derive(Debug)]
pub struct TohostSample {
    pub address: u64,
    pub value: Result<u64, MemoryError>,
}

/// Supported outer boundary facts, not a selected Runner terminal reason.
#[derive(Debug)]
pub struct BoundaryFacts {
    pub budget_exhausted: bool,
    pub single_step: bool,
    pub reporting_error: Option<String>,
    pub lifecycle: Lifecycle,
    pub uncertain: bool,
    /// The hart is waiting and this call retired nothing.
    pub waiting: bool,
    /// A wait has no future platform event.
    pub no_progress: bool,
    /// The idle jump stopped at a virtual-time deadline.
    pub deadline_stop: bool,
    /// Total consumed blocking-transport delay in exact femtoseconds.
    ///
    /// This is the guest-turn delay converted and charged to Platform time so
    /// far under ADR-0004 §5.3, including a Hart device access's charged
    /// annotation (delay D4).  It is zero on the native route and for a run
    /// that annotates no delay, and excludes SBA/Debug Mode delay, which is
    /// validated but not charged.
    pub transport_delay_femtoseconds: u64,
    /// Total host elapsed time the counted transactions reported, in exact
    /// femtoseconds (nb D4).
    ///
    /// This is the `e` of every transaction whose charge the adapter counted --
    /// the guest turns of this generation -- whichever charged amount each one
    /// contributed.  It is zero on the native route, for a target that lets no
    /// host time pass, and for debug work, whose time is validated but neither
    /// charged nor totalled here.
    pub host_elapsed_femtoseconds: u64,
    /// The boundary's quantum facts (quantum D10); `None` when the quantum
    /// is off, whose stdout stays byte-identical.
    pub quantum: Option<QuantumFacts>,
}
impl Default for BoundaryFacts {
    fn default() -> Self {
        Self {
            budget_exhausted: false,
            single_step: false,
            reporting_error: None,
            lifecycle: Lifecycle::Running,
            uncertain: false,
            waiting: false,
            no_progress: false,
            deadline_stop: false,
            transport_delay_femtoseconds: 0,
            host_elapsed_femtoseconds: 0,
            quantum: None,
        }
    }
}

/// quantum D9: the in-crate conservation ledger of one Platform generation.
///
/// Committed time equals `base` plus the run's completed turns, charged delay
/// ticks and idle-jump distance, with any guest or debug `mtime` store
/// rebasing `base` exactly as in a parity run. It is checked in ticks because
/// no public fact exposes them (quantum D9).
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimeLedger {
    /// Committed time at install, a fresh Platform, or the last rebase.
    base: u64,
    /// Completed Hart turns charged since that rebase.
    completed_turns: u64,
    /// Converted blocking-transport delay ticks charged since that rebase.
    delay_ticks: u64,
    /// Idle-jump distance in ticks since that rebase.
    jump_ticks: u64,
}

#[cfg(test)]
impl TimeLedger {
    /// Everything charged since the last rebase.
    pub(crate) fn charged(&self) -> u64 {
        self.completed_turns + self.delay_ticks + self.jump_ticks
    }

    /// Charge a zero-delay native fast batch of `turns` completed turns.
    fn charge_fast_turns(&mut self, turns: u64) {
        self.completed_turns += turns;
    }

    /// The committed time this ledger's identity requires.
    pub(crate) fn expected_mtime(&self) -> u64 {
        self.base.wrapping_add(self.charged())
    }

    /// A rebase: a guest, debug or in-crate `mtime` store replaces committed
    /// time, so the identity restarts from the stored value.
    fn rebase(&mut self, committed: u64) {
        self.base = committed;
        self.completed_turns = 0;
        self.delay_ticks = 0;
        self.jump_ticks = 0;
    }

    fn charge_turn(&mut self, delay_ticks: u64, completed: bool) {
        if completed {
            self.completed_turns += 1;
        }
        self.delay_ticks += delay_ticks;
    }

    fn charge_jump(&mut self, ticks: u64) {
        self.jump_ticks += ticks;
    }
}

/// The reduced-accuracy facts of one boundary under a selected quantum
/// (quantum D10).  Present only when the quantum is non-zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuantumFacts {
    /// The selected quantum `Q` in Platform ticks.
    pub ticks: u64,
    /// The declared interrupt-latency bound: zero for `Q` = 1, otherwise
    /// `Q - 1 + t`, with `t` the selected route's turn completion bound
    /// (quantum D8/D10).
    pub interrupt_latency_bound_ticks: u64,
    /// True for `Q` >= 2: the explicit ADR-0004 §6.3 reduced-accuracy request.
    pub reduced_accuracy: bool,
    /// The cumulative `D3` sync count for the current Platform generation.
    pub syncs: u64,
    /// Whether quantum D5's threshold test passed at this boundary.
    pub reached: bool,
}

/// The declared interrupt-latency bound of a selected quantum (quantum D10).
///
/// It is zero for `Q` = 1 and `Q - 1 + t` otherwise.  The build-time quantum
/// validation guarantees the sum is representable.
pub(crate) fn interrupt_latency_bound_ticks(quantum: u64, turn_bound: u64) -> u64 {
    if quantum == 1 {
        0
    } else {
        quantum - 1 + turn_bound
    }
}

/// What an idle wait did. The jump itself retires nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitSettlement {
    /// The hart was not waiting.
    NotWaiting,
    /// `mtime` moved to the next timer compare.
    Jumped,
    /// No locally enabled interrupt can ever become pending.
    NoProgress,
    /// `mtime` stopped at the virtual-time deadline, before the next compare.
    Deadline,
    /// Zero harts are runnable, at least one is `DebugHalted`, and no wake
    /// event or zero-wake budget remains (ADR-0006 §3.2.2).
    DebugHalted,
}

/// Summary of one deterministic round-robin pass from [`Machine::step_round`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundStepResult {
    /// `(hart_id, StepOutcome)` for each turn executed in this round.
    pub turns: Vec<(u32, StepOutcome)>,
    /// Platform events emitted during this round, in exact emission order.
    pub events: Vec<PlatformEvent>,
}

/// Facts from debug service at one Hart boundary.
///
/// Debug work has no guest turn, so these facts carry their own provenance:
/// a Platform effect or simulator failure produced by a debug instruction, or
/// by debugger DMI, since the previous Hart boundary. The Runner classifies a
/// terminal effect without inventing guest retirement.
#[derive(Debug, Default)]
pub(crate) struct DebugBoundary {
    pub(crate) events: Vec<PlatformEvent>,
    pub(crate) failure: Option<crate::core::SimulatorFailure>,
}
impl DebugBoundary {
    pub(crate) fn merge(&mut self, other: Self) {
        self.events.extend(other.events);
        if self.failure.is_none() {
            self.failure = other.failure;
        }
    }
}

/// A completed boundary. No mutable core/port/device capability escapes.
/// Keep this receipt through sink delivery and causal accounting, then drop it
/// before the next turn or drain acknowledgment. Historical fact copies are not
/// an attached asynchronous delivery queue.
pub struct MachineTurn {
    hart_id: u32,
    hart: HartTransition,
    events: Vec<PlatformEvent>,
    tohost: Option<TohostSample>,
    boundary: BoundaryFacts,
    /// A wake turn was refused because its conservative bound did not fit the
    /// configured virtual deadline (ADR-0004 §7.2).
    #[cfg(feature = "capi")]
    wake_blocked: bool,
    /// True when this boundary delivered a pending timed terminal event on a
    /// runnable hart via a synthetic `StepOutcome::Waiting` transition without
    /// entering or advancing a genuine WFI wait.
    synthetic_terminal_boundary: bool,
    _receipt: Lease,
}
impl MachineTurn {
    /// Hardware thread ID (`mhartid`) that produced this turn.
    pub fn hart_id(&self) -> u32 {
        self.hart_id
    }
    pub fn boundary(&self) -> &BoundaryFacts {
        &self.boundary
    }
    /// True when an idle jump settled before the deadline but the wake turn's
    /// conservative completion bound did not fit it, so no turn started.
    #[cfg(feature = "capi")]
    pub(crate) const fn wake_blocked(&self) -> bool {
        self.wake_blocked
    }
    /// True when this turn is a synthetic runnable terminal-event boundary
    /// rather than a genuine WFI wait turn.
    pub(crate) const fn synthetic_terminal_boundary(&self) -> bool {
        self.synthetic_terminal_boundary
    }
    /// Attach downstream reporting context and the lifecycle facts now visible
    /// after delivery, without changing the immutable completed Hart record.
    pub(crate) fn finish_reporting(&mut self, error: Option<String>) -> Result<(), MachineError> {
        self.boundary.reporting_error = error;
        let (lifecycle, uncertain) = self._receipt.boundary_state()?;
        self.boundary.lifecycle = lifecycle;
        self.boundary.uncertain = uncertain;
        Ok(())
    }
    pub fn hart(&self) -> &HartTransition {
        &self.hart
    }
    pub fn events(&self) -> &[PlatformEvent] {
        &self.events
    }
    pub fn tohost(&self) -> Option<&TohostSample> {
        self.tohost.as_ref()
    }
    /// The receipt covers the entire callback, even if another control clone
    /// requests quiesce. Errors leave all completed Hart/Platform facts intact.
    pub fn deliver<S: ObservationSink + ?Sized>(&self, sink: &mut S) -> Result<(), S::Error> {
        self.hart.deliver(sink)
    }
}

#[derive(Debug)]
pub struct MachineInspection {
    pub generation: u64,
    pub image: Arc<LoadImage>,
    pub hart: CoreState,
    extensions: Option<Arc<crate::ext::ExtensionRegistry>>,
    ext_states: Vec<Box<dyn crate::ext::ExtensionState>>,
    pub uart: Option<UartInspection>,
    pub tohost: TohostSample,
    pub events: Vec<PlatformEvent>,
    pub signature: Option<Result<Vec<u8>, String>>,
}

impl MachineInspection {
    /// Reads any architectural or extension CSR from this coherent snapshot
    /// with current-privilege checks.
    pub fn read_csr(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        RiscvCore::read_csr_parts(
            &self.hart,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            false,
        )
    }

    /// Reads any architectural or extension CSR from this coherent snapshot
    /// as an M-mode abstract access.
    pub fn read_csr_as_machine(&self, addr: u16) -> Result<u64, crate::csr::CsrError> {
        RiscvCore::read_csr_parts(
            &self.hart,
            self.extensions.as_ref(),
            &self.ext_states,
            addr,
            true,
        )
    }

    /// Installed extension registry at the time of inspection, if any.
    pub fn extensions(&self) -> Option<&Arc<crate::ext::ExtensionRegistry>> {
        self.extensions.as_ref()
    }

    /// Snapshotted per-Hart extension states in registry index order.
    pub fn ext_states(&self) -> &[Box<dyn crate::ext::ExtensionState>] {
        &self.ext_states
    }
}
/// Acknowledgment and causal Platform facts at proven synchronous drain.
#[derive(Debug)]
pub struct DrainReport {
    pub generation: u64,
    pub lifecycle: Lifecycle,
    pub tohost: Option<TohostSample>,
    pub events: Vec<PlatformEvent>,
}
#[derive(Debug, Clone)]
pub struct MachineStatus {
    pub lifecycle: Lifecycle,
    pub generation: u64,
    pub work: WorkCounts,
    pub uncertain: bool,
    pub failed: bool,
    /// Original failure diagnostic, retained without attempting another turn.
    pub last_failure: Option<crate::core::SimulatorFailure>,
}
/// A test hook that runs at every turn start with the installed Platform.
#[cfg(test)]
type AfterTurnStart = Arc<dyn Fn(&Platform) + Send + Sync>;

struct Installed {
    harts: Vec<HartSlot>,
    num_harts: u32,
    smp_slice_turns: NonZeroU64,
    active_hart_cursor: u32,
    slice_turns_completed: u64,
    secondary_hart_reset_policy: SecondaryHartResetPolicy,
    boot_a2: Option<u64>,
    platform: Platform,
    image: Arc<LoadImage>,
    /// The Machine's selected temporal-coupling quantum in Platform ticks
    /// (quantum D2/D3); zero is off.
    quantum: u64,
    /// Stops an idle jump when it is earlier than the next `mtimecmp`.
    /// Not a CLI flag.
    virtual_deadline: Option<u64>,
    /// Pending `on_time` failure captured inside `settle_wait`.
    pending_on_time_failure: Option<(crate::core::SimulatorFailure, bool)>,
    /// Set when a timed device emitted a terminal/reset event (`SysconPoweroff`,
    /// `SysconReset`, or terminal `HtifWrite`) outside a completed guest turn.
    pending_terminal_event: bool,
    /// Non-`HartControl` platform events drained during SMP due-event admission
    /// so they are never dropped before being returned in `MachineTurn::events`.
    pending_platform_events: Vec<PlatformEvent>,
    /// Maximum consecutive device-only zero-wake idle jumps allowed.
    max_consecutive_idle_jumps: NonZeroU64,
    /// Consecutive device-only zero-wake idle jumps without a completed turn.
    consecutive_idle_jumps_without_turn: u64,
    /// Whether `--trace-mmio` or `--warn-mmio` diagnostics are enabled.
    diagnostics_enabled: bool,
    /// Whether a non-`ruscv-virt` custom board is installed (timed hooks / watchdog reset).
    has_custom_devices: bool,
    /// Whether `PlatformEvent::SysconReset` executes an in-run `ResetKind::Software`
    /// warm reboot instead of terminating with exit code `0`.
    warm_reboot_on_syscon_reset: bool,
    /// Effective Hart `0` reset vector (`board.reset_vector()` or `image.entry_point()`).
    reset_pc: u64,
    /// Initial boot handoff registers re-applied on in-run watchdog resets.
    boot_regs: Option<BootRegs>,
    /// Active deterministic input recorder (`--record-inputs`).
    replay_recorder: Option<replay::ReplayRecorder>,
    /// Active deterministic input player (`--replay-inputs`).
    replay_player: Option<replay::ReplayPlayer>,
    #[cfg(test)]
    before_turn: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs inside the turn, after the turn-start sample and before the Hart's
    /// own access, so a test can inject the flush only a turn in progress holds.
    #[cfg(test)]
    after_turn_start: Option<AfterTurnStart>,
    /// quantum D9: see [`TimeLedger`].
    #[cfg(test)]
    ledger: std::cell::Cell<TimeLedger>,
}
impl Installed {
    fn build(config: &MachineConfig, image: Arc<LoadImage>) -> Result<Self, MachineError> {
        Self::build_with_reset(config, image, ResetKind::Por)
    }

    fn build_with_reset(
        config: &MachineConfig,
        image: Arc<LoadImage>,
        reset_kind: ResetKind,
    ) -> Result<Self, MachineError> {
        if config.isa != IsaProfile::Rva23S64
            && (config.svade == Some(true) || config.svadu == Some(true))
        {
            return Err(MachineError::UnsupportedAdCapabilities);
        }
        // ADR-0006 §6.3.3: deterministic record/replay is native-only and cannot
        // run both record and replay simultaneously.
        if config.record_inputs.is_some() && config.replay_inputs.is_some() {
            return Err(MachineError::Replay(
                "cannot enable --record-inputs and --replay-inputs simultaneously".into(),
            ));
        }
        if config.has_replay_mode()
            && (config.platform != PlatformKind::Native || !config.transport.is_native())
        {
            return Err(MachineError::UnsupportedTransport);
        }
        let route = if config.allow_unbounded_native_extensions
            && matches!(config.transport, Transport::Native)
        {
            crate::ext::CompositionRoute::UnboundedNative
        } else {
            crate::ext::CompositionRoute::Bounded
        };
        let effective_max_paging = config.effective_max_paging_mode();
        let effective_pmp_entries = config.effective_pmp_entries();
        let effective_pointer_masking = config.effective_pointer_masking();
        let effective_svinval = config.effective_svinval();
        let effective_svnapot = config.effective_svnapot();
        let effective_ssstateen = config.effective_ssstateen();
        let effective_sscofpmf = config.effective_sscofpmf();
        let effective_hypervisor = config.effective_hypervisor();
        let registry = if config.extensions.is_empty() && config.isa.builtin_extensions().is_empty()
        {
            None
        } else {
            Some(Arc::new(
                crate::ext::ExtensionRegistry::build_with_all_capabilities(
                    config.isa,
                    effective_max_paging,
                    effective_svinval,
                    effective_ssstateen,
                    effective_sscofpmf,
                    effective_hypervisor,
                    route,
                    config.extensions.clone(),
                )?,
            ))
        };
        let platform = Platform::build_with_extensions_and_reset(
            config,
            &image,
            registry.as_deref(),
            reset_kind,
        )?;
        let reset_pc = config
            .board
            .reset_vector()
            .unwrap_or_else(|| image.entry_point());
        let ram_base = platform.ram_base();
        let num_harts = config.num_harts;
        let smp_mode = num_harts > 1;
        let mut harts = Vec::with_capacity(num_harts as usize);
        for h in 0..num_harts {
            let mut core = RiscvCore::new_with_physical_access_and_hart_id(
                platform.typed.clone(),
                platform.typed.clone(),
                platform.hart_fetch[h as usize].clone(),
                platform.hart_data[h as usize].clone(),
                h,
            );
            core.set_smp_mode(smp_mode);
            // The Machine owns the ISA profile + extension recipe and composes them
            // transactionally at Hart construction (ADR-0003, ADR-0005 §2.1.2).
            core.set_max_paging_mode_unchecked(effective_max_paging);
            core.set_pmp_entries(effective_pmp_entries);
            core.install_composed_registry(config.isa, registry.clone());
            core.set_pointer_masking(effective_pointer_masking);
            core.set_svinval_unchecked(effective_svinval);
            core.set_svnapot(effective_svnapot);
            core.set_svade(config.svade.unwrap_or_else(|| config.isa.default_svade()));
            core.set_svadu(config.svadu.unwrap_or_else(|| config.isa.default_svadu()));
            core.set_ssstateen_unchecked(effective_ssstateen);
            core.set_sscofpmf_unchecked(effective_sscofpmf);
            core.set_hypervisor_unchecked(effective_hypervisor);
            core.set_ram_window(ram_base, platform.ram_size());
            core.set_ram_tohost_window(platform.ram_tohost_offset.map(|off| ram_base + off));
            if config.platform == PlatformKind::Native {
                core.set_physical_storage_alignment(ram_base, platform.ram_size());
            }
            core.set_verbose(config.verbose);
            core.reset(reset_pc, platform.form.core_translation_base());
            if let Some(regs) = config.boot_regs {
                core.state_mut().regs[10] = if num_harts > 1 { u64::from(h) } else { regs.a0 };
                core.state_mut().regs[11] = regs.a1;
                core.state_mut().regs[12] = config.boot_a2.unwrap_or(0);
            } else if let Some(a2) = config.boot_a2 {
                core.state_mut().regs[12] = a2;
            }
            let lifecycle = match config.secondary_hart_reset_policy {
                SecondaryHartResetPolicy::AllRunnableAtReset => HartLifecycle::Running,
                SecondaryHartResetPolicy::SecondaryParkedAtReset => {
                    if h == 0 {
                        HartLifecycle::Running
                    } else {
                        HartLifecycle::Parked
                    }
                }
            };
            harts.push(HartSlot {
                core,
                lifecycle,
                reset_pc,
                completed_turns: 0,
                retired_instructions: 0,
                dm_haltreq: false,
            });
        }
        let (replay_recorder, replay_player) = if config.has_replay_mode() {
            let misa = harts[0].core.read_csr(crate::csr::machine::MISA).ok();
            let rvv_vlen_bytes = harts[0].core.read_csr(crate::ext::rvv::CSR_VLENB).ok();
            let selected_fromhost = config.fromhost_override.or_else(|| image.fromhost());
            let mut input_paths: Vec<&std::path::Path> = config
                .record_forbidden_inputs
                .iter()
                .map(std::path::PathBuf::as_path)
                .collect();
            if let Some(ref blk) = config.virtio_blk {
                if let VirtioBlkBackend::File(ref disk_path) = blk.backend {
                    input_paths.push(disk_path.as_path());
                }
            }
            if let Some(ref record_path) = config.record_inputs {
                replay::check_record_path_no_alias(record_path, &input_paths)?;
            }
            let header = replay::compute_replay_header(
                config,
                &image,
                ram_base,
                reset_pc,
                platform.ram_size(),
                platform.selected_tohost,
                selected_fromhost,
                registry.as_deref(),
                misa,
                rvv_vlen_bytes,
            )?;
            if let Some(ref record_path) = config.record_inputs {
                (
                    Some(replay::ReplayRecorder::create(
                        record_path,
                        &header,
                        &input_paths,
                    )?),
                    None,
                )
            } else if let Some(ref replay_path) = config.replay_inputs {
                (
                    None,
                    Some(replay::ReplayPlayer::load_and_validate(
                        replay_path,
                        &header,
                    )?),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        Ok(Self {
            harts,
            num_harts,
            smp_slice_turns: config.smp_slice_turns,
            active_hart_cursor: 0,
            slice_turns_completed: 0,
            secondary_hart_reset_policy: config.secondary_hart_reset_policy,
            boot_a2: config.boot_a2,
            platform,
            image,
            quantum: config.quantum,
            virtual_deadline: None,
            pending_on_time_failure: None,
            pending_terminal_event: false,
            pending_platform_events: Vec::new(),
            max_consecutive_idle_jumps: config.max_consecutive_idle_jumps,
            consecutive_idle_jumps_without_turn: 0,
            diagnostics_enabled: config.mmio_trace.is_some() || config.warn_mmio,
            has_custom_devices: !config.board.is_ruscv_virt(),
            warm_reboot_on_syscon_reset: config.board.warm_reboot_on_syscon_reset(),
            reset_pc,
            boot_regs: config.boot_regs,
            replay_recorder,
            replay_player,
            #[cfg(test)]
            before_turn: None,
            #[cfg(test)]
            after_turn_start: None,
            #[cfg(test)]
            ledger: std::cell::Cell::new(TimeLedger::default()),
        })
    }
    /// Attaches the Hart-owned software TLB after `host_port::attach` installs
    /// the standard physical-port wrappers (dev-plan D2). Only active on the
    /// native RAM route (`platform.native_ram()` is `Some`); TLM routes keep
    /// explicit physical page-table walks with zero bypass.
    fn attach_native_ram_tlb(&mut self) -> Result<(), MachineError> {
        if let Some(ram) = self.platform.native_ram() {
            let write_gen = ram
                .lock()
                .map_err(|_| MachineError::Poisoned)?
                .write_generation_counter();
            let base = self.platform.ram_base();
            let size = self.platform.ram_size();
            for slot in &mut self.harts {
                slot.core
                    .enable_native_ram_tlb(write_gen.clone(), base, size);
                slot.core.attach_native_ram_handle(ram.clone());
            }
        }
        Ok(())
    }

    /// quantum D9: the generation's conservation ledger, for an in-crate check
    /// against `C` (`OwnedMachine::platform_mtime`).
    #[cfg(test)]
    fn ledger(&self) -> TimeLedger {
        self.ledger.get()
    }
    /// quantum D9: a guest or debug `mtime` store rebases the ledger.
    #[cfg(test)]
    fn reconcile_ledger(&mut self) -> Result<(), MachineError> {
        if let Some(committed) = self.platform.take_mtime_store()? {
            let mut ledger = self.ledger.get();
            ledger.rebase(committed);
            self.ledger.set(ledger);
        }
        Ok(())
    }
    /// quantum D9: an in-crate `mtime` store rebases the ledger.
    #[cfg(test)]
    fn rebase_ledger(&mut self, committed: u64) {
        let mut ledger = self.ledger.get();
        ledger.rebase(committed);
        self.ledger.set(ledger);
    }
    /// Quick pre-check before acquiring a Hart admission lease for a fast batch.
    fn fast_batch_configured(&self) -> bool {
        #[cfg(test)]
        if self.before_turn.is_some() || self.after_turn_start.is_some() {
            return false;
        }
        if self.quantum != 0
            || self.platform.native_bus().is_none()
            || self.platform.native_ram().is_none()
        {
            return false;
        }
        if self.num_harts > 1 {
            return self.smp_fast_batch_configured();
        }
        self.harts[0].core.can_run_fast_batch()
    }

    /// Fast batched execution over native RAM when observation, debug,
    /// quantum, and hooks are inactive. Returns `executed == 0` when the
    /// current state is ineligible, falling back to `turn()`.
    fn run_fast_batch(
        &mut self,
        max_steps: u64,
        tohost_pa: u64,
    ) -> Result<crate::core::fast::FastBatchOutcome, MachineError> {
        if self.num_harts > 1 {
            return self.run_fast_batch_smp(max_steps, tohost_pa);
        }
        use crate::core::fast::FastBatchOutcome;
        let stats_active = self.harts[0].core.has_fast_stats();
        if stats_active {
            if let Some(s) = self.harts[0].core.fast_stats_mut() {
                s.clear_pending_batch();
            }
        }
        #[cfg(test)]
        if self.before_turn.is_some() || self.after_turn_start.is_some() {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        if max_steps == 0 || self.quantum != 0 {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        let (Some(bus_arc), Some(ram_arc)) =
            (self.platform.native_bus(), self.platform.native_ram())
        else {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        };
        if self.pending_terminal_event
            || self.pending_on_time_failure.is_some()
            || !self.pending_platform_events.is_empty()
            || !self.platform.events_empty()?
        {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let mut bus = bus_arc.lock().map_err(|_| MachineError::Poisoned)?;
        let custom_dev_deadline = if self.has_custom_devices {
            let vtime = bus.virtual_time();
            let dev_deadline = bus.next_device_deadline_mut();
            if dev_deadline.is_some_and(|d| d <= vtime) {
                if stats_active {
                    if let Some(s) = self.harts[0].core.fast_stats_mut() {
                        s.record_admission_reject(
                            crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                        );
                    }
                }
                return Ok(FastBatchOutcome::ZERO);
            }
            dev_deadline.map(|d| (vtime, d))
        } else {
            None
        };
        let mtime = bus.mtime();
        let lines = bus.machine_interrupt_lines();
        self.harts[0].core.state_mut().csr.set_time(mtime);
        self.harts[0]
            .core
            .state_mut()
            .csr
            .set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
        self.harts[0]
            .core
            .state_mut()
            .csr
            .set_seip_external(lines.seip);

        if !self.harts[0].core.can_run_fast_batch() {
            if stats_active {
                let _ = self.harts[0].core.classify_admission_reject_reason();
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let requested_limit = max_steps.min(4096);
        let mut limit = requested_limit;
        let mut mtimecmp_capped = false;
        let mut stimecmp_capped = false;
        let mut vstimecmp_capped = false;
        let mut u64_max_capped = false;
        let state = self.harts[0].core.state();
        // ADR-0004 (2026-12-08 OS Boot amendment): cap a fast batch at each
        // future locally enabled timer compare (`MTIE` -> `mtimecmp`,
        // `STCE && STIE` -> `stimecmp`) regardless of global enable/privilege.
        // An already-pending *eligible* timer was rejected by
        // `can_run_fast_batch()` above, while an already-pending *masked*
        // timer (`mtime >= compare`) does not block batching.
        if (state.csr.mie() & (1 << 7)) != 0 {
            if let Some(mtimecmp) = bus.mtimecmp() {
                if mtime < mtimecmp {
                    let delta = mtimecmp - mtime;
                    if delta < limit {
                        limit = delta;
                        mtimecmp_capped = true;
                    }
                }
            }
        }
        if state.csr.sstc_enabled() && (state.csr.mie() & (1 << 5)) != 0 {
            let stimecmp = state.csr.stimecmp();
            if mtime < stimecmp {
                let delta = stimecmp - mtime;
                if delta < limit {
                    limit = delta;
                    stimecmp_capped = true;
                }
            }
        }
        if state.csr.vsstc_enabled() && (state.csr.mie() & (1 << 6)) != 0 {
            let vtime = mtime.wrapping_add(state.csr.htimedelta());
            let vstimecmp = state.csr.vstimecmp();
            if vtime < vstimecmp {
                let delta = vstimecmp - vtime;
                if delta < limit {
                    limit = delta;
                    vstimecmp_capped = true;
                }
            }
        }
        // Cap fast batch at any future armed MmioDevice deadline so `on_time`
        // runs at the exact `virtual_time` tick matching single-step mode.
        if let Some((vtime, dev_deadline)) = custom_dev_deadline {
            if dev_deadline > vtime {
                let delta = dev_deadline - vtime;
                if delta < limit {
                    limit = delta;
                }
            } else {
                limit = 0;
            }
        }
        // Cap fast batch at the next recorded replay event timestamp.
        if let Some(replay_tick) = self.next_replay_tick() {
            let vtime = bus.virtual_time();
            if replay_tick <= vtime {
                return Ok(FastBatchOutcome::ZERO);
            }
            let delta = replay_tick - vtime;
            if delta < limit {
                limit = delta;
            }
        }
        // Keep `mtime + executed` from wrapping past `u64::MAX` inside a batch.
        if mtime.checked_add(limit).is_none() {
            limit = u64::MAX - mtime;
            u64_max_capped = true;
        }
        if stats_active {
            if let Some(s) = self.harts[0].core.fast_stats_mut() {
                s.record_timer_caps(
                    mtimecmp_capped,
                    stimecmp_capped,
                    vstimecmp_capped,
                    u64_max_capped,
                    limit < requested_limit,
                );
            }
        }
        if limit == 0 {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }

        let (ram_base, ram_size) = bus.ram_window();
        let ram_tohost_offset = tohost_pa
            .checked_sub(ram_base)
            .filter(|&off| crate::memory::contains_range(0, ram_size, off, 8));

        let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
        let core = &mut self.harts[0].core;
        let mut rejected_pre_tohost = false;
        let (mut outcome, mut pre_write_gen) =
            ram.with_fast_slice(|slice, track_writes, write_gen, record_write| {
                // If RAM `tohost` already holds an exit command (e.g. from an
                // external host write or pre-populated image), stop before
                // executing so single-step observes it immediately. Non-command
                // values are left untouched by single-step and must not disable
                // batching indefinitely.
                if let Some(off) = ram_tohost_offset {
                    let o = off as usize;
                    let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                    if crate::platform::try_extract_exit_code(existing).is_some() {
                        rejected_pre_tohost = true;
                        return ((FastBatchOutcome::ZERO, write_gen), false);
                    }
                }
                let out = core.run_fast_batch_on_ram(
                    crate::core::fast::FastRamSlice {
                        bytes: slice,
                        base: ram_base,
                        write_gen,
                        tohost_offset: ram_tohost_offset,
                        track_writes,
                    },
                    limit,
                    |off, len| record_write.record(off, len),
                );
                ((out, write_gen), out.wrote_ram)
            });
        drop(ram);
        if rejected_pre_tohost {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_admission_reject(
                        crate::core::fast_stats::AdmissionRejectReason::UnresolvedOrWfiOrOther,
                    );
                }
            }
            return Ok(FastBatchOutcome::ZERO);
        }
        if outcome.executed == 0 && self.harts[0].core.take_fast_fp_retry() {
            if stats_active {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.fp_retries += 1;
                }
            }
            (outcome, pre_write_gen) = Self::retry_fast_batch_fp(
                &mut self.harts[0].core,
                &ram_arc,
                ram_base,
                ram_tohost_offset,
                limit,
            )?;
        }

        // When the batch ran under the synced software TLB and verified that no
        // RAM store touched a tracked page-table page, advance the TLB's tracked
        // RAM write generation across `with_fast_slice`'s +1 bump so ordinary
        // data stores do not spuriously flush the TLB on the next batch.
        if outcome.wrote_ram && outcome.preserve_tlb_write_gen {
            self.harts[0]
                .core
                .tlb_advance_ram_write_gen(pre_write_gen, pre_write_gen.wrapping_add(1));
        }

        if outcome.executed > 0 {
            self.consecutive_idle_jumps_without_turn = 0;
            self.harts[0].completed_turns += outcome.executed;
            self.harts[0].retired_instructions += outcome.executed;
            if stats_active {
                let virtualized = self.harts[0].core.state().virtualized;
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_fast_retired(outcome.executed, virtualized, limit);
                }
            }
            bus.advance_mtime_by_wrapping(outcome.executed);
            let next_mtime = bus.mtime();
            let next_lines = bus.machine_interrupt_lines();
            self.harts[0].core.state_mut().csr.set_time(next_mtime);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(next_lines.msip, next_lines.mtip, next_lines.meip);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_seip_external(next_lines.seip);
            #[cfg(test)]
            {
                let mut ledger = self.ledger.get();
                ledger.charge_fast_turns(outcome.executed);
                self.ledger.set(ledger);
            }
        }
        Ok(outcome)
    }

    #[cold]
    #[inline(never)]
    fn retry_fast_batch_fp(
        core: &mut RiscvCore,
        ram_arc: &Arc<Mutex<crate::memory::SimpleMemory>>,
        ram_base: u64,
        ram_tohost_offset: Option<u64>,
        limit: u64,
    ) -> Result<(crate::core::fast::FastBatchOutcome, u64), MachineError> {
        let ram = ram_arc.lock().map_err(|_| MachineError::Poisoned)?;
        Ok(
            ram.with_fast_slice(|slice, track_writes, write_gen, record_write| {
                // Repeat the RAM `tohost` pre-check under the reacquired RAM
                // lock so a host write arriving between unlock and relock is
                // never stepped past or overwritten.
                if let Some(off) = ram_tohost_offset {
                    let o = off as usize;
                    let existing = u64::from_le_bytes(slice[o..o + 8].try_into().unwrap());
                    if crate::platform::try_extract_exit_code(existing).is_some() {
                        return (
                            (crate::core::fast::FastBatchOutcome::ZERO, write_gen),
                            false,
                        );
                    }
                }
                let out = core.run_fast_batch_on_ram(
                    crate::core::fast::FastRamSlice {
                        bytes: slice,
                        base: ram_base,
                        write_gen,
                        tohost_offset: ram_tohost_offset,
                        track_writes,
                    },
                    limit,
                    |off, len| record_write.record(off, len),
                );
                ((out, write_gen), out.wrote_ram)
            }),
        )
    }

    fn on_time_error_to_failure(
        pc: u64,
        device: &str,
        err: PhysicalBackendError,
    ) -> (crate::core::SimulatorFailure, bool) {
        use crate::core::{SimulatorFailure, SimulatorFailureKind};
        match err {
            PhysicalBackendError::Host { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::HostBackend,
                    message: format!("timed device '{device}' on_time failed: {context}"),
                },
                false,
            ),
            PhysicalBackendError::Protocol { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::Invariant,
                    message: format!("timed device '{device}' on_time protocol error: {context}"),
                },
                false,
            ),
            PhysicalBackendError::Target { reason, context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::Invariant,
                    message: format!(
                        "timed device '{device}' on_time target error ({reason:?}): {context}"
                    ),
                },
                false,
            ),
            PhysicalBackendError::Unknown { context } => (
                SimulatorFailure {
                    pc,
                    kind: SimulatorFailureKind::HostBackend,
                    message: format!(
                        "timed device '{device}' on_time unknown completion: {context}"
                    ),
                },
                true,
            ),
        }
    }

    fn handle_warm_reset(&mut self, _kind: ResetKind) -> Result<(), MachineError> {
        let base = self.platform.form.core_translation_base();
        let entry = self.reset_pc;
        let num_harts = self.num_harts;
        let policy = self.secondary_hart_reset_policy;
        let boot_regs = self.boot_regs;
        let boot_a2 = self.boot_a2;
        for (h, slot) in self.harts.iter_mut().enumerate() {
            let stats = slot.core.take_fast_stats_for_reset();
            slot.core.reset(entry, base);
            slot.core.set_haltreq(slot.dm_haltreq);
            if let Some(regs) = boot_regs {
                slot.core.state_mut().regs[10] = if num_harts > 1 { h as u64 } else { regs.a0 };
                slot.core.state_mut().regs[11] = regs.a1;
                slot.core.state_mut().regs[12] = boot_a2.unwrap_or(0);
            } else if let Some(a2) = boot_a2 {
                slot.core.state_mut().regs[12] = a2;
            }
            if let Some(s) = stats {
                slot.core.restore_fast_stats_after_reset(s);
            }
            slot.reset_pc = entry;
            slot.lifecycle = match policy {
                SecondaryHartResetPolicy::AllRunnableAtReset => HartLifecycle::Running,
                SecondaryHartResetPolicy::SecondaryParkedAtReset => {
                    if h == 0 {
                        HartLifecycle::Running
                    } else {
                        HartLifecycle::Parked
                    }
                }
            };
        }
        self.active_hart_cursor = 0;
        self.slice_turns_completed = 0;
        self.consecutive_idle_jumps_without_turn = 0;
        self.publish_platform_time()?;
        Ok(())
    }

    /// Returns `true` when at least one finite non-device wake source exists
    /// (armed non-`Parked`, non-`DebugHalted` hart timer with both compare AND
    /// saturated target tick strictly `< u64::MAX`, or a finite `virtual_deadline < u64::MAX`).
    fn has_finite_non_device_wake(&self, now_tick: u64, mtime: u64) -> bool {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        if let Some(deadline) = self.virtual_deadline {
            if deadline < u64::MAX {
                return true;
            }
        }
        if let Some(replay_tick) = self.next_replay_tick() {
            if replay_tick < u64::MAX {
                return true;
            }
        }
        for (h, slot) in self.harts.iter().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked || slot.core.in_debug_mode() {
                continue;
            }
            let csr = &slot.core.state().csr;
            if (csr.mie() & MTIE) != 0 {
                if let Ok(Some(compare)) = self.platform.read_mtimecmp_for_hart(h as u32) {
                    if compare < u64::MAX && mtime < compare {
                        if let Some(target) = now_tick.checked_add(compare - mtime) {
                            if target < u64::MAX {
                                return true;
                            }
                        }
                    }
                }
            }
            if csr.sstc_enabled() && (csr.mie() & STIE) != 0 {
                let compare = csr.stimecmp();
                if compare < u64::MAX && mtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - mtime) {
                        if target < u64::MAX {
                            return true;
                        }
                    }
                }
            }
            if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
                let vtime = mtime.wrapping_add(csr.htimedelta());
                let compare = csr.vstimecmp();
                if compare < u64::MAX && vtime < compare {
                    if let Some(target) = now_tick.checked_add(compare - vtime) {
                        if target < u64::MAX {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    #[inline]
    pub(super) fn next_replay_tick(&self) -> Option<u64> {
        self.replay_player
            .as_ref()
            .and_then(|p| p.next_event_tick())
    }

    #[inline]
    pub(super) fn has_due_replay_event(&self, now_tick: u64) -> bool {
        self.replay_player
            .as_ref()
            .is_some_and(|p| p.has_due_event(now_tick))
    }

    #[inline]
    pub(super) fn has_replay_player(&self) -> bool {
        self.replay_player.is_some()
    }

    /// Step 1 of ADR-0006 §3.2.2 canonical due-event admission: injects all
    /// unconsumed replay inputs with `virtual_time <= now_tick` in canonical
    /// `(virtual_time, source_id, admission_seq)` order.
    pub(super) fn admit_due_replay_inputs(&mut self, now_tick: u64) -> Result<(), MachineError> {
        let Some(player) = self.replay_player.as_mut() else {
            return Ok(());
        };
        let due = player.drain_due(now_tick);
        for ev in due {
            match ev.payload {
                replay::ReplayPayload::UartRx(byte) => {
                    self.platform.receive_uart(byte)?;
                }
                replay::ReplayPayload::ExternalIrqLevel { source, high } => {
                    self.platform.set_external_irq(source, high)?;
                }
                replay::ReplayPayload::FromhostWrite(value) => {
                    self.platform.write_fromhost(value)?;
                }
            }
        }
        Ok(())
    }

    fn replay_error_to_failure(
        pc: u64,
        err: MachineError,
    ) -> (crate::core::SimulatorFailure, bool) {
        (
            crate::core::SimulatorFailure {
                pc,
                kind: crate::core::SimulatorFailureKind::HostBackend,
                message: format!("deterministic replay input admission failed: {err}"),
            },
            false,
        )
    }

    fn admit_due_events_or_failure(
        &mut self,
        now_tick: u64,
    ) -> Result<Option<(crate::core::SimulatorFailure, bool)>, MachineError> {
        match self.platform.admit_due_events(now_tick)? {
            Ok(outcome) => {
                if outcome.has_terminal_event {
                    self.pending_terminal_event = true;
                }
                if let Some(kind) = outcome.warm_reset {
                    self.handle_warm_reset(kind)?;
                }
                Ok(None)
            }
            Err((device, err)) => Ok(Some(Self::on_time_error_to_failure(
                self.harts[self.active_hart_cursor as usize].core.state().pc,
                device,
                err,
            ))),
        }
    }

    fn waiting_transition(&self) -> HartTransition {
        let state = self.harts[self.active_hart_cursor as usize].core.state();
        let minstret = state.csr.minstret_value();
        HartTransition {
            outcome: StepOutcome::Waiting,
            control: crate::core::observation::ControlFacts {
                before_pc: state.pc,
                after_pc: state.pc,
                before_privilege: state.privilege,
                after_privilege: state.privilege,
                instruction_attempted: false,
                retired: false,
                trap_entered: false,
                minstret_before: minstret,
                minstret_after: minstret,
            },
            observation: None,
        }
    }

    fn failure_transition(&self, failure: crate::core::SimulatorFailure) -> HartTransition {
        let state = self.harts[self.active_hart_cursor as usize].core.state();
        let minstret = state.csr.minstret_value();
        HartTransition {
            outcome: StepOutcome::SimulatorFailure(failure),
            control: crate::core::observation::ControlFacts {
                before_pc: state.pc,
                after_pc: state.pc,
                before_privilege: state.privilege,
                after_privilege: state.privilege,
                instruction_attempted: false,
                retired: false,
                trap_entered: false,
                minstret_before: minstret,
                minstret_after: minstret,
            },
            observation: None,
        }
    }

    /// Sole Machine-to-Hart invocation used by shared controls and facades.
    fn turn(
        &mut self,
        lease: Lease,
        observe: bool,
        sample: bool,
        single_step: bool,
    ) -> Result<MachineTurn, MachineError> {
        if self.num_harts > 1 {
            return self.turn_smp(lease, observe, sample, single_step);
        }
        #[cfg(test)]
        if let Some(hook) = &self.before_turn {
            hook();
        }
        // `time` and the hart lines are the values from the previous boundary.
        // A CLINT or PLIC write below shows up on the next boundary
        // (privileged §3.2.1, contract D1). This pre-fetch sample is the only
        // acceptance sample. An idle jump republishes and uses that same
        // sample again. It is not a second Hart entry point.
        self.platform.begin_transport_turn()?;
        let host_elapsed_before = self.platform.transport_host_elapsed_femtoseconds();
        let mut idle_stop = (false, false);
        let mut jumped = false;
        let mut on_time_unknown = false;
        let mut synthetic_terminal_boundary = false;
        #[cfg(feature = "capi")]
        let mut wake_blocked = false;
        // Whether a boundary sync moved committed time during this exchange,
        // so the turn-end publish re-presents it (quantum D3).
        let mut synced = false;
        let mut hart = loop {
            if self.diagnostics_enabled {
                self.platform.set_diagnostic_context(
                    Some(self.harts[0].core.state().pc),
                    Some(self.harts[0].core.state().privilege),
                );
            }
            if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                on_time_unknown = is_unknown;
                break self.failure_transition(failure);
            }
            if self.pending_terminal_event {
                self.pending_terminal_event = false;
                synthetic_terminal_boundary = !self.harts[0].core.is_wfi_waiting();
                break self.waiting_transition();
            }
            if self.has_replay_player() {
                let now_vtime = self.platform.read_virtual_time()?;
                if self.has_due_replay_event(now_vtime) {
                    if let Err(err) = self.admit_due_replay_inputs(now_vtime) {
                        let (failure, is_unknown) = Self::replay_error_to_failure(
                            self.harts[self.active_hart_cursor as usize].core.state().pc,
                            err,
                        );
                        on_time_unknown = is_unknown;
                        break self.failure_transition(failure);
                    }
                }
            }
            if self.has_custom_devices {
                let was_wfi_waiting = self.harts[0].core.is_wfi_waiting();
                let now_vtime = self.platform.read_virtual_time()?;
                if let Some((failure, is_unknown)) = self.admit_due_events_or_failure(now_vtime)? {
                    on_time_unknown = is_unknown;
                    break self.failure_transition(failure);
                }
                if self.pending_terminal_event {
                    self.pending_terminal_event = false;
                    synthetic_terminal_boundary = !was_wfi_waiting;
                    break self.waiting_transition();
                }
            }
            // quantum D3: each turn start presents the Hart's local time `L`,
            // which is committed time when the quantum is off.
            let mtime = self.platform.read_local_time()?;
            self.harts[0].core.state_mut().csr.set_time(mtime);
            let lines = self.platform.machine_interrupt_lines()?;
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
            self.harts[0]
                .core
                .state_mut()
                .csr
                .set_seip_external(lines.seip);
            // A test injects the mid-turn device flush here, after the turn-start
            // sample and before the Hart's own access (quantum F1).
            #[cfg(test)]
            if let Some(hook) = &self.after_turn_start {
                hook(&self.platform);
            }
            let hart = self.harts[0].core.step_transition(observe);
            if matches!(hart.outcome, StepOutcome::Waiting) && self.pending_terminal_event {
                self.pending_terminal_event = false;
                break hart;
            }
            if !matches!(hart.outcome, StepOutcome::Waiting) || single_step || jumped {
                if jumped && matches!(hart.outcome, StepOutcome::Waiting) {
                    if self.harts[0].core.in_debug_mode() {
                        break HartTransition {
                            outcome: StepOutcome::DebugHalted {
                                cause: crate::core::DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            ..hart
                        };
                    }
                    idle_stop = (true, false);
                }
                break hart;
            }
            // quantum F3: a waiting turn syncs ahead of the wake check, so
            // `settle_wait` and the idle jump see committed local time and
            // the jump lands with a zero offset.
            if self.quantum != 0 {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            let timed_devices_active =
                self.has_custom_devices && self.platform.next_device_deadline()?.is_some();
            let replay_active = self.has_replay_player();
            match self.settle_wait() {
                WaitSettlement::NoProgress | WaitSettlement::DebugHalted => {
                    if self.harts[0].core.in_debug_mode() {
                        break HartTransition {
                            outcome: StepOutcome::DebugHalted {
                                cause: crate::core::DebugCause::HaltReq,
                                completed_turn: false,
                            },
                            ..hart
                        };
                    }
                    idle_stop = (true, false);
                    break hart;
                }
                WaitSettlement::Deadline => {
                    idle_stop = (false, true);
                    break hart;
                }
                settlement @ (WaitSettlement::Jumped | WaitSettlement::NotWaiting) => {
                    if let Some((failure, is_unknown)) = self.pending_on_time_failure.take() {
                        on_time_unknown = is_unknown;
                        break self.failure_transition(failure);
                    }
                    if self.pending_terminal_event {
                        self.pending_terminal_event = false;
                        break hart;
                    }
                    // A settlement at or after the inclusive deadline admits the
                    // event due there but starts no normal turn (ADR-0004 §7.2),
                    // so the exchange returns `DeadlineReached` instead of a
                    // wake turn the granted horizon did not reserve.
                    if self.reached_virtual_deadline() {
                        idle_stop = (false, true);
                        break hart;
                    }
                    // The idle jump consumed slack the exchange was granted for
                    // the waiting turn only.  A wake turn may begin only when its
                    // own conservative completion bound still fits the deadline
                    // (ADR-0004 §7.2); otherwise the exchange ends here and the
                    // host re-evaluates the bound before any further work.
                    if !self.wake_turn_fits() {
                        #[cfg(feature = "capi")]
                        {
                            wake_blocked = true;
                        }
                        break hart;
                    }
                    // quantum D12: a bounded exchange with a quantum ends at the
                    // idle jump, before the wake turn, so the exchange returns a
                    // grant boundary with `waiting` set and `deadline_blocked`
                    // clear, and the next grant runs the wake turn at zero
                    // offset.  The Runner sets no virtual deadline and has no
                    // external clock, so it keeps the jump and its wake turn in
                    // one `turn()`.
                    if matches!(settlement, WaitSettlement::Jumped)
                        && self.quantum != 0
                        && self.virtual_deadline.is_some()
                    {
                        break hart;
                    }
                    // Preserve single-jump NoProgress semantics when no timed
                    // device or replay stream is active; otherwise let the
                    // bounded consecutive zero-wake jump guard govern termination.
                    if !timed_devices_active && !replay_active {
                        jumped = true;
                    }
                }
            }
        };
        let waiting = matches!(hart.outcome, StepOutcome::Waiting);
        let debug_without_turn = matches!(
            hart.outcome,
            StepOutcome::DebugHalted {
                completed_turn: false,
                ..
            }
        );
        let outcome_failed = matches!(hart.outcome, StepOutcome::SimulatorFailure(_));
        let uncertain =
            on_time_unknown || self.harts[0].core.unresolved_physical_access().is_some();
        let completed_turn = !(outcome_failed || waiting || debug_without_turn);
        if completed_turn {
            self.consecutive_idle_jumps_without_turn = 0;
            self.harts[0].completed_turns += 1;
            if matches!(hart.outcome, StepOutcome::InstructionRetired(_)) {
                self.harts[0].retired_instructions += 1;
            }
        }
        // A completed turn contributes one framework `iss_tick` plus the
        // converted transport delay; a started failed turn contributes only
        // its known delay and no turn tick (ADR-0004 §5.3/§5.1).  Delay never
        // enters `mcycle` or `minstret`.
        let delay = self.platform.take_transport_turn_delay();
        let advance = delay.ticks + u64::from(completed_turn);
        // quantum D9: a guest store to `mtime` during this turn is a rebase that
        // starts the identity at the stored value, before this turn's charges.
        #[cfg(test)]
        self.reconcile_ledger()?;
        let events = if completed_turn || waiting {
            self.pending_terminal_event = false;
            self.platform.take_events()?
        } else {
            Vec::new()
        };
        let mut clock_failure = None;
        #[cfg(test)]
        let mut fallback_ticks = 0u64;
        let mut quantum_reached = false;
        if self.quantum == 0 {
            if advance != 0 {
                // Native and zero-delay turns keep the existing wrapping one-tick
                // path.  A transport-derived advance is checked, and an overflow
                // becomes a simulator failure that retains the completed facts
                // and the already-accounted delay instead of rewinding time.
                let advanced = if delay.ticks == 0 {
                    self.platform.advance_mtime()
                } else {
                    self.platform.advance_mtime_by(advance)
                };
                match advanced {
                    // The instruction read the pre-turn snapshot. Park `time`
                    // and the machine lines on the post-tick device so a host
                    // inspect matches the store plus the tick.
                    Ok(_) => self.publish_platform_time()?,
                    Err(error) => {
                        // When the full delay advance overflows virtual time on
                        // a suspending turn, preserve the host elapsed time
                        // that already passed if it fits, so committed time
                        // never trails real host time (nb D5).
                        let turn_host_elapsed = self
                            .platform
                            .transport_host_elapsed_femtoseconds()
                            .saturating_sub(host_elapsed_before);
                        if turn_host_elapsed != 0 {
                            if let Ok(elapsed_ticks) =
                                crate::blocking::Femtoseconds::new(turn_host_elapsed)
                                    .to_platform_ticks(self.platform.tick_period())
                            {
                                if elapsed_ticks != 0
                                    && self.platform.advance_mtime_by(elapsed_ticks).is_ok()
                                {
                                    #[cfg(test)]
                                    {
                                        fallback_ticks = elapsed_ticks;
                                    }
                                    self.publish_platform_time()?;
                                }
                            }
                        }
                        clock_failure = Some(error);
                    }
                }
            }
        } else {
            // quantum D4: with a quantum selected the same once-converted
            // `advance` enters the Platform's local offset `O` in place of
            // committed time.  The two overflow rules apply to `L` at the same
            // point: a turn with no delay ticks wraps, a turn with delay ticks
            // is checked, and a failed check is today's simulator failure,
            // retaining the completed facts.  That turn's advance enters
            // neither `C` nor `O`.
            if advance != 0 {
                let checked = delay.ticks != 0;
                if let Err(error) = self.platform.accumulate_local_offset(advance, checked) {
                    clock_failure = Some(error);
                }
            }
            // quantum F10: a zero-delay turn that left local time below
            // committed time wrapped past `u64::MAX`.
            let wrapped = advance != 0
                && delay.ticks == 0
                && self.platform.read_local_time()? < self.platform.read_mtime()?;
            // quantum D5: the threshold test runs first, on `O` after the
            // advance, so a coincident forced sync cannot clear `reached`.
            // A refused advance left `O` unchanged, so the test still reads
            // the pre-turn offset, which D5 keeps below `Q`.
            quantum_reached = self.platform.local_offset()? >= self.quantum;
            if quantum_reached {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F4: a debug halt of either form ends the turn in a sync,
            // so a debugger and its DMI work see parity time.
            if matches!(hart.outcome, StepOutcome::DebugHalted { .. }) {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F1: a marked turn ends with a sync, even when the flush
            // found `O` zero and this turn added nothing, so `C` = `L` and
            // `E` is re-anchored before the boundary returns.
            if self.platform.device_access_marked()? {
                synced |= self.platform.commit_local_time(!synced)?;
            }
            // quantum F6: a failed turn, including one that fails only this
            // D4 clock check, syncs the offset it knows, including known
            // delay, without touching the transport.
            if outcome_failed || clock_failure.is_some() {
                synced |= self.platform.commit_local_time(!synced)?;
            } else if single_step {
                // quantum F5: a single-step turn ends in a sync, so every
                // shared Machine control runs at a zero offset.
                synced |= self.platform.commit_local_time(!synced)?;
            }
            if wrapped {
                // quantum F10: the wrapped value presents as in a parity run,
                // so committed time takes the wrapped offset at turn end and
                // MTIP is never stale high.
                synced |= self.platform.commit_local_time(!synced)?;
            }
            if synced || (clock_failure.is_none() && advance != 0) {
                self.publish_platform_time()?;
            }
        }
        // quantum D9: charged ticks, the completed tick and no idle jump here.
        // A turn refused by the D4 clock check adds nothing beyond any
        // preserved host-elapsed fallback.
        #[cfg(test)]
        if clock_failure.is_none() {
            let mut ledger = self.ledger.get();
            ledger.charge_turn(delay.ticks, completed_turn);
            self.ledger.set(ledger);
        } else if fallback_ticks != 0 {
            let mut ledger = self.ledger.get();
            ledger.charge_turn(fallback_ticks, false);
            self.ledger.set(ledger);
        }
        // Apply deferred MMIO-triggered warm reset (`Software` or `Watchdog`)
        // after the originating turn's tick has been charged so post-reset
        // `mtime` starts at `0` while `virtual_time` retains the originating
        // turn's tick. Coincident poweroff/HTIF exit wins over any reset.
        if completed_turn && self.has_custom_devices {
            if let Some(kind) = self.platform.take_pending_warm_reset()? {
                let dominated = self.warm_reboot_on_syscon_reset
                    && events.iter().any(PlatformEvent::is_poweroff_or_htif_exit);
                if !dominated {
                    if self.quantum != 0 {
                        let _ = self.platform.commit_local_time(!synced)?;
                    }
                    self.platform.apply_warm_reset(kind)?;
                    self.handle_warm_reset(kind)?;
                }
            }
        }
        if let Some(error) = clock_failure {
            // Preserve a transport-failure diagnostic already produced
            // by this turn and append the clock failure, so the
            // original overshoot/maximum context is not lost.
            match &mut hart.outcome {
                StepOutcome::SimulatorFailure(existing) => {
                    existing.message.push_str("; clock advance also failed: ");
                    existing.message.push_str(&error.to_string());
                }
                _ => {
                    hart.outcome = StepOutcome::SimulatorFailure(crate::core::SimulatorFailure {
                        pc: self.harts[0].core.state().pc,
                        kind: crate::core::SimulatorFailureKind::Invariant,
                        message: format!("Platform time: {error}"),
                    });
                }
            }
        }
        let failure = match &hart.outcome {
            StepOutcome::SimulatorFailure(failure) => Some(failure.clone()),
            StepOutcome::DebugHalted { .. }
            | StepOutcome::InstructionRetired(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting => None,
        };
        let failed = failure.is_some();
        let tohost = (sample && !failed).then(|| self.sample());
        let receipt = lease.boundary(uncertain, failure)?;
        let (lifecycle, uncertain) = receipt.boundary_state()?;
        Ok(MachineTurn {
            hart_id: 0,
            hart,
            events,
            tohost,
            boundary: BoundaryFacts {
                single_step,
                lifecycle,
                uncertain,
                waiting,
                no_progress: idle_stop.0,
                deadline_stop: idle_stop.1,
                transport_delay_femtoseconds: self.platform.transport_delay_femtoseconds(),
                host_elapsed_femtoseconds: self.platform.transport_host_elapsed_femtoseconds(),
                quantum: self.quantum_facts(quantum_reached)?,
                ..BoundaryFacts::default()
            },
            #[cfg(feature = "capi")]
            wake_blocked,
            synthetic_terminal_boundary,
            _receipt: receipt,
        })
    }
    /// quantum D10: this boundary's quantum facts, present only when a
    /// quantum is selected.  `reached` is the D5 threshold test's result.
    fn quantum_facts(&self, reached: bool) -> Result<Option<QuantumFacts>, MachineError> {
        if self.quantum == 0 {
            return Ok(None);
        }
        Ok(Some(QuantumFacts {
            ticks: self.quantum,
            interrupt_latency_bound_ticks: interrupt_latency_bound_ticks(
                self.quantum,
                self.platform.turn_completion_bound_ticks().unwrap_or(0),
            ),
            reduced_accuracy: self.quantum >= 2,
            syncs: self.platform.quantum_syncs()?,
            reached,
        }))
    }
    /// Publish the post-advance local time `L` and the machine lines derived
    /// from committed time (quantum D3).
    fn publish_platform_time(&mut self) -> Result<(), MachineError> {
        let mtime = self.platform.read_local_time()?;
        for (h, slot) in self.harts.iter_mut().enumerate() {
            if slot.lifecycle == HartLifecycle::Parked {
                continue;
            }
            slot.core.state_mut().csr.set_time(mtime);
            let lines = self.platform.interrupt_lines_for_hart(h as u32)?;
            slot.core
                .state_mut()
                .csr
                .set_machine_interrupt_lines(lines.msip, lines.mtip, lines.meip);
            slot.core.state_mut().csr.set_seip_external(lines.seip);
        }
        Ok(())
    }

    /// True when one more turn's conservative completion bound fits the
    /// configured virtual deadline.
    ///
    /// The reserve is one completed turn plus the selected RAM target's declared
    /// per-transaction maximum for the turn's worst-case transaction count.  A
    /// Machine without a virtual deadline has no such bound to honor.
    fn wake_turn_fits(&self) -> bool {
        let Some(deadline) = self.virtual_deadline else {
            return true;
        };
        let Some(reserve) = self
            .platform
            .turn_completion_bound_ticks()
            .unwrap_or(0)
            .checked_add(1)
        else {
            return false;
        };
        self.platform.read_virtual_time().is_ok_and(|vtime| {
            vtime
                .checked_add(reserve)
                .is_some_and(|end| end <= deadline)
        })
    }

    /// True when the cursor has reached the configured virtual deadline.
    ///
    /// The deadline is an inclusive completion bound: an exchange may settle on
    /// it and admit the event due there, but it starts no normal turn.
    fn reached_virtual_deadline(&self) -> bool {
        let Some(deadline) = self.virtual_deadline else {
            return false;
        };
        self.platform
            .read_virtual_time()
            .is_ok_and(|vtime| vtime >= deadline)
    }

    /// Returns true if a WFI-waiting hart can now wake (either `mip & mie` is
    /// already non-zero after sampling current platform lines, or a locally
    /// enabled future timer compare is armed).
    fn wfi_wake_pending(&mut self) -> Result<bool, MachineError> {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        if self.harts[0].core.haltreq() {
            return Ok(true);
        }
        self.publish_platform_time()?;
        let csr = &self.harts[0].core.state().csr;
        if (csr.mip() & csr.mie()) != 0 {
            return Ok(true);
        }
        let mtime = self.platform.read_mtime()?;
        if (csr.mie() & MTIE) != 0
            && matches!(self.platform.read_mtimecmp()?, Some(compare) if compare > mtime)
        {
            return Ok(true);
        }
        if csr.sstc_enabled() && (csr.mie() & STIE) != 0 && csr.stimecmp() > mtime {
            return Ok(true);
        }
        if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
            let vtime = mtime.wrapping_add(csr.htimedelta());
            if csr.vstimecmp() > vtime {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Jump `mtime` to the next wake, or stop. Does not retire an instruction.
    /// Privileged §3.3.3 wakes on `mip & mie` only. The future events this
    /// profile can raise while the hart waits are `mtime` reaching `mtimecmp`
    /// with `MTIE` set, `mtime` reaching `stimecmp` with `menvcfg.STCE` and
    /// `STIE` set, or `mtime + htimedelta` reaching `vstimecmp` with `henvcfg.STCE`
    /// and `VSTIE` set.
    fn settle_wait(&mut self) -> WaitSettlement {
        const STIE: u64 = 1 << 5;
        const VSTIE: u64 = 1 << 6;
        const MTIE: u64 = 1 << 7;
        let Ok(mtime) = self.platform.read_mtime() else {
            return WaitSettlement::NoProgress;
        };
        let Ok(vtime) = self.platform.read_virtual_time() else {
            return WaitSettlement::NoProgress;
        };
        let csr = &self.harts[0].core.state().csr;
        let finite_delta = |delta: u64| {
            vtime
                .checked_add(delta)
                .is_some_and(|t| t > vtime)
                .then_some(delta)
        };
        let mtimer_delta = if csr.mie() & MTIE == 0 {
            None
        } else {
            match self.platform.read_mtimecmp() {
                Ok(Some(compare)) if compare > mtime => finite_delta(compare - mtime),
                _ => None,
            }
        };
        let stimer_delta = if csr.sstc_enabled() && (csr.mie() & STIE) != 0 {
            let compare = csr.stimecmp();
            (compare > mtime)
                .then(|| compare - mtime)
                .and_then(finite_delta)
        } else {
            None
        };
        let vstimer_delta = if csr.vsstc_enabled() && (csr.mie() & VSTIE) != 0 {
            let vtime_guest = mtime.wrapping_add(csr.htimedelta());
            let compare = csr.vstimecmp();
            (compare > vtime_guest)
                .then(|| compare - vtime_guest)
                .and_then(finite_delta)
        } else {
            None
        };
        let timer_delta = [mtimer_delta, stimer_delta, vstimer_delta]
            .into_iter()
            .flatten()
            .min();
        let dev_deadline = if self.has_custom_devices {
            match self.platform.next_device_deadline() {
                Ok(d) => d,
                Err(_) => return WaitSettlement::NoProgress,
            }
        } else {
            None
        };
        let replay_deadline = self.next_replay_tick();
        let replay_active = self.has_replay_player();
        let timed_devices_active = dev_deadline.is_some();
        let has_due_replay = replay_deadline.is_some_and(|d| d <= vtime);
        let replay_delta = replay_deadline.and_then(|d| (d > vtime).then(|| d - vtime));
        let device_delta = dev_deadline.and_then(|d| (d > vtime).then(|| d - vtime));
        let has_due_device = dev_deadline.is_some_and(|d| d <= vtime);
        let has_due_event = has_due_replay || has_due_device;
        let event_delta = [timer_delta, device_delta, replay_delta]
            .into_iter()
            .flatten()
            .min();
        let deadline_delta = self
            .virtual_deadline
            .map(|deadline| deadline.saturating_sub(vtime));
        let (jump_delta, settlement) = if has_due_event {
            (0, WaitSettlement::Jumped)
        } else {
            match (event_delta, deadline_delta) {
                (Some(t_delta), Some(d_delta)) if d_delta < t_delta => {
                    (d_delta, WaitSettlement::Deadline)
                }
                (Some(t_delta), _) => (t_delta, WaitSettlement::Jumped),
                (None, Some(d_delta)) => (d_delta, WaitSettlement::Deadline),
                (None, None) => {
                    return if self.harts[0].core.in_debug_mode() {
                        WaitSettlement::DebugHalted
                    } else {
                        WaitSettlement::NoProgress
                    };
                }
            }
        };
        // A deadline that is not strictly ahead of the scheduling cursor has
        // already arrived. Stop there without advancing or rewinding clocks.
        if settlement == WaitSettlement::Deadline && jump_delta == 0 {
            return WaitSettlement::Deadline;
        }
        // Never report `Jumped` with zero time advance unless a custom device
        // or replay input is actually due right now.
        if !has_due_event && settlement == WaitSettlement::Jumped && jump_delta == 0 {
            return if self.harts[0].core.in_debug_mode() {
                WaitSettlement::DebugHalted
            } else {
                WaitSettlement::NoProgress
            };
        }
        // ADR-0006 §3.2.2: classify jump *before* destination admission.
        let had_finite_non_device_before = (timed_devices_active || replay_active)
            && self.has_finite_non_device_wake(vtime, mtime);
        if jump_delta > 0 {
            if self.platform.advance_idle_jump(jump_delta).is_err() {
                return WaitSettlement::NoProgress;
            }
            if matches!(settlement, WaitSettlement::Jumped) {
                if let Some(s) = self.harts[0].core.fast_stats_mut() {
                    s.record_wfi_idle_jump(jump_delta);
                }
            }
            // quantum D9: the idle jump is charged as its distance in ticks.
            #[cfg(test)]
            {
                let mut ledger = self.ledger.get();
                ledger.charge_jump(jump_delta);
                self.ledger.set(ledger);
            }
        }
        let mut warm_reset_fired = false;
        let mut terminal_or_reset = false;
        let target_vtime = if timed_devices_active || replay_active {
            let tv = self.platform.read_virtual_time().unwrap_or(vtime);
            // Step 1 (ADR-0006 §3.2.2): admit due replay inputs first.
            if replay_active && self.has_due_replay_event(tv) {
                if let Err(err) = self.admit_due_replay_inputs(tv) {
                    let failure = Self::replay_error_to_failure(self.harts[0].core.state().pc, err);
                    self.pending_on_time_failure = Some(failure);
                    return WaitSettlement::Jumped;
                }
            }
            // Step 2: invoke due MmioDevice::on_time callbacks.
            if timed_devices_active {
                match self.platform.admit_due_events(tv) {
                    Ok(Ok(outcome)) => {
                        warm_reset_fired = outcome.warm_reset.is_some();
                        terminal_or_reset = outcome.terminal_or_reset();
                        if outcome.has_terminal_event {
                            self.pending_terminal_event = true;
                        }
                        if let Some(kind) = outcome.warm_reset {
                            if self.handle_warm_reset(kind).is_err() {
                                return WaitSettlement::NoProgress;
                            }
                        }
                    }
                    Ok(Err((device, err))) => {
                        let failure = Self::on_time_error_to_failure(
                            self.harts[0].core.state().pc,
                            device,
                            err,
                        );
                        self.pending_on_time_failure = Some(failure);
                        return WaitSettlement::Jumped;
                    }
                    Err(_) => return WaitSettlement::NoProgress,
                }
            }
            tv
        } else {
            vtime
        };
        let _ = self.publish_platform_time();
        if timed_devices_active
            && !warm_reset_fired
            && !terminal_or_reset
            && matches!(settlement, WaitSettlement::Jumped)
        {
            let new_mtime = self.platform.read_mtime().unwrap_or(0);
            let has_finite_non_device_after =
                self.has_finite_non_device_wake(target_vtime, new_mtime);
            let is_device_only = !had_finite_non_device_before && !has_finite_non_device_after;
            let csr = &self.harts[0].core.state().csr;
            let woke = self.harts[0].core.haltreq() || (csr.mip() & csr.mie()) != 0;
            if is_device_only && !woke {
                self.consecutive_idle_jumps_without_turn =
                    self.consecutive_idle_jumps_without_turn.saturating_add(1);
                if self.consecutive_idle_jumps_without_turn >= self.max_consecutive_idle_jumps.get()
                {
                    return if self.harts[0].core.in_debug_mode() {
                        WaitSettlement::DebugHalted
                    } else {
                        WaitSettlement::NoProgress
                    };
                }
            }
        }
        settlement
    }

    fn sample(&self) -> TohostSample {
        TohostSample {
            address: self.platform.selected_tohost,
            value: self.platform.tohost_value(),
        }
    }
}
fn acknowledge_drain(
    admission: &mut Admission,
    installed: Option<&Installed>,
) -> Result<DrainReport, MachineError> {
    admission.drain_allowed()?;
    let (tohost, events) = match installed {
        Some(domain) => {
            // quantum F8: commit the local offset at this stopping point before
            // the drain facts are sampled. `quiesce` takes `&self` and this
            // holds `Option<&Installed>`, so it is the bus-lock update alone:
            // it moves `C`, zeroes `O`, re-anchors `E` and counts under D3, and
            // omits only the Hart CSR republish.
            domain.platform.commit_local_time(true)?;
            (Some(domain.sample()), domain.platform.take_events()?)
        }
        None => (None, Vec::new()),
    };
    admission.lifecycle = Lifecycle::DrainComplete;
    Ok(DrainReport {
        generation: admission.generation,
        lifecycle: Lifecycle::DrainComplete,
        tohost,
        events,
    })
}

#[derive(Clone)]
struct HostView {
    memory: SharedMemory,
    writer: HostMemory,
    tohost_offset: Option<u64>,
}
struct Inner {
    config: MachineConfig,
    gate: Gate,
    installed: Mutex<Option<Installed>>,
    host: Mutex<Option<HostView>>,
    work_changed: Condvar,
    debug: DebugHub,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Active leases own Arc<Inner>, so the last control drop cannot tear
        // down a running request/callback or an outstanding boundary receipt.
        let quarantine = match self.gate.lock() {
            Ok(mut state) => {
                let uncertain = state.uncertain || !state.work.is_empty();
                if !uncertain {
                    state.lifecycle = Lifecycle::TornDown;
                    state.generation = state.generation.saturating_add(1);
                }
                uncertain
            }
            Err(_) => true,
        };
        if quarantine {
            // Rust Drop cannot return the explicit teardown refusal. Retain the
            // failed domain rather than disconnect an unresolved transport by
            // fiat. This intentionally consumes resources until process exit;
            // it is not DrainComplete, recovery, or fresh reconstruction.
            let slot = self
                .installed
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(domain) = slot.take() {
                std::mem::forget(domain);
            }
        }
    }
}

/// Cloneable control handles refer to ONE owned Hart/Platform association.
/// The exclusive facade adapter retains the same composition/admission machinery;
/// the old typed Hart constructors remain explicit unmanaged compatibility routes.
#[derive(Clone)]
pub struct Machine {
    inner: Arc<Inner>,
}
impl Machine {
    pub fn new(config: MachineConfig) -> Self {
        let num_harts = config.num_harts;
        Self {
            inner: Arc::new_cyclic(|owner| Inner {
                config,
                gate: Arc::new(Mutex::new(Admission {
                    owner: owner.clone(),
                    ..Admission::default()
                })),
                installed: Mutex::new(None),
                host: Mutex::new(None),
                work_changed: Condvar::new(),
                debug: DebugHub::new_for_harts(num_harts),
            }),
        }
    }

    /// Configured hart count (`1..=MAX_SMP_HARTS`).
    pub fn num_harts(&self) -> u32 {
        self.inner.config.num_harts
    }
    pub fn status(&self) -> Result<MachineStatus, MachineError> {
        let state = lock(&self.inner.gate)?;
        Ok(MachineStatus {
            lifecycle: state.lifecycle,
            generation: state.generation,
            work: state.work,
            uncertain: state.uncertain,
            failed: state.failed,
            last_failure: state.failure.clone(),
        })
    }

    /// Reads the platform's committed `mtime` register.
    pub fn mtime(&self) -> Result<u64, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        installed.platform.read_mtime()
    }

    /// Reads the platform's monotonic scheduling `virtual_time`.
    pub fn virtual_time(&self) -> Result<u64, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        installed.platform.read_virtual_time()
    }

    /// Reads the native RAM backing's monotonic `write_generation` counter.
    pub fn ram_write_generation(&self) -> Result<Option<u64>, MachineError> {
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        match installed.platform.native_ram() {
            Some(ram) => Ok(Some(
                ram.lock()
                    .map_err(|_| MachineError::Poisoned)?
                    .write_generation(),
            )),
            None => Ok(None),
        }
    }
    /// Explicit image placement while drained; validation failure is atomic with
    /// respect to the existing composition. Replacing RAM isolates stale handles.
    pub fn install(&self, image: Arc<LoadImage>) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() && self.inner.debug.attached() {
            return Err(MachineError::Replay(
                "cannot install record/replay run while a debugger is attached".into(),
            ));
        }
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        self.replace(&mut admission, image, false)
    }
    fn replace(
        &self,
        admission: &mut Admission,
        image: Arc<LoadImage>,
        preserve_fast_stats: bool,
    ) -> Result<(), MachineError> {
        self.replace_with_reset(admission, image, preserve_fast_stats, ResetKind::Por)
    }

    fn replace_with_reset(
        &self,
        admission: &mut Admission,
        image: Arc<LoadImage>,
        preserve_fast_stats: bool,
        reset_kind: ResetKind,
    ) -> Result<(), MachineError> {
        let installed = Installed::build_with_reset(&self.inner.config, image, reset_kind)?;
        self.publish(admission, installed, preserve_fast_stats)
    }
    fn publish(
        &self,
        admission: &mut Admission,
        mut installed: Installed,
        preserve_fast_stats: bool,
    ) -> Result<(), MachineError> {
        admission.mutation_allowed()?;
        let generation = admission
            .generation
            .checked_add(1)
            .ok_or_else(|| MachineError::Placement("generation exhausted".into()))?;
        let writer = HostMemory {
            ram: installed.platform.ram.clone(),
            gate: self.inner.gate.clone(),
            generation,
            size: installed.platform.ram_size(),
            #[cfg(test)]
            before_lock: Arc::new(Mutex::new(None)),
        };
        let view = HostView {
            memory: Arc::new(Mutex::new(writer.clone())),
            writer,
            tohost_offset: installed.platform.ram_tohost_offset,
        };
        host_port::attach(
            &mut installed,
            view.memory.clone(),
            self.inner.config.platform,
        );
        installed.attach_native_ram_tlb()?;
        // Acquire all publishing locks before changing any state.
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let dm = self
            .inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let mut host = self.inner.host.lock().map_err(|_| MachineError::Poisoned)?;
        if preserve_fast_stats {
            if let Some(old) = domain.as_mut() {
                for (h, new_slot) in installed.harts.iter_mut().enumerate() {
                    if let Some(stats) = old
                        .harts
                        .get_mut(h)
                        .and_then(|s| s.core.take_fast_stats_for_reset())
                    {
                        new_slot.core.restore_fast_stats_after_reset(stats);
                    }
                }
            }
        }
        for slot in &mut installed.harts {
            dm.apply_haltreq(&mut slot.core);
            slot.dm_haltreq = slot.core.haltreq();
        }
        *domain = Some(installed);
        *host = Some(view);
        admission.generation = generation;
        admission.failed = false;
        admission.failure = None;
        Ok(())
    }
    /// Restore immutable installed image/zero fill and fresh Hart/devices/events.
    /// Static configuration/connections and image identity are preserved. This is
    /// NOT legacy core.reset() over mutated RAM, nor unknown-completion recovery.
    pub fn fresh_reset(&self) -> Result<(), MachineError> {
        self.fresh_reset_with_kind(ResetKind::Por)
    }

    pub(crate) fn fresh_reset_with_kind(&self, reset_kind: ResetKind) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let image = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .as_ref()
            .ok_or(MachineError::NoImage)?
            .image
            .clone();
        self.replace_with_reset(&mut admission, image, true, reset_kind)
    }
    pub fn resume(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if admission.failed {
            return Err(MachineError::NeedsFreshReset);
        }
        if admission.lifecycle == Lifecycle::TornDown {
            return Err(MachineError::TornDown);
        }
        if !matches!(
            admission.lifecycle,
            Lifecycle::DrainComplete | Lifecycle::Running
        ) {
            return Err(MachineError::NotDrained);
        }
        if self
            .inner
            .host
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .is_none()
        {
            return Err(MachineError::NoImage);
        }
        admission.lifecycle = Lifecycle::Running;
        Ok(())
    }
    /// Virtual-time deadline for an idle jump. Earlier than the next
    /// `mtimecmp`, the jump stops there and retires nothing. Not a CLI flag.
    pub fn set_virtual_deadline(&self, deadline: Option<u64>) -> Result<(), MachineError> {
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        installed.virtual_deadline = deadline;
        Ok(())
    }

    /// Idle-jump a waiting hart. A single-step does not call this.
    /// `mtime` changes on [`WaitSettlement::Jumped`], and on
    /// [`WaitSettlement::Deadline`] only when that deadline is strictly
    /// ahead of the current `mtime`. A deadline that has already arrived
    /// stops the wait and leaves `mtime` where it is.
    pub fn settle_wait(&self) -> Result<WaitSettlement, MachineError> {
        let lease = Lease::hart(&self.inner.gate)?;
        let (settlement, pending) = {
            let mut domain = match self.inner.installed.lock() {
                Ok(domain) => domain,
                Err(_) => {
                    drop(lease.boundary(false, None));
                    return Err(MachineError::Poisoned);
                }
            };
            let Some(installed) = domain.as_mut() else {
                drop(lease.boundary(false, None));
                return Err(MachineError::NoImage);
            };
            if let Some(pending) = installed.pending_on_time_failure.take() {
                (WaitSettlement::NotWaiting, Some(pending))
            } else if installed.num_harts > 1 {
                let s = installed.settle_wait_smp_public();
                (s, installed.pending_on_time_failure.take())
            } else if installed.harts[0].core.in_debug_mode() {
                (WaitSettlement::DebugHalted, None)
            } else if !installed.harts[0].core.is_wfi_waiting() {
                (WaitSettlement::NotWaiting, None)
            } else {
                let s = installed.settle_wait();
                (s, installed.pending_on_time_failure.take())
            }
        };
        if let Some((failure, is_unknown)) = pending {
            drop(lease.boundary(is_unknown, Some(failure.clone()))?);
            return Err(MachineError::SimulatorFailure(failure));
        }
        drop(lease.boundary(false, None)?);
        Ok(settlement)
    }

    /// Execute exactly one existing Hart transition; no Runner budget/exit policy.
    pub fn step(&self, observe: bool) -> Result<MachineTurn, MachineError> {
        let lease = Lease::hart(&self.inner.gate)?;
        let _instruction = debug_hub::InInstruction::enter(&self.inner.debug.in_instruction);
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        installed.turn(lease, observe, true, true)
    }
    /// Stop admission, including new host writes to the live generation. Already
    /// admitted writes/turns/callbacks/boundary deliveries are allowed to finish.
    pub fn request_quiesce(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        if admission.lifecycle == Lifecycle::TornDown {
            return Err(MachineError::TornDown);
        }
        if admission.lifecycle != Lifecycle::DrainComplete {
            admission.lifecycle = Lifecycle::QuiesceRequested;
        }
        Ok(())
    }
    /// Nonblocking acknowledgment: counts AND synchronous completion/receipt
    /// consumption establish drain. Idle/NoProgress/run-return/timeout alone do
    /// not. No resolution API guesses that an unknown backend has terminated.
    pub fn try_drain(&self) -> Result<DrainReport, MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.drain_allowed()?;
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        acknowledge_drain(&mut admission, domain.as_ref())
    }
    /// Execute up to one round-robin pass across all runnable harts in
    /// deterministic cyclic ascending `mhartid` order (one turn per distinct
    /// runnable hart, yielding the slice after each turn regardless of
    /// `smp_slice_turns`), returning per-hart outcomes and emitted platform
    /// events and stopping early on any terminal/reset platform event,
    /// `Waiting`, `DebugHalted`, or `SimulatorFailure`.
    pub fn step_round(&self, observe: bool) -> Result<RoundStepResult, MachineError> {
        let n = self.inner.config.num_harts;
        let mut turns = Vec::with_capacity(n as usize);
        let mut events = Vec::new();
        let mut seen = 0u32;
        for _ in 0..n {
            if n > 1 && !turns.is_empty() {
                let mut domain = self
                    .inner
                    .installed
                    .lock()
                    .map_err(|_| MachineError::Poisoned)?;
                if let Some(installed) = domain.as_mut() {
                    let next_runnable = (0..n)
                        .map(|off| (installed.active_hart_cursor + off) % n)
                        .find(|&h| {
                            let s = &installed.harts[h as usize];
                            s.lifecycle != HartLifecycle::Parked
                                && !s.core.in_debug_mode()
                                && (!s.core.is_wfi_waiting()
                                    || installed.hart_wfi_can_wake(h as usize))
                        });
                    if next_runnable.is_some_and(|h| (seen & (1u32 << h)) != 0) {
                        break;
                    }
                }
            }
            let turn = self.step(observe)?;
            let hid = turn.hart_id();
            let outcome = turn.hart().outcome.clone();
            let turn_events = turn.events().to_vec();
            let terminal_or_reset = turn_events.iter().any(PlatformEvent::is_terminal_or_reset);
            let stop = terminal_or_reset
                || matches!(
                    outcome,
                    StepOutcome::Waiting
                        | StepOutcome::DebugHalted { .. }
                        | StepOutcome::SimulatorFailure(_)
                );
            drop(turn);
            events.extend(turn_events);
            if n > 1 {
                seen |= 1u32 << hid;
                if !stop {
                    let mut domain = self
                        .inner
                        .installed
                        .lock()
                        .map_err(|_| MachineError::Poisoned)?;
                    if let Some(installed) = domain.as_mut() {
                        installed.advance_slice_cursor(hid);
                    }
                }
            }
            turns.push((hid, outcome));
            if stop {
                break;
            }
        }
        Ok(RoundStepResult { turns, events })
    }

    fn require_single_hart(&self) -> Result<(), MachineError> {
        if self.inner.config.num_harts > 1 {
            Err(MachineError::AmbiguousHartSelection)
        } else {
            Ok(())
        }
    }

    fn with_core_at_mut<T>(
        &self,
        hart_id: u32,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(update(&mut slot.core))
    }

    fn with_core_mut<T>(
        &self,
        update: impl FnOnce(&mut RiscvCore) -> T,
    ) -> Result<T, MachineError> {
        self.require_single_hart()?;
        self.with_core_at_mut(0, update)
    }

    /// Set the DM's Hart `hart_id` request and drive its Hart input.
    pub fn set_haltreq_at(&self, hart_id: u32, haltreq: bool) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "set_haltreq is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        self.inner
            .debug
            .dm
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .set_haltreq_for_hart(hart_id, &mut slot.core, haltreq);
        slot.dm_haltreq = haltreq;
        Ok(())
    }

    /// Set the DM's Hart 0 request and drive its Hart input.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_haltreq(&self, haltreq: bool) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_haltreq_at(0, haltreq)
    }

    pub fn dcsr(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dcsr())
    }

    /// Debugger write of `dcsr` on `hart_id`. Returns the stored value.
    pub fn write_dcsr_at(&self, hart_id: u32, value: u64) -> Result<u64, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "write_dcsr is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.write_dcsr(value))
    }

    /// Debugger write of `dcsr`. Returns the stored value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_dcsr(&self, value: u64) -> Result<u64, MachineError> {
        self.require_single_hart()?;
        self.write_dcsr_at(0, value)
    }

    pub fn dpc(&self) -> Result<u64, MachineError> {
        self.with_core_mut(|core| core.dpc())
    }

    /// Leave Debug Mode on `hart_id`. See [`RiscvCore::debug_resume`].
    pub fn debug_resume_at(&self, hart_id: u32) -> Result<bool, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "debug_resume is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.with_core_at_mut(hart_id, |core| core.debug_resume())
    }

    /// Leave Debug Mode. See [`RiscvCore::debug_resume`].
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn debug_resume(&self) -> Result<bool, MachineError> {
        self.require_single_hart()?;
        self.debug_resume_at(0)
    }

    /// Coherent inspection of `hart_id` under admission exclusion.
    pub fn inspect_hart(&self, hart_id: u32) -> Result<MachineInspection, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let signature = installed.platform.signature(&installed.image);
        Ok(MachineInspection {
            generation: admission.generation,
            image: installed.image.clone(),
            hart: slot.core.state().clone(),
            extensions: slot.core.extensions().cloned(),
            ext_states: slot
                .core
                .ext_states()
                .iter()
                .map(|s| s.clone_box())
                .collect(),
            uart: installed.platform.uart_inspection()?,
            tohost: installed.sample(),
            events: installed.platform.queued_events()?,
            signature,
        })
    }

    /// Coherent inspection of all harts `0..num_harts` under one admission hold.
    pub fn inspect_all(&self) -> Result<Vec<MachineInspection>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let signature = installed.platform.signature(&installed.image);
        let uart = installed.platform.uart_inspection()?;
        let events = installed.platform.queued_events()?;
        let mut out = Vec::with_capacity(installed.harts.len());
        for slot in &installed.harts {
            out.push(MachineInspection {
                generation: admission.generation,
                image: installed.image.clone(),
                hart: slot.core.state().clone(),
                extensions: slot.core.extensions().cloned(),
                ext_states: slot
                    .core
                    .ext_states()
                    .iter()
                    .map(|s| s.clone_box())
                    .collect(),
                uart: uart.clone(),
                tohost: installed.sample(),
                events: events.clone(),
                signature: signature.clone(),
            });
        }
        Ok(out)
    }

    /// Coherent inspection under admission exclusion, not raw volatile handles.
    pub fn inspect(&self) -> Result<MachineInspection, MachineError> {
        self.inspect_hart(0)
    }

    /// Reads any architectural or extension CSR on `hart_id` under admission exclusion.
    pub fn read_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        let slot = installed
            .harts
            .get(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.read_csr(addr))
    }

    /// Reads any architectural or extension CSR under admission exclusion.
    pub fn read_csr(&self, addr: u16) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        self.read_hart_csr(0, addr)
    }

    /// Reads any architectural or extension CSR as an M-mode abstract access
    /// under admission exclusion.
    pub fn read_csr_as_machine(
        &self,
        addr: u16,
    ) -> Result<Result<u64, crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        if admission.uncertain {
            return Err(MachineError::UnknownCompletion);
        }
        if !admission.work.is_empty() {
            return Err(MachineError::Busy);
        }
        let domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let installed = domain.as_ref().ok_or(MachineError::NoImage)?;
        Ok(installed.harts[0].core.read_csr_as_machine(addr))
    }

    /// Writes any architectural or extension CSR on `hart_id` under drained control exclusion.
    pub fn write_hart_csr(
        &self,
        hart_id: u32,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        Ok(slot.core.write_csr(addr, value))
    }

    /// Writes any architectural or extension CSR under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        self.write_hart_csr(0, addr, value)
    }

    /// Writes any architectural or extension CSR as an M-mode abstract access
    /// under drained control exclusion.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn write_csr_as_machine(
        &self,
        addr: u16,
        value: u64,
    ) -> Result<Result<(), crate::csr::CsrError>, MachineError> {
        self.require_single_hart()?;
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let core = &mut domain.as_mut().ok_or(MachineError::NoImage)?.harts[0].core;
        Ok(core.write_csr_as_machine(addr, value))
    }

    /// Explicit drained control mutation of `hart_id` from an owned inspection value.
    /// Preserves the hart's immutable `mhartid` and invalidates reservations/caches.
    pub fn set_hart_state_at(
        &self,
        hart_id: u32,
        mut state: CoreState,
    ) -> Result<(), MachineError> {
        let admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        state.reservation = None;
        let slot = domain
            .as_mut()
            .ok_or(MachineError::NoImage)?
            .harts
            .get_mut(hart_id as usize)
            .ok_or(MachineError::InvalidHartId(hart_id))?;
        let core = &mut slot.core;
        core.clear_reservation();
        state.csr.enforce_hart_id(u64::from(core.hart_id()));
        *core.state_mut() = state;
        core.sync_and_sanitize_csr_metadata();
        core.invalidate_fast_cache();
        core.invalidate_tlb();
        Ok(())
    }

    /// Explicit drained control mutation from an owned inspection/edit value.
    /// Fails closed with [`MachineError::AmbiguousHartSelection`] when `num_harts > 1`.
    pub fn set_hart_state(&self, state: CoreState) -> Result<(), MachineError> {
        self.require_single_hart()?;
        self.set_hart_state_at(0, state)
    }
    /// Cloneable storage-offset RAM view, including the native image RAM. It
    /// cannot reach devices/ports/callbacks. Current writes use admission; stale
    /// writes remain usable on detached RAM and cannot affect a fresh generation.
    pub fn memory(&self) -> Result<SharedMemory, MachineError> {
        Ok(self.host_view()?.memory)
    }
    fn host_view(&self) -> Result<HostView, MachineError> {
        self.inner
            .host
            .lock()
            .map_err(|_| MachineError::Poisoned)?
            .clone()
            .ok_or(MachineError::NoImage)
    }
    pub fn write_mem(&self, offset: u64, bytes: &[u8]) -> Result<(), MachineError> {
        self.host_view()?.writer.write_bytes(offset, bytes)?;
        Ok(())
    }
    /// Volatile host RAM read, not a coherent MachineInspection.
    pub fn read_mem(&self, offset: u64, size: usize) -> Result<Vec<u8>, MachineError> {
        Ok(self.host_view()?.writer.read_bytes(offset, size)?)
    }
    pub fn clear_tohost(&self) -> Result<(), MachineError> {
        let view = self.host_view()?;
        let offset = view.tohost_offset.ok_or(MachineError::NoRamTohost)?;
        let mut memory = view.writer;
        memory.write_dword(offset, 0)?;
        Ok(())
    }
    pub fn receive_uart(&self, byte: u8) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external receive_uart is disallowed during active replay".into(),
            ));
        }
        installed.platform.receive_uart(byte)?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(vtime, replay::ReplayPayload::UartRx(byte))?;
            }
        }
        Ok(())
    }

    /// Asserts or deasserts one PLIC external interrupt source level
    /// (`1..SYSTEM_BUS_PLIC_NUM_SOURCES`) under boundary-exclusive host admission.
    pub fn set_external_irq(&self, source_id: u32, level: bool) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let _lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external set_external_irq is disallowed during active replay".into(),
            ));
        }
        installed.platform.set_external_irq(source_id, level)?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(
                    vtime,
                    replay::ReplayPayload::ExternalIrqLevel {
                        source: source_id,
                        high: level,
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Writes one 64-bit host-to-guest value to the installed image's
    /// RAM-resident `fromhost` doubleword under boundary-exclusive host admission.
    pub fn write_fromhost(&self, value: u64) -> Result<(), MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let mut domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let installed = domain.as_mut().ok_or(MachineError::NoImage)?;
        if installed.replay_player.is_some() {
            return Err(MachineError::Replay(
                "external write_fromhost is disallowed during active replay".into(),
            ));
        }
        let result = installed.platform.write_fromhost(value);
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result?;
        if installed.replay_recorder.is_some() {
            let vtime = installed.platform.read_virtual_time()?;
            if let Some(rec) = installed.replay_recorder.as_mut() {
                rec.record(vtime, replay::ReplayPayload::FromhostWrite(value))?;
            }
        }
        Ok(())
    }

    /// Reads the installed image's RAM-resident `fromhost` doubleword under
    /// boundary-exclusive host admission (pinning the generation across the
    /// transfer and propagating unknown transport completion into admission).
    pub fn read_fromhost(&self) -> Result<u64, MachineError> {
        let generation = self.status()?.generation;
        let mut lease =
            Lease::host_boundary(&self.inner.gate, generation)?.ok_or(MachineError::Busy)?;
        let domain = self
            .inner
            .installed
            .try_lock()
            .map_err(|_| MachineError::Busy)?;
        let result = domain
            .as_ref()
            .ok_or(MachineError::NoImage)?
            .platform
            .read_fromhost();
        if matches!(result, Err(MachineError::Memory(MemoryError::Unknown(_)))) {
            lease.mark_unknown();
            return Err(MachineError::UnknownCompletion);
        }
        result
    }
    pub fn teardown(&self) -> Result<(), MachineError> {
        let mut admission = lock(&self.inner.gate)?;
        admission.mutation_allowed()?;
        let generation = admission
            .generation
            .checked_add(1)
            .ok_or_else(|| MachineError::Placement("generation exhausted".into()))?;
        let mut domain = self
            .inner
            .installed
            .lock()
            .map_err(|_| MachineError::Poisoned)?;
        let mut host = self.inner.host.lock().map_err(|_| MachineError::Poisoned)?;
        *domain = None;
        *host = None;
        admission.generation = generation;
        admission.lifecycle = Lifecycle::TornDown;
        Ok(())
    }
}

/// Cloneable DMI endpoint. Transactions are applied on the hart owner at a
/// Hart boundary, not on this thread and not mid-instruction.
pub struct DebugPort {
    inner: Arc<Inner>,
}

impl DebugPort {
    /// Read one DMI register. The low 7 bits are the address.
    pub fn dmi_read(&self, addr: u8) -> Result<u32, MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_read is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, None)
    }

    /// Write one DMI register. The low 7 bits are the address.
    pub fn dmi_write(&self, addr: u8, value: u32) -> Result<(), MachineError> {
        if self.inner.config.has_replay_mode() {
            return Err(MachineError::Replay(
                "DebugPort::dmi_write is disallowed while --record-inputs or --replay-inputs is active"
                    .into(),
            ));
        }
        self.inner.debug.post(addr, Some(value)).map(|_| ())
    }

    /// Completed Hart turns the attached run has counted. This is the value
    /// `ExecutionResult.cycles` will report. It does not move while the hart
    /// is halted.
    pub fn completed_turns(&self) -> u64 {
        self.inner.debug.completed_turns()
    }
}

impl Clone for DebugPort {
    fn clone(&self) -> Self {
        self.inner.debug.acquire_port();
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for DebugPort {
    fn drop(&mut self) {
        if self.inner.debug.release_port() {
            self.inner.debug.close();
        }
    }
}

/// Wakes a debugger blocked in [`DebugPort`] when the run returns.
pub(crate) struct DebugSessionGuard {
    inner: Arc<Inner>,
}

impl Drop for DebugSessionGuard {
    fn drop(&mut self) {
        if self.inner.debug.attached() {
            self.inner.debug.close();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod supm_tests;

#[cfg(test)]
mod svinval_svnapot_tests;

#[cfg(test)]
mod stateen_sscofpmf_tests;

#[cfg(test)]
mod hypervisor_tests;

#[cfg(test)]
mod m7a_tests;

#[cfg(test)]
mod m7b_tests;

#[cfg(test)]
mod m7c_tests;
