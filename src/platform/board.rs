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

/// Rebuildable declarative board topology (`ruscv-virt` or custom board).
#[derive(Clone, Debug)]
pub struct BoardDescriptor {
    id: Arc<str>,
    is_builtin_ruscv_virt: bool,
    plic_num_sources: u32,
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
            plic_num_sources: super::SYSTEM_BUS_PLIC_NUM_SOURCES,
            devices: Vec::new(),
        }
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
            plic_num_sources,
            devices: Vec::new(),
        }
    }

    /// Registers an additional [`MmioDevice`] on this board.
    ///
    /// Calling this on [`Self::ruscv_virt`] marks the resulting descriptor as a
    /// custom board (`is_ruscv_virt() == false`).
    pub fn with_device(mut self, device: BoardDeviceRegistration) -> Self {
        self.is_builtin_ruscv_virt = false;
        self.devices.push(device);
        self
    }

    /// Marks this board descriptor as custom even if its ID matches
    /// [`RUSCV_VIRT_BOARD_ID`].
    pub fn with_id(mut self, id: impl Into<Arc<str>>) -> Self {
        let id = id.into();
        if id.as_ref() != RUSCV_VIRT_BOARD_ID {
            self.is_builtin_ruscv_virt = false;
        }
        self.id = id;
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

    /// Total number of PLIC source slots (`0` reserved; usable IDs are `1..num_sources`).
    pub fn plic_num_sources(&self) -> u32 {
        self.plic_num_sources
    }

    /// Extra or custom device registrations declared on this board.
    pub fn devices(&self) -> &[BoardDeviceRegistration] {
        &self.devices
    }
}

impl Default for BoardDescriptor {
    fn default() -> Self {
        Self::ruscv_virt()
    }
}
