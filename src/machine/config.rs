//! Machine configuration, boot blob/handoff metadata, hart slots, and error types.

use super::*;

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
/// mapped at `0x1000_1000` (PLIC/APLIC source `8`).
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
    /// Optional VirtIO-MMIO block device attached at `0x1000_1000` (PLIC/APLIC source `8`).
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
    /// Advanced Interrupt Architecture selection (ADR-0008 §3). Defaults to
    /// [`AiaMode::None`], which keeps the PLIC and every pre-AIA observable
    /// unchanged.
    pub aia: AiaMode,
    /// Number of guest interrupt files per Hart (`GEILEN`), `0..=7` (default
    /// `0`). A non-zero value requires [`AiaMode::AplicImsic`] and `H`.
    pub geilen: u8,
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
/// Fail-closed AIA composition rules (ADR-0008 §9).
///
/// Runs before any guest RAM is allocated. AIA supports only the built-in
/// `ruscv-virt` board on the native transport, and a non-zero `GEILEN`
/// requires the IMSIC selection, the `H` extension, and `GEILEN <= 7`.
pub(crate) fn validate_aia_config(config: &MachineConfig) -> Result<(), MachineError> {
    if config.aia == AiaMode::None {
        if config.geilen != 0 {
            return Err(MachineError::UnsupportedAia(
                "GEILEN > 0 requires AIA mode aplic-imsic".into(),
            ));
        }
        return Ok(());
    }
    if config.platform != PlatformKind::Native || !config.transport.is_native() {
        return Err(MachineError::UnsupportedAia(
            "AIA requires Transport::Native and PlatformKind::Native (TLM and Flat are unsupported)"
                .into(),
        ));
    }
    if !config.board.is_ruscv_virt() {
        return Err(MachineError::UnsupportedAia(format!(
            "AIA supports only the built-in ruscv-virt board, not '{}'",
            config.board.id()
        )));
    }
    if config.geilen > 7 {
        return Err(MachineError::UnsupportedAia(format!(
            "GEILEN {} is outside the supported range 0..=7",
            config.geilen
        )));
    }
    if config.geilen > 0 && config.aia != AiaMode::AplicImsic {
        return Err(MachineError::UnsupportedAia(
            "GEILEN > 0 requires AIA mode aplic-imsic".into(),
        ));
    }
    if config.geilen > 0 && !config.effective_hypervisor() {
        return Err(MachineError::UnsupportedAia(
            "GEILEN > 0 requires the H extension".into(),
        ));
    }
    Ok(())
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
            aia: AiaMode::None,
            geilen: 0,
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

    /// Selects the Advanced Interrupt Architecture mode (ADR-0008 §3).
    pub fn with_aia(mut self, mode: AiaMode) -> Self {
        self.aia = mode;
        self
    }

    /// Sets `GEILEN`, the number of guest interrupt files per Hart (`0..=7`).
    pub fn with_geilen(mut self, geilen: u8) -> Self {
        self.geilen = geilen;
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
    #[error("unsupported AIA configuration: {0}")]
    UnsupportedAia(String),
    #[error("checkpoint/restore refused: {0}")]
    Checkpoint(String),
    #[error(transparent)]
    Extension(#[from] crate::ext::ExtensionConfigError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
}
