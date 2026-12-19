//! Multi-hart Debug Module DMI tests (ADR-0006 §3.3.3).

use super::regs::{
    ACKHAVERESET, COMMAND, DMACTIVE, DMCONTROL, DMSTATUS, HALTREQ, HALTSUM0, HARTINFO, HASEL,
    HAWINDOW, HAWINDOWSEL, NDMRESET, PROGBUF0, RESUMEREQ,
};
use super::DebugModule;
use crate::core::RiscvCore;
use crate::memory::{MemoryInterface, SimpleMemory};
use std::sync::{Arc, Mutex};

fn make_harts(n: u32) -> Vec<RiscvCore> {
    let mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> =
        Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    (0..n)
        .map(|id| {
            let fetch = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
                crate::physical::NativeRamBackend::new(
                    Arc::new(Mutex::new(SimpleMemory::new(0x4000))),
                    0,
                    0x4000,
                ),
            )));
            let data = Arc::new(Mutex::new(crate::physical::ValidatedPhysicalAccess::new(
                crate::physical::NativeRamBackend::new(
                    Arc::new(Mutex::new(SimpleMemory::new(0x4000))),
                    0,
                    0x4000,
                ),
            )));
            let mut h = RiscvCore::new_with_physical_access_and_hart_id(
                Arc::clone(&mem),
                Arc::clone(&mem),
                fetch,
                data,
                id,
            );
            h.reset(0, 0);
            h
        })
        .collect()
}

fn hartsel_bits(h: u32) -> u32 {
    ((h & 0x3ff) << 16) | (((h >> 10) & 0x3ff) << 6)
}

#[test]
fn multi_hart_hawindow_parked_haltsum0_and_nonexistent() {
    let mut dm = DebugModule::new_for_harts(4);
    let mut harts = make_harts(4);
    // Activate DM.
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE);

    // Select hart 2 parked (mask = 0b0100).
    let parked_mask = 0b0100u32;
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | hartsel_bits(2),
    );
    let status2 = dm.dmi_read_harts(&mut harts, parked_mask, DMSTATUS);
    assert_ne!(status2 & (1 << 12), 0, "parked hart must set anyunavail");
    assert_ne!(status2 & (1 << 13), 0, "parked hart must set allunavail");
    assert_eq!(status2 & (1 << 8), 0, "parked hart must not report halted");

    // `hawindowsel` is hardwired 0.
    dm.dmi_write_harts(&mut harts, parked_mask, HAWINDOWSEL, 3);
    assert_eq!(dm.dmi_read_harts(&mut harts, parked_mask, HAWINDOWSEL), 0);

    // Halt harts {0, 1, 2} via hasel + hawindow (hart 2 is parked -> latches haltreq).
    dm.dmi_write_harts(&mut harts, parked_mask, HAWINDOW, 0b0111);
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | HASEL | HALTREQ | hartsel_bits(0),
    );
    assert!(harts[0].haltreq());
    assert!(harts[1].haltreq());
    assert!(harts[2].haltreq());
    assert!(!harts[3].haltreq());

    // Step harts 0 and 1 so they enter Debug Mode.
    let _ = harts[0].step_outcome();
    let _ = harts[1].step_outcome();
    assert!(harts[0].in_debug_mode());
    assert!(harts[1].in_debug_mode());

    // HALTSUM0 reports only available halted harts (bits 0 and 1, not parked 2).
    assert_eq!(dm.dmi_read_harts(&mut harts, parked_mask, HALTSUM0), 0b0011);
    // hartsel >= 32 reads HALTSUM0 as 0.
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | hartsel_bits(32),
    );
    assert_eq!(dm.dmi_read_harts(&mut harts, parked_mask, HALTSUM0), 0);

    // Selection including nonexistent hart 4 forces allhavereset=0, allresumeack=0.
    dm.dmi_write_harts(&mut harts, parked_mask, HAWINDOW, 0b1_0001); // 0 and 4
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | HASEL | hartsel_bits(0),
    );
    let st_mix = dm.dmi_read_harts(&mut harts, parked_mask, DMSTATUS);
    assert_ne!(st_mix & (1 << 14), 0, "anynonexistent must be set");
    assert_eq!(st_mix & (1 << 15), 0, "allnonexistent must be clear");
    assert_eq!(st_mix & (1 << 19), 0, "allhavereset must be clear");
    assert_eq!(st_mix & (1 << 17), 0, "allresumeack must be clear");

    // HARTINFO returns 0 for nonexistent hartsel=4, non-zero for existing hartsel=1.
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | hartsel_bits(4),
    );
    assert_eq!(dm.dmi_read_harts(&mut harts, parked_mask, HARTINFO), 0);
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | hartsel_bits(1),
    );
    assert_ne!(dm.dmi_read_harts(&mut harts, parked_mask, HARTINFO), 0);

    // `resumereq` on parked hart 2 clears its resumeack without resuming.
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | RESUMEREQ | hartsel_bits(2),
    );
    let st_p = dm.dmi_read_harts(&mut harts, parked_mask, DMSTATUS);
    assert_eq!(st_p & (1 << 16), 0, "parked resumereq must clear resumeack");

    // `ackhavereset` clears only selected hart.
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | ACKHAVERESET | hartsel_bits(0),
    );
    let st0 = dm.dmi_read_harts(&mut harts, parked_mask, DMSTATUS);
    assert_eq!(st0 & (1 << 18), 0);
    dm.dmi_write_harts(
        &mut harts,
        parked_mask,
        DMCONTROL,
        DMACTIVE | hartsel_bits(1),
    );
    let st1 = dm.dmi_read_harts(&mut harts, parked_mask, DMSTATUS);
    assert_ne!(st1 & (1 << 18), 0);
}

#[test]
fn multi_hart_abstract_command_latches_exec_hart_and_aborts_on_ndmreset() {
    let mut dm = DebugModule::new_for_harts(2);
    let mut harts = make_harts(2);
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE);

    // Halt both harts.
    dm.dmi_write_harts(&mut harts, 0, HAWINDOW, 0b11);
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE | HASEL | HALTREQ);
    let _ = harts[0].step_outcome();
    let _ = harts[1].step_outcome();
    harts[0].state_mut().regs[5] = 0;
    harts[1].state_mut().regs[5] = 0;

    // progbuf0 = addi x5, x5, 7 (0x0072_8293), progbuf1 = addi x5, x5, 3 (0x0032_8293).
    dm.dmi_write_harts(&mut harts, 0, PROGBUF0, 0x0072_8293);
    dm.dmi_write_harts(&mut harts, 0, PROGBUF0 + 1, 0x0032_8293);

    // Select hart 1 and start Access Register with postexec=1, transfer=0.
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE | hartsel_bits(1));
    dm.dmi_write_harts(&mut harts, 0, COMMAND, (1 << 18) | (3 << 20));
    assert!(dm.busy());
    assert_eq!(dm.exec_hart(), Some(1));

    // Change hartsel to 0 mid-command! Remaining parcels MUST stay on hart 1.
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE | hartsel_bits(0));
    assert_eq!(dm.exec_hart(), Some(1));
    while dm.advance_harts(&mut harts, 0) {}
    assert!(!dm.busy());
    assert_eq!(dm.exec_hart(), None);
    assert_eq!(harts[1].state().regs[5], 10);
    assert_eq!(harts[0].state().regs[5], 0);

    // Start another postexec command on hart 0, then assert ndmreset -> aborts with cmderr=4.
    dm.dmi_write_harts(&mut harts, 0, COMMAND, (1 << 18) | (3 << 20));
    assert!(dm.busy());
    dm.dmi_write_harts(&mut harts, 0, DMCONTROL, DMACTIVE | NDMRESET);
    assert!(!dm.busy());
    assert_eq!(dm.exec_hart(), None);
    let acs = dm.dmi_read_harts(&mut harts, 0, super::regs::ABSTRACTCS);
    assert_eq!((acs >> 8) & 0b111, 4);
}
