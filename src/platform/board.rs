//! Declarative, rebuildable board descriptions (ADR-0006 §6.2).
//!
//! Each device registration pairs static aperture/IRQ/DMA metadata with a
//! repeatable factory closure so `MachineConfig` remains `Clone` and
//! `Machine::install` / `fresh_reset` / `ndmreset` can construct clean
//! generations deterministically.

use std::sync::Arc;

use super::device::{DmaPolicy, MmioDevice};
use super::region::IrqBinding;

/// Built-in default board identifier matching `ruscv-virt`.
pub const RUSCV_VIRT_BOARD_ID: &str = "ruscv-virt";

/// Built-in pure-Rust Reference SoC board identifier (`ruscv-ref-soc`).
pub const RUSCV_REF_SOC_BOARD_ID: &str = "ruscv-ref-soc";

/// Reset lifecycle policy for secondary harts `1..num_harts` (ADR-0006 §3.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecondaryHartResetPolicy {
    /// All harts enter `HartLifecycle::Running` at reset (default for `ruscv-virt`).
    #[default]
    AllRunnableAtReset,
    /// Hart `0` enters `Running`; harts `1..num_harts` enter `Parked` until
    /// released by `PlatformEvent::HartControl(HartControlAction::Start { .. })`.
    SecondaryParkedAtReset,
}

/// Repeatable factory building a fresh [`MmioDevice`] instance for a generation.
pub type MmioDeviceFactory = Arc<dyn Fn() -> Result<Box<dyn MmioDevice>, String> + Send + Sync>;

/// Declarative registration of one [`MmioDevice`] aperture on a [`BoardDescriptor`].
#[derive(Clone)]
pub struct BoardDeviceRegistration {
    pub name: &'static str,
    pub base: u64,
    pub size: u64,
    pub dma_policy: DmaPolicy,
    pub irq_bindings: Vec<IrqBinding>,
    pub factory: MmioDeviceFactory,
}

impl std::fmt::Debug for BoardDeviceRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardDeviceRegistration")
            .field("name", &self.name)
            .field("base", &format_args!("{:#x}", self.base))
            .field("size", &format_args!("{:#x}", self.size))
            .field("dma_policy", &self.dma_policy)
            .field("irq_bindings", &self.irq_bindings)
            .finish()
    }
}

impl BoardDeviceRegistration {
    /// Creates a new declarative device registration with no DMA and no IRQs.
    pub fn new<F>(name: &'static str, base: u64, size: u64, factory: F) -> Self
    where
        F: Fn() -> Result<Box<dyn MmioDevice>, String> + Send + Sync + 'static,
    {
        Self {
            name,
            base,
            size,
            dma_policy: DmaPolicy::None,
            irq_bindings: Vec::new(),
            factory: Arc::new(factory),
        }
    }

    /// Sets the inbound DMA policy for this device.
    pub fn with_dma_policy(mut self, policy: DmaPolicy) -> Self {
        self.dma_policy = policy;
        self
    }

    /// Adds one local-IRQ-bit to PLIC-source binding.
    pub fn with_irq(mut self, local_irq_bit: u8, plic_source: u32) -> Self {
        self.irq_bindings.push(IrqBinding {
            local_irq_bit,
            plic_source,
        });
        self
    }

    /// Replaces all IRQ bindings for this device.
    pub fn with_irqs(mut self, bindings: Vec<IrqBinding>) -> Self {
        self.irq_bindings = bindings;
        self
    }
}

/// Rebuildable declarative board topology (`ruscv-virt`, `ruscv-ref-soc`, or custom board).
#[derive(Clone, Debug)]
pub struct BoardDescriptor {
    id: Arc<str>,
    is_builtin_ruscv_virt: bool,
    is_builtin_ruscv_ref_soc: bool,
    plic_num_sources: u32,
    secondary_hart_reset_policy: SecondaryHartResetPolicy,
    has_explicit_reset_policy: bool,
    reset_vector: Option<u64>,
    fixed_ram_base: Option<u64>,
    warm_reboot_on_syscon_reset: bool,
    boot_rom: Option<Arc<[u8]>>,
    boot_flash: Option<Arc<[u8]>>,
    boot_straps: u64,
    devices: Vec<BoardDeviceRegistration>,
}

impl BoardDescriptor {
    /// Built-in default `ruscv-virt` board descriptor.
    ///
    /// Its built-in peripherals (`TestSyscon`, `Clint`, `Plic`, `PlicGateway`,
    /// `Uart16550`, optional `VirtioMmioBlk`, and `Htif`) are wired through
    /// `MmioDevice` registrations inside `SystemBus` while retaining
    /// compatibility with `SystemBusConfig`, `DeviceTargets`, and `N = 1`
    /// `RamSlot` first-match priority.
    pub fn ruscv_virt() -> Self {
        Self {
            id: Arc::from(RUSCV_VIRT_BOARD_ID),
            is_builtin_ruscv_virt: true,
            is_builtin_ruscv_ref_soc: false,
            plic_num_sources: super::SYSTEM_BUS_PLIC_NUM_SOURCES,
            secondary_hart_reset_policy: SecondaryHartResetPolicy::AllRunnableAtReset,
            has_explicit_reset_policy: true,
            reset_vector: None,
            fixed_ram_base: None,
            warm_reboot_on_syscon_reset: false,
            boot_rom: None,
            boot_flash: None,
            boot_straps: 0,
            devices: Vec::new(),
        }
    }

    /// Built-in pure-Rust Reference SoC (`ruscv-ref-soc`) board descriptor
    /// (ADR-0006 §6.2).
    ///
    /// Fails closed if `boot_rom` exceeds 64 KiB or `boot_flash` exceeds 32 MiB.
    pub fn ruscv_ref_soc(
        boot_rom: Arc<[u8]>,
        boot_flash: Option<Arc<[u8]>>,
        boot_straps: u64,
    ) -> Result<Self, String> {
        if boot_rom.len() > super::REF_SOC_BOOT_ROM_SIZE {
            return Err(format!(
                "BootRom image size {} bytes exceeds {}-byte window",
                boot_rom.len(),
                super::REF_SOC_BOOT_ROM_SIZE
            ));
        }
        if let Some(ref flash) = boot_flash {
            if flash.len() > super::REF_SOC_BOOT_FLASH_SIZE {
                return Err(format!(
                    "BootFlash image size {} bytes exceeds {}-byte window",
                    flash.len(),
                    super::REF_SOC_BOOT_FLASH_SIZE
                ));
            }
        }
        Ok(Self {
            id: Arc::from(RUSCV_REF_SOC_BOARD_ID),
            is_builtin_ruscv_virt: false,
            is_builtin_ruscv_ref_soc: true,
            plic_num_sources: super::REF_SOC_PLIC_NUM_SOURCES,
            secondary_hart_reset_policy: SecondaryHartResetPolicy::SecondaryParkedAtReset,
            has_explicit_reset_policy: true,
            reset_vector: Some(super::REF_SOC_BOOT_ROM_BASE),
            fixed_ram_base: Some(super::REF_SOC_RAM_BASE),
            warm_reboot_on_syscon_reset: true,
            boot_rom: Some(boot_rom),
            boot_flash,
            boot_straps,
            devices: Vec::new(),
        })
    }

    /// Starts a custom board descriptor that contains only the explicitly
    /// registered [`MmioDevice`] apertures (plus optional internal CLINT/PLIC
    /// state for timekeeping and IRQ routing).
    ///
    /// Custom boards reject `Transport::Tlm` and `PlatformKind::Flat` with
    /// `MachineError::UnsupportedTransport`, and reject any RAM/MMIO overlap.
    pub fn custom(id: impl Into<Arc<str>>, plic_num_sources: u32) -> Self {
        Self {
            id: id.into(),
            is_builtin_ruscv_virt: false,
            is_builtin_ruscv_ref_soc: false,
            plic_num_sources,
            secondary_hart_reset_policy: SecondaryHartResetPolicy::AllRunnableAtReset,
            has_explicit_reset_policy: false,
            reset_vector: None,
            fixed_ram_base: None,
            warm_reboot_on_syscon_reset: false,
            boot_rom: None,
            boot_flash: None,
            boot_straps: 0,
            devices: Vec::new(),
        }
    }

    /// Registers an additional [`MmioDevice`] on this board.
    ///
    /// Calling this on [`Self::ruscv_virt`] or [`Self::ruscv_ref_soc`] marks
    /// the resulting descriptor as a custom board.
    pub fn with_device(mut self, device: BoardDeviceRegistration) -> Self {
        self.is_builtin_ruscv_virt = false;
        self.is_builtin_ruscv_ref_soc = false;
        self.devices.push(device);
        self
    }

    /// Sets the board identifier string.
    pub fn with_id(mut self, id: impl Into<Arc<str>>) -> Self {
        let id = id.into();
        if id.as_ref() != RUSCV_VIRT_BOARD_ID {
            self.is_builtin_ruscv_virt = false;
        }
        if id.as_ref() != RUSCV_REF_SOC_BOARD_ID {
            self.is_builtin_ruscv_ref_soc = false;
        }
        self.id = id;
        self
    }

    /// Explicitly sets the board's default [`SecondaryHartResetPolicy`].
    pub fn with_secondary_hart_reset_policy(mut self, policy: SecondaryHartResetPolicy) -> Self {
        self.secondary_hart_reset_policy = policy;
        self.has_explicit_reset_policy = true;
        self
    }

    /// Overrides the board's fixed Hart `0` reset vector.
    pub fn with_reset_vector(mut self, addr: Option<u64>) -> Self {
        self.reset_vector = addr;
        self
    }

    /// Overrides the board's fixed guest DRAM base address.
    pub fn with_fixed_ram_base(mut self, base: Option<u64>) -> Self {
        self.fixed_ram_base = base;
        self
    }

    /// Enables or disables in-run `ResetKind::Software` warm reboot on
    /// `PlatformEvent::SysconReset` (defaults to `false` on `ruscv-virt` and
    /// custom boards, `true` on `ruscv-ref-soc`).
    pub fn with_warm_reboot_on_syscon_reset(mut self, enabled: bool) -> Self {
        self.warm_reboot_on_syscon_reset = enabled;
        self
    }

    /// Sets the immutable `BootRom` image payload (validated `<= 64 KiB`).
    pub fn with_boot_rom(mut self, boot_rom: Arc<[u8]>) -> Result<Self, String> {
        if boot_rom.len() > super::REF_SOC_BOOT_ROM_SIZE {
            return Err(format!(
                "BootRom image size {} bytes exceeds {}-byte window",
                boot_rom.len(),
                super::REF_SOC_BOOT_ROM_SIZE
            ));
        }
        self.boot_rom = Some(boot_rom);
        Ok(self)
    }

    /// Sets the immutable `BootFlash` image payload (validated `<= 32 MiB`).
    pub fn with_boot_flash(mut self, boot_flash: Arc<[u8]>) -> Result<Self, String> {
        if boot_flash.len() > super::REF_SOC_BOOT_FLASH_SIZE {
            return Err(format!(
                "BootFlash image size {} bytes exceeds {}-byte window",
                boot_flash.len(),
                super::REF_SOC_BOOT_FLASH_SIZE
            ));
        }
        self.boot_flash = Some(boot_flash);
        Ok(self)
    }

    /// Sets the read-only 64-bit boot-mode straps value exposed by `CrgSyscon`.
    pub fn with_boot_straps(mut self, boot_straps: u64) -> Self {
        self.boot_straps = boot_straps;
        self
    }

    /// Board identifier string.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns `true` only for the unmodified built-in `ruscv-virt` board.
    pub fn is_ruscv_virt(&self) -> bool {
        self.is_builtin_ruscv_virt
    }

    /// Returns `true` only for the unmodified built-in `ruscv-ref-soc` board.
    pub fn is_ruscv_ref_soc(&self) -> bool {
        self.is_builtin_ruscv_ref_soc
    }

    /// Validates the fixed ADR-0006 §6.2 contract for the built-in
    /// `ruscv-ref-soc` board against public setter overrides.
    pub(crate) fn validate_builtin_ruscv_ref_soc(&self) -> Result<(), String> {
        if !self.is_builtin_ruscv_ref_soc {
            return Ok(());
        }
        if self.boot_rom.is_none() {
            return Err("ruscv-ref-soc requires a BootRom image".into());
        }
        if self.reset_vector != Some(super::REF_SOC_BOOT_ROM_BASE) {
            return Err(format!(
                "ruscv-ref-soc requires fixed reset_vector {:#018x}, got {:?}; use BoardDescriptor::custom(...) for custom reset addresses",
                super::REF_SOC_BOOT_ROM_BASE,
                self.reset_vector
            ));
        }
        if self.fixed_ram_base != Some(super::REF_SOC_RAM_BASE) {
            return Err(format!(
                "ruscv-ref-soc requires fixed DRAM base {:#018x}, got {:?}; use BoardDescriptor::custom(...) for custom RAM bases",
                super::REF_SOC_RAM_BASE,
                self.fixed_ram_base
            ));
        }
        if self.secondary_hart_reset_policy != SecondaryHartResetPolicy::SecondaryParkedAtReset {
            return Err(
                "ruscv-ref-soc requires SecondaryHartResetPolicy::SecondaryParkedAtReset".into(),
            );
        }
        if !self.warm_reboot_on_syscon_reset {
            return Err("ruscv-ref-soc requires warm_reboot_on_syscon_reset == true".into());
        }
        Ok(())
    }

    /// Total number of PLIC source slots (`0` reserved; usable IDs are `1..num_sources`).
    pub fn plic_num_sources(&self) -> u32 {
        self.plic_num_sources
    }

    /// Default secondary-hart reset lifecycle policy declared by this board.
    pub fn secondary_hart_reset_policy(&self) -> SecondaryHartResetPolicy {
        self.secondary_hart_reset_policy
    }

    /// Whether this board declared an explicit default reset policy that
    /// `MachineConfig::with_board` should apply.
    pub fn has_explicit_reset_policy(&self) -> bool {
        self.has_explicit_reset_policy
    }

    /// Fixed Hart `0` reset vector, when declared by the board (`0x0001_0000` on `ruscv-ref-soc`).
    pub fn reset_vector(&self) -> Option<u64> {
        self.reset_vector
    }

    /// Fixed shared DRAM base address, when declared by the board (`0x8000_0000` on `ruscv-ref-soc`).
    pub fn fixed_ram_base(&self) -> Option<u64> {
        self.fixed_ram_base
    }

    /// Whether `PlatformEvent::SysconReset` triggers an in-run warm software
    /// reboot instead of terminating with exit code `0`.
    pub fn warm_reboot_on_syscon_reset(&self) -> bool {
        self.warm_reboot_on_syscon_reset
    }

    /// Immutable `BootRom` image payload, if configured.
    pub fn boot_rom(&self) -> Option<&Arc<[u8]>> {
        self.boot_rom.as_ref()
    }

    /// Immutable `BootFlash` image payload, if configured.
    pub fn boot_flash(&self) -> Option<&Arc<[u8]>> {
        self.boot_flash.as_ref()
    }

    /// Read-only 64-bit boot-mode straps value.
    pub fn boot_straps(&self) -> u64 {
        self.boot_straps
    }

    /// Extra or custom device registrations declared on this board.
    pub fn devices(&self) -> &[BoardDeviceRegistration] {
        &self.devices
    }
}

/// Plain-data canonical parameters of a built-in board, used by the
/// exact-built-in predicate and checkpoint reconstruction (ADR-0007 §6.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltinBoardDeviceParams {
    pub(crate) name: String,
    pub(crate) base: u64,
    pub(crate) size: u64,
    pub(crate) dma_policy: DmaPolicy,
    pub(crate) irq_bindings: Vec<IrqBinding>,
}

/// Plain-data snapshot of a built-in [`BoardDescriptor`]'s construction fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltinBoardParams {
    pub(crate) plic_num_sources: u32,
    pub(crate) secondary_hart_reset_policy: SecondaryHartResetPolicy,
    pub(crate) has_explicit_reset_policy: bool,
    pub(crate) reset_vector: Option<u64>,
    pub(crate) fixed_ram_base: Option<u64>,
    pub(crate) warm_reboot_on_syscon_reset: bool,
    pub(crate) boot_rom: Option<Arc<[u8]>>,
    pub(crate) boot_flash: Option<Arc<[u8]>>,
    pub(crate) boot_straps: u64,
    pub(crate) devices: Vec<BuiltinBoardDeviceParams>,
}

impl BoardDescriptor {
    /// Captures the plain-data construction parameters of this board.
    pub(crate) fn builtin_parameters(&self) -> BuiltinBoardParams {
        let BoardDescriptor {
            id: _,
            is_builtin_ruscv_virt: _,
            is_builtin_ruscv_ref_soc: _,
            plic_num_sources,
            secondary_hart_reset_policy,
            has_explicit_reset_policy,
            reset_vector,
            fixed_ram_base,
            warm_reboot_on_syscon_reset,
            boot_rom,
            boot_flash,
            boot_straps,
            devices,
        } = self;
        BuiltinBoardParams {
            plic_num_sources: *plic_num_sources,
            secondary_hart_reset_policy: *secondary_hart_reset_policy,
            has_explicit_reset_policy: *has_explicit_reset_policy,
            reset_vector: *reset_vector,
            fixed_ram_base: *fixed_ram_base,
            warm_reboot_on_syscon_reset: *warm_reboot_on_syscon_reset,
            boot_rom: boot_rom.clone(),
            boot_flash: boot_flash.clone(),
            boot_straps: *boot_straps,
            devices: devices
                .iter()
                .map(|device| {
                    let BoardDeviceRegistration {
                        name,
                        base,
                        size,
                        dma_policy,
                        irq_bindings,
                        factory: _,
                    } = device;
                    BuiltinBoardDeviceParams {
                        name: (*name).to_string(),
                        base: *base,
                        size: *size,
                        dma_policy: *dma_policy,
                        irq_bindings: irq_bindings.clone(),
                    }
                })
                .collect(),
        }
    }

    /// Builds the canonical built-in descriptor for `id` and applies the
    /// recorded plain-data parameters through the public setters.
    pub(crate) fn build_canonical_builtin(
        id: &str,
        params: &BuiltinBoardParams,
    ) -> Result<Self, String> {
        let mut board = match id {
            RUSCV_VIRT_BOARD_ID => Self::ruscv_virt(),
            RUSCV_REF_SOC_BOARD_ID => {
                let boot_rom = params
                    .boot_rom
                    .clone()
                    .ok_or_else(|| "ruscv-ref-soc requires BootRom bytes".to_string())?;
                Self::ruscv_ref_soc(boot_rom, params.boot_flash.clone(), params.boot_straps)?
            }
            other => return Err(format!("unknown built-in board id '{other}'")),
        };
        board = board.with_secondary_hart_reset_policy(params.secondary_hart_reset_policy);
        board = board.with_reset_vector(params.reset_vector);
        board = board.with_fixed_ram_base(params.fixed_ram_base);
        board = board.with_warm_reboot_on_syscon_reset(params.warm_reboot_on_syscon_reset);
        if let Some(rom) = params.boot_rom.clone() {
            board = board.with_boot_rom(rom)?;
        }
        if let Some(flash) = params.boot_flash.clone() {
            board = board.with_boot_flash(flash)?;
        }
        board = board.with_boot_straps(params.boot_straps);
        if id == RUSCV_REF_SOC_BOARD_ID {
            board.validate_builtin_ruscv_ref_soc()?;
        }
        Ok(board)
    }

    /// Exact-built-in predicate required at checkpoint time (ADR-0007 §6.4).
    ///
    /// Builds the canonical descriptor for `recorded_id` with the recorded
    /// plain-data parameters and compares every field, including the device
    /// registration list's plain-data part, using exhaustive destructuring
    /// without `..`.  A field added to `BoardDescriptor` is a compile error
    /// until this predicate handles it.
    pub(crate) fn is_exact_builtin(
        &self,
        recorded_id: &str,
        recorded: &BuiltinBoardParams,
    ) -> bool {
        let Ok(canonical) = Self::build_canonical_builtin(recorded_id, recorded) else {
            return false;
        };
        let BoardDescriptor {
            id: self_id,
            is_builtin_ruscv_virt: self_virt,
            is_builtin_ruscv_ref_soc: self_ref,
            plic_num_sources: self_sources,
            secondary_hart_reset_policy: self_policy,
            has_explicit_reset_policy: self_explicit,
            reset_vector: self_reset_vector,
            fixed_ram_base: self_ram_base,
            warm_reboot_on_syscon_reset: self_warm,
            boot_rom: self_rom,
            boot_flash: self_flash,
            boot_straps: self_straps,
            devices: self_devices,
        } = self;
        let BoardDescriptor {
            id: canonical_id,
            is_builtin_ruscv_virt: canonical_virt,
            is_builtin_ruscv_ref_soc: canonical_ref,
            plic_num_sources: canonical_sources,
            secondary_hart_reset_policy: canonical_policy,
            has_explicit_reset_policy: canonical_explicit,
            reset_vector: canonical_reset_vector,
            fixed_ram_base: canonical_ram_base,
            warm_reboot_on_syscon_reset: canonical_warm,
            boot_rom: canonical_rom,
            boot_flash: canonical_flash,
            boot_straps: canonical_straps,
            devices: canonical_devices,
        } = &canonical;
        if self_id.as_ref() != canonical_id.as_ref()
            || self_virt != canonical_virt
            || self_ref != canonical_ref
            || self_sources != canonical_sources
            || self_policy != canonical_policy
            || self_explicit != canonical_explicit
            || self_reset_vector != canonical_reset_vector
            || self_ram_base != canonical_ram_base
            || self_warm != canonical_warm
            || self_rom != canonical_rom
            || self_flash != canonical_flash
            || self_straps != canonical_straps
            || self_devices.len() != canonical_devices.len()
        {
            return false;
        }
        // Require a still-built-in flag and compare each device registration's
        // plain-data part (factory closures cannot be compared).
        if !self_virt && !self_ref {
            return false;
        }
        for (live, canonical) in self_devices.iter().zip(canonical_devices.iter()) {
            let BoardDeviceRegistration {
                name: live_name,
                base: live_base,
                size: live_size,
                dma_policy: live_dma,
                irq_bindings: live_irq,
                factory: _,
            } = live;
            let BoardDeviceRegistration {
                name: canonical_name,
                base: canonical_base,
                size: canonical_size,
                dma_policy: canonical_dma,
                irq_bindings: canonical_irq,
                factory: _,
            } = canonical;
            if live_name != canonical_name
                || live_base != canonical_base
                || live_size != canonical_size
                || live_dma != canonical_dma
                || live_irq != canonical_irq
            {
                return false;
            }
        }
        true
    }

    /// Reconstructs a built-in descriptor from a recorded id and plain-data
    /// parameters, rejecting any parameter that does not describe that exact
    /// built-in board.
    pub(crate) fn from_builtin_parameters(
        id: &str,
        params: &BuiltinBoardParams,
    ) -> Result<Self, String> {
        let board = Self::build_canonical_builtin(id, params)?;
        if board.builtin_parameters() != *params {
            return Err(format!(
                "recorded board parameters do not describe the built-in '{id}' board"
            ));
        }
        Ok(board)
    }
}

impl Default for BoardDescriptor {
    fn default() -> Self {
        Self::ruscv_virt()
    }
}
