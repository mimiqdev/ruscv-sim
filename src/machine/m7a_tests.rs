//! Focused M7-A unit tests for `ResetKind::Ndm` factory rebuilds and
//! `DebugHalted` precedence over `NoProgress`.

use std::sync::{Arc, Mutex};

use super::*;
use crate::elf::LoadImage;
use crate::physical::{
    PhysicalAccessKind, PhysicalBackendError, PhysicalResponseBytes, PhysicalTargetRejectionReason,
    PhysicalWidth,
};
use crate::platform::{BoardDescriptor, BoardDeviceRegistration, BusAccessContext, MmioDevice};

struct NdmProbeDevice {
    resets: Arc<Mutex<Vec<ResetKind>>>,
}

impl MmioDevice for NdmProbeDevice {
    fn name(&self) -> &'static str {
        "ndm-probe"
    }

    fn size(&self) -> u64 {
        0x100
    }

    fn reset(&mut self, kind: ResetKind) {
        self.resets.lock().unwrap().push(kind);
    }

    fn read(
        &mut self,
        _offset: u64,
        width: PhysicalWidth,
        _access: PhysicalAccessKind,
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<PhysicalResponseBytes, PhysicalBackendError> {
        Ok(PhysicalResponseBytes::from_slice(
            &[0u8; 8][..width.bytes()],
        ))
    }

    fn write(
        &mut self,
        _offset: u64,
        _width: PhysicalWidth,
        _payload: &[u8],
        _ctx: &mut BusAccessContext<'_>,
    ) -> Result<(), PhysicalBackendError> {
        Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::PermissionDenied,
            "read-only probe",
        ))
    }
}

#[test]
fn ndmreset_rebuilds_board_devices_with_reset_kind_ndm() {
    const RAM_BASE: u64 = 0x8000_0000;
    const DMCONTROL: u8 = 0x10;
    const DMACTIVE: u32 = 1 << 0;
    const NDMRESET: u32 = 1 << 1;

    let resets = Arc::new(Mutex::new(Vec::new()));
    let resets_cb = resets.clone();
    let board = BoardDescriptor::custom("ndm-test", 32).with_device(BoardDeviceRegistration::new(
        "ndm-probe",
        0x1002_0000,
        0x100,
        move || {
            Ok(Box::new(NdmProbeDevice {
                resets: resets_cb.clone(),
            }))
        },
    ));
    let raw = 0x0000_0013u32.to_le_bytes(); // nop
    let image = Arc::new(LoadImage::from_raw_binary(RAM_BASE, RAM_BASE, &raw).unwrap());
    let mut cfg = MachineConfig::new(PlatformKind::Native).with_board(board);
    cfg.ram_size_override = Some(0x10000);
    let mut owned = OwnedMachine::new(cfg, image).unwrap();
    assert_eq!(*resets.lock().unwrap(), vec![ResetKind::Por]);

    // Assert ndmreset rising edge via DMI: triggers reload_for_ndmreset -> ResetKind::Ndm!
    owned.dmi_write(DMCONTROL, DMACTIVE).unwrap();
    owned.dmi_write(DMCONTROL, DMACTIVE | NDMRESET).unwrap();
    owned.dmi_write(DMCONTROL, DMACTIVE).unwrap();
    assert_eq!(
        *resets.lock().unwrap(),
        vec![ResetKind::Por, ResetKind::Ndm]
    );
}
