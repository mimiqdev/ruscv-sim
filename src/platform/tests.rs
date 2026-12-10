use super::*;
use crate::memory::{MemoryInterface, SimpleMemory};
use crate::peripherals::Uart16550;
use std::sync::{Arc, Mutex};

#[test]
fn region_map_lookup_keeps_ram_priority_and_gates_virtio_blk() {
    let cfg = SystemBusConfig::new(0x8000_0000, 0x1_0000);
    let mut map = RegionMap::new(vec![
        AddressRegion::new(cfg.ram_base, cfg.ram_size, RegionKind::Ram),
        AddressRegion::new(cfg.clint_base, cfg.clint_size, RegionKind::Clint),
        AddressRegion::new(cfg.plic_base, cfg.plic_size, RegionKind::Plic),
        AddressRegion::new(cfg.gateway_base, 4, RegionKind::PlicGateway),
        AddressRegion::new(cfg.syscon_base, cfg.syscon_size, RegionKind::TestSyscon),
        AddressRegion::new(
            cfg.virtio_blk_base,
            cfg.virtio_blk_size,
            RegionKind::VirtioBlk,
        ),
        AddressRegion::new(cfg.uart_base, cfg.uart_size, RegionKind::Uart),
        AddressRegion::new(cfg.htif_base, cfg.htif_size, RegionKind::Htif),
    ]);

    assert_eq!(map.lookup_kind(0x8000_0000, 8), Some(RegionKind::Ram));
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_CLINT_BASE, 8),
        Some(RegionKind::Clint)
    );
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_PLIC_BASE, 4),
        Some(RegionKind::Plic)
    );
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_PLIC_GATEWAY, 4),
        Some(RegionKind::PlicGateway)
    );
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_SYSCON_BASE, 4),
        Some(RegionKind::TestSyscon)
    );
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_UART_BASE, 1),
        Some(RegionKind::Uart)
    );
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_HTIF_BASE, 8),
        Some(RegionKind::Htif)
    );
    assert_eq!(map.lookup_kind(SYSTEM_BUS_VIRTIO_BLK_BASE, 4), None);
    assert!(!map.contains_device(SYSTEM_BUS_VIRTIO_BLK_BASE, 4));

    map.enable_virtio_blk();
    assert_eq!(
        map.lookup_kind(SYSTEM_BUS_VIRTIO_BLK_BASE, 4),
        Some(RegionKind::VirtioBlk)
    );
    assert!(map.contains_device(SYSTEM_BUS_VIRTIO_BLK_BASE, 4));
    assert!(!RegionKind::Ram.is_device());
    assert!(RegionKind::Uart.is_device());
}

#[test]
fn region_map_falls_through_when_ram_does_not_cover_full_span() {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(4)));
    let uart = Arc::new(Mutex::new(Uart16550::new(SYSTEM_BUS_UART_BASE)));
    let bus = SystemBus::new(ram, uart, SYSTEM_BUS_HTIF_BASE, 4);

    assert_eq!(
        bus.regions().lookup_kind(SYSTEM_BUS_HTIF_BASE, 4),
        Some(RegionKind::Ram)
    );
    assert_eq!(
        bus.regions().lookup_kind(SYSTEM_BUS_HTIF_BASE, 8),
        Some(RegionKind::Htif)
    );
    assert_eq!(bus.read_dword(SYSTEM_BUS_HTIF_BASE).unwrap(), 0);
}

#[test]
fn htif_exit_code_decodes_standard_and_alternative_formats() {
    assert_eq!(try_extract_exit_code(0), None);
    assert_eq!(try_extract_exit_code(1), Some(0));
    assert_eq!(try_extract_exit_code((7 << 1) | 1), Some(7));
    assert_eq!(try_extract_exit_code((1u64 << 63) | 42), Some(42));
    assert_eq!(try_extract_exit_code(2), None);
}
