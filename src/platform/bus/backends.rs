//! `SystemBus` trait implementations and hart/inbound physical backend wrappers.

use super::*;

impl MemoryInterface for SystemBus {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 8) {
            return self.ram.read_dword(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Htif, addr, 1) {
            return Ok(0);
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 4) {
            return self.ram.read_word(addr - self.ram_base);
        }
        if self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::TestSyscon, addr, 4)
            && (addr - self.syscon_base).is_multiple_of(4)
        {
            return Ok(0);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 2) {
            return self.ram.read_half(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 1) {
            return self.ram.read_byte(addr - self.ram_base);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            if self.uart_typed_access_refused() {
                return Err(MemoryError::InvalidAddress(addr));
            }
            let offset = addr - self.uart_base;
            return Ok(self
                .uart
                .lock()
                .map_err(|_| MemoryError::Backend("UART lock poisoned".into()))?
                .read_reg(offset));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_word(addr)?;
        Ok((val as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_half(addr)?;
        Ok((val as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        let val = self.read_byte(addr)?;
        Ok((val as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 8) {
            return self.ram.write_dword(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Htif, addr, 1) {
            self.publish_htif_write(value);
            return Ok(());
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 4) {
            return self.ram.write_word(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::TestSyscon, addr, 4)
            && (addr - self.syscon_base).is_multiple_of(4)
        {
            if addr == self.syscon_base {
                let action = match value & 0xFFFF {
                    SYSCON_FINISHER_PASS => Some(SysconAction::Poweroff(0)),
                    SYSCON_FINISHER_FAIL => {
                        let code = value >> 16;
                        Some(SysconAction::Poweroff(if code == 0 { 1 } else { code }))
                    }
                    SYSCON_FINISHER_RESET => Some(SysconAction::Reset),
                    _ => None,
                };
                if let (Some(action), Some(callback)) = (action, self.syscon_callback.as_ref()) {
                    callback(action);
                }
            }
            return Ok(());
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        if self.regions.contains_kind(RegionKind::Ram, addr, 2) {
            return self.ram.write_half(addr - self.ram_base, value);
        }
        if self.is_ruscv_virt && self.regions.contains_kind(RegionKind::Uart, addr, 1) {
            return Err(MemoryError::InvalidAddress(addr));
        }
        Err(MemoryError::InvalidAddress(addr))
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        let result = self.write_byte_inner(addr, value);
        if result.is_ok()
            && self.is_ruscv_virt
            && self.regions.contains_kind(RegionKind::Uart, addr, 1)
            && !self.uart_typed_access_refused()
        {
            self.reconcile_in_tree_uart_irq();
        }
        result
    }

    fn size(&self) -> usize {
        self.ram_size + self.uart_size + self.clint_size
    }
}

impl NativePhysicalTarget for SystemBus {
    fn transact_native(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

impl NativeAtomicTarget for SystemBus {
    fn transact_native_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
    }
}

impl PhysicalBackend for SystemBus {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.native_transact(request)
    }
}

/// Per-hart physical backend view over the shared [`SystemBus`], tagging
/// every request and atomic envelope with `initiator_hart = Some(hart_id)`.
pub(crate) struct HartSystemBusBackend {
    bus: Arc<Mutex<SystemBus>>,
    hart_id: u32,
}

impl HartSystemBusBackend {
    pub(crate) const fn new(bus: Arc<Mutex<SystemBus>>, hart_id: u32) -> Self {
        Self { bus, hart_id }
    }
}

impl PhysicalBackend for HartSystemBusBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_from_hart(request, BlockingInitiator::Hart, Some(self.hart_id))
    }
}

impl AtomicBackend for HartSystemBusBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_atomic_by(request, Some(self.hart_id))
    }
}

/// The DM's inbound physical backend: the same bus routing and lock domain as
/// the Hart ports, marked with debug-inbound initiator provenance.
pub(crate) struct InboundSystemBusBackend {
    bus: Arc<Mutex<SystemBus>>,
}

impl InboundSystemBusBackend {
    pub(crate) const fn new(bus: Arc<Mutex<SystemBus>>) -> Self {
        Self { bus }
    }
}

impl PhysicalBackend for InboundSystemBusBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.bus
            .lock()
            .map_err(|_| PhysicalBackendError::host("System bus lock poisoned"))?
            .native_transact_from(request, BlockingInitiator::DebugInbound)
    }
}

impl AtomicBackend for SystemBus {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        self.native_transact_atomic(request)
    }
}
