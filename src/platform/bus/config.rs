//! `SystemBus` address-map configuration, slot backends, and event/IRQ carrier types.

use super::*;

/// Static physical address-map configuration for [`SystemBus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemBusConfig {
    pub ram_base: u64,
    pub ram_size: usize,
    pub uart_base: u64,
    pub uart_size: usize,
    pub htif_base: u64,
    pub htif_size: usize,
    pub clint_base: u64,
    pub clint_size: usize,
    pub plic_base: u64,
    pub plic_size: usize,
    pub gateway_base: u64,
    pub syscon_base: u64,
    pub syscon_size: usize,
    pub virtio_blk_base: u64,
    pub virtio_blk_size: usize,
}

impl SystemBusConfig {
    /// Creates a standard `SystemBus` address map with the given guest-RAM window.
    pub const fn new(ram_base: u64, ram_size: usize) -> Self {
        Self {
            ram_base,
            ram_size,
            uart_base: SYSTEM_BUS_UART_BASE,
            uart_size: SYSTEM_BUS_UART_WINDOW,
            htif_base: SYSTEM_BUS_HTIF_BASE,
            htif_size: SYSTEM_BUS_HTIF_SIZE,
            clint_base: SYSTEM_BUS_CLINT_BASE,
            clint_size: SYSTEM_BUS_CLINT_SIZE,
            plic_base: SYSTEM_BUS_PLIC_BASE,
            plic_size: SYSTEM_BUS_PLIC_SIZE,
            gateway_base: SYSTEM_BUS_PLIC_GATEWAY,
            syscon_base: SYSTEM_BUS_SYSCON_BASE,
            syscon_size: SYSTEM_BUS_SYSCON_SIZE,
            virtio_blk_base: SYSTEM_BUS_VIRTIO_BLK_BASE,
            virtio_blk_size: SYSTEM_BUS_VIRTIO_BLK_SIZE,
        }
    }

    pub(super) fn build_region_map(&self) -> RegionMap {
        RegionMap::new(vec![
            AddressRegion::new(self.ram_base, self.ram_size, RegionKind::Ram),
            AddressRegion::new(self.clint_base, self.clint_size, RegionKind::Clint),
            AddressRegion::new(self.plic_base, self.plic_size, RegionKind::Plic),
            AddressRegion::new(self.gateway_base, 4, RegionKind::PlicGateway),
            AddressRegion::new(self.syscon_base, self.syscon_size, RegionKind::TestSyscon),
            AddressRegion::new(
                self.virtio_blk_base,
                self.virtio_blk_size,
                RegionKind::VirtioBlk,
            ),
            AddressRegion::new(self.uart_base, self.uart_size, RegionKind::Uart),
            AddressRegion::new(self.htif_base, self.htif_size, RegionKind::Htif),
        ])
    }
}

/// Decoded action emitted by a guest write to the SiFive Test Finisher window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysconAction {
    /// Clean poweroff or failure exit with code (`0` for `FINISHER_PASS`).
    Poweroff(u32),
    /// System reset (`FINISHER_RESET`).
    Reset,
}

/// Lines the platform presents to a hart at an instruction boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentedInterruptLines {
    pub msip: bool,
    pub mtip: bool,
    pub meip: bool,
    pub seip: bool,
}

impl PresentedInterruptLines {
    pub(crate) const fn clear() -> Self {
        Self {
            msip: false,
            mtip: false,
            meip: false,
            seip: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuiltinSlotKind {
    None,
    Clint,
    Plic,
    Aplic,
    Uart16550,
    Htif,
    TestSyscon,
    PlicGateway,
    VirtioBlk,
}

pub(super) enum SlotBackend {
    Device(Mutex<Box<dyn MmioDevice>>),
    DirectClint,
    DirectPlic,
    DirectAplicRoot,
    DirectAplicSupervisor,
}

pub(super) struct MmioDeviceSlot {
    pub(super) device: SlotBackend,
    pub(super) builtin: BuiltinSlotKind,
    pub(super) base: u64,
    pub(super) size: u64,
    pub(super) dma_policy: DmaPolicy,
    pub(super) irq_bindings: Vec<IrqBinding>,
    pub(super) last_irq_mask: u32,
}

impl MmioDeviceSlot {
    #[inline]
    pub(super) fn device_mut(&mut self) -> Option<&mut dyn MmioDevice> {
        match &mut self.device {
            SlotBackend::Device(m) => Some(
                m.get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut(),
            ),
            SlotBackend::DirectClint
            | SlotBackend::DirectPlic
            | SlotBackend::DirectAplicRoot
            | SlotBackend::DirectAplicSupervisor => None,
        }
    }

    #[inline]
    pub(super) fn device_name(&self) -> &'static str {
        match &self.device {
            SlotBackend::Device(m) => m
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .name(),
            SlotBackend::DirectClint => "clint",
            SlotBackend::DirectPlic => "plic",
            SlotBackend::DirectAplicRoot => "aplic-m",
            SlotBackend::DirectAplicSupervisor => "aplic-s",
        }
    }

    #[inline]
    pub(super) fn next_deadline(&self) -> Option<u64> {
        match &self.device {
            SlotBackend::Device(m) => m
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next_deadline(),
            SlotBackend::DirectClint
            | SlotBackend::DirectPlic
            | SlotBackend::DirectAplicRoot
            | SlotBackend::DirectAplicSupervisor => None,
        }
    }

    #[inline]
    pub(super) fn is_direct_clint(&self) -> bool {
        matches!(self.device, SlotBackend::DirectClint)
    }

    #[inline]
    pub(super) fn is_direct_plic(&self) -> bool {
        matches!(self.device, SlotBackend::DirectPlic)
    }

    #[inline]
    pub(super) fn direct_aplic_domain(&self) -> Option<crate::peripherals::aplic::AplicDomain> {
        match self.device {
            SlotBackend::DirectAplicRoot => Some(crate::peripherals::aplic::AplicDomain::Root),
            SlotBackend::DirectAplicSupervisor => {
                Some(crate::peripherals::aplic::AplicDomain::Supervisor)
            }
            _ => None,
        }
    }
}

/// delay D5: the Platform's time at one point of a device completion.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceTimes {
    /// Committed `mtime`.
    pub(crate) committed: u64,
    /// The quantum's uncommitted local offset.
    pub(crate) local_offset: u64,
    /// The open turn's pending transport ticks.
    pub(crate) pending_ticks: u64,
}

/// Outcome of `SystemBus::admit_due_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DueEventOutcome {
    pub(crate) warm_reset: Option<ResetKind>,
    pub(crate) has_terminal_event: bool,
}

impl DueEventOutcome {
    pub(crate) fn terminal_or_reset(self) -> bool {
        self.has_terminal_event || self.warm_reset.is_some()
    }
}
