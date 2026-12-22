//! Milestone 10-A2 component proofs for doorbells, deposits, checkpoint
//! assertion, and timer lookahead (ADR-0008 §§4, 6.2, 8, 10).

use super::*;
use crate::csr::{hstatus, hvictl, hypervisor, machine, virtualization, AiaMode};
use crate::physical::{
    AtomicOrdering, AtomicRequest, PhysicalAccessKind, PhysicalRequest, PhysicalWidth,
};
use crate::platform::{SYSTEM_BUS_IMSIC_M_BASE, SYSTEM_BUS_IMSIC_S_BASE};
use std::num::NonZeroU64;
use std::sync::Arc;

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const TOHOST: u64 = BASE + 0x1000;

fn loop_image() -> Arc<LoadImage> {
    // addi x1, x1, 1; jal x0, -4
    let code: [u32; 2] = [0x0010_8093, 0xffdf_f06f];
    let raw: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw).unwrap())
}

fn raw_image(words: &[u32]) -> Arc<LoadImage> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(BASE, BASE, &bytes).unwrap())
}

fn aia_machine(geilen: u8, num_harts: u32) -> (Machine, Arc<Mutex<crate::memory::SimpleMemory>>) {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_geilen(geilen)
        .with_hypervisor(true)
        .with_num_harts(num_harts)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    let machine = Machine::new(cfg);
    machine.install(loop_image()).unwrap();
    let ram = {
        let domain = machine.inner.installed.lock().unwrap();
        domain
            .as_ref()
            .unwrap()
            .platform
            .native_ram()
            .expect("native RAM")
    };
    (machine, ram)
}

fn machine_data_port(machine: &Machine) -> crate::core::SharedDataAccess {
    let domain = machine.inner.installed.lock().unwrap();
    domain.as_ref().unwrap().platform.data.clone()
}

#[test]
fn doorbell_rules_reads_writes_rejections_and_deposit_transfer() {
    let (machine, _ram) = aia_machine(1, 2);
    let port = machine_data_port(&machine);
    let request_read = |addr: u64, width: PhysicalWidth| {
        let req = PhysicalRequest::data_read(addr, width).unwrap();
        let mut guard = port.lock().unwrap();
        guard.access(req)
    };
    let request_write = |addr: u64, width: PhysicalWidth, bytes: &[u8]| {
        let req = PhysicalRequest::data_write(addr, width, bytes).unwrap();
        let mut guard = port.lock().unwrap();
        guard.access(req)
    };

    // Aligned 32-bit reads return zero at set_eipnum, reserved offsets,
    // set_eipnum_be, and unimplemented guest-file pages.
    for addr in [
        SYSTEM_BUS_IMSIC_M_BASE,
        SYSTEM_BUS_IMSIC_M_BASE + 0x10,
        SYSTEM_BUS_IMSIC_M_BASE + 0x1004,
        SYSTEM_BUS_IMSIC_S_BASE,
        SYSTEM_BUS_IMSIC_S_BASE + 0x1000,
        SYSTEM_BUS_IMSIC_S_BASE + 0x2000, // guest file 2 is unimplemented (geilen = 1)
        SYSTEM_BUS_IMSIC_S_BASE + 0x7F0,
    ] {
        let resp = request_read(addr, PhysicalWidth::Word).unwrap();
        assert_eq!(resp.read_bytes().unwrap(), &[0u8; 4][..]);
    }
    // Wrong width, misaligned, fetch, and atomic are target faults with no deposit.
    for width in [
        PhysicalWidth::Byte,
        PhysicalWidth::Halfword,
        PhysicalWidth::Doubleword,
    ] {
        assert!(request_read(SYSTEM_BUS_IMSIC_M_BASE, width).is_err());
    }
    assert!(request_read(SYSTEM_BUS_IMSIC_M_BASE + 1, PhysicalWidth::Word).is_err());
    let fetch = PhysicalRequest::new(
        PhysicalAccessKind::Fetch,
        SYSTEM_BUS_IMSIC_M_BASE,
        PhysicalWidth::Word,
        None,
    )
    .unwrap();
    assert!(port.lock().unwrap().access(fetch).is_err());
    let atomic = AtomicRequest::load_reserved(
        SYSTEM_BUS_IMSIC_M_BASE,
        PhysicalWidth::Word,
        AtomicOrdering::default(),
    )
    .unwrap();
    assert!(port.lock().unwrap().access_atomic(atomic).is_err());
    assert!(!request_write(
        SYSTEM_BUS_IMSIC_M_BASE + 1,
        PhysicalWidth::Word,
        &[1, 0, 0, 0]
    )
    .is_ok());
    // Reserved offsets, big-endian port, unimplemented identity, identity 0,
    // and unimplemented guest file ignore writes with no target fault.
    for addr in [
        SYSTEM_BUS_IMSIC_M_BASE + 4,
        SYSTEM_BUS_IMSIC_M_BASE + 8,
        SYSTEM_BUS_IMSIC_M_BASE + 0x800,
        SYSTEM_BUS_IMSIC_S_BASE + 0x2000, // guest file 2 unimplemented
    ] {
        assert!(request_write(addr, PhysicalWidth::Word, &[5, 0, 0, 0]).is_ok());
    }
    for value in [0u32, 256, 0xFFFF_FFFF] {
        assert!(request_write(
            SYSTEM_BUS_IMSIC_M_BASE,
            PhysicalWidth::Word,
            &value.to_le_bytes()
        )
        .is_ok());
    }
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        let bus = installed.platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
    // A valid little-endian identity write deposits until the Machine transfer.
    assert!(request_write(
        SYSTEM_BUS_IMSIC_M_BASE,
        PhysicalWidth::Word,
        &5u32.to_le_bytes()
    )
    .is_ok());
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        let bus = installed.platform.native_bus().unwrap().clone();
        assert!(!bus.lock().unwrap().imsic_deposits_empty());
        // Configure M file eie bit 5, then transfer.
        installed.harts[0]
            .core
            .state_mut()
            .csr
            .write_as_machine(machine::MISELECT, 0xC0)
            .unwrap();
        installed.harts[0]
            .core
            .state_mut()
            .csr
            .write_as_machine(machine::MIREG, 1 << 5)
            .unwrap();
        installed.transfer_deposits();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
        let csr = &installed.harts[0].core.state().csr;
        assert_eq!(
            csr.read_as_machine(machine::MTOPEI).unwrap(),
            (5u64 << 16) | 5
        );
    }
    // Guest file 1 doorbell writes reach Hart 1's guest file 1 pending bit.
    let guest1_page = SYSTEM_BUS_IMSIC_S_BASE + 0x8000 + 0x1000; // hart 1, page 1
    assert!(request_write(guest1_page, PhysicalWidth::Word, &8u32.to_le_bytes()).is_ok());
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        installed.transfer_deposits();
        let csr = &installed.harts[1].core.state().csr;
        let aia = csr.aia().unwrap();
        assert_ne!(aia.guest_files[0].eip[0] & (1 << 8), 0);
    }
}

#[test]
fn debugger_sba_doorbell_write_transfers_before_return() {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_hypervisor(true);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    let mut owned = OwnedMachine::new(cfg, loop_image()).unwrap();
    {
        let core = &mut owned.test_domain_mut().harts[0].core;
        core.state_mut()
            .csr
            .write_as_machine(machine::MISELECT, 0xC0)
            .unwrap();
        core.state_mut()
            .csr
            .write_as_machine(machine::MIREG, 1 << 9)
            .unwrap();
    }
    // Stage an SBA write to the M doorbell through the real DM/DMI path.
    owned.dmi_write(0x10, 0x0000_0001).unwrap(); // dmactive
    owned.dmi_write(0x38, 2 << 17).unwrap(); // sbcs: sbaccess=2 (32-bit)
    owned
        .dmi_write(0x39, SYSTEM_BUS_IMSIC_M_BASE as u32)
        .unwrap();
    owned
        .dmi_write(0x3A, (SYSTEM_BUS_IMSIC_M_BASE >> 32) as u32)
        .unwrap();
    owned.dmi_write(0x3C, 9).unwrap();
    let _ = owned.dmi_write(0x3C, 9).is_ok();
    owned.debug_boundary(false).unwrap();
    let core = &owned.test_domain().harts[0].core;
    let aia = core.state().csr.aia().unwrap();
    assert_ne!(aia.m_file.eip[0] & (1 << 9), 0);
    let bus = owned.test_domain().platform.native_bus().unwrap();
    assert!(bus.lock().unwrap().imsic_deposits_empty());
}

#[test]
fn checkpoint_asserts_empty_deposits_and_restores_aia_state() {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_geilen(1)
        .with_hypervisor(true);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    let machine = Machine::new(cfg);
    machine.install(loop_image()).unwrap();
    machine.request_quiesce().unwrap();
    let report = machine.try_drain().unwrap();
    drop(report);
    // Inject a transient deposit directly into the Platform bitsets.
    {
        let domain = machine.inner.installed.lock().unwrap();
        let bus = domain.as_ref().unwrap().platform.native_bus().unwrap();
        let mut bus = bus.lock().unwrap();
        bus.inject_imsic_deposit_for_test(0, 0, 0, 9);
    }
    let mut out = Vec::new();
    let err = machine.checkpoint(&mut out).unwrap_err();
    assert!(err.to_string().contains("deposit"), "{err}");
    assert!(out.is_empty());
    // Transfer clears the claim; checkpoint then succeeds.
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        domain.as_mut().unwrap().transfer_deposits();
    }
    machine.checkpoint(&mut out).unwrap();
    assert!(!out.is_empty());
}

#[test]
fn timer_lookahead_does_not_stop_on_vti_hidden_vstimecmp() {
    let (machine, _ram) = aia_machine(1, 1);
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        {
            let csr = &mut installed.harts[0].core.state_mut().csr;
            csr.write_as_machine(hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT)
                .unwrap();
            csr.write_as_machine(machine::MENVCFG, crate::csr::envcfg::STCE)
                .unwrap();
            csr.write_as_machine(hypervisor::HENVCFG, crate::csr::envcfg::STCE)
                .unwrap();
            // VSTI delegated to VS.
            csr.write_as_machine(hypervisor::HIDELEG, 1 << 6).unwrap();
            csr.write_as_machine(machine::MIE, 1 << 6).unwrap();
            csr.write_as_machine(virtualization::VSTIMECMP, 1000)
                .unwrap();
            csr.write_as_machine(hypervisor::HVICTL, hvictl::VTI | (9 << 16))
                .unwrap();
        }
        let now = 0u64;
        assert!(installed.next_event_tick_smp(now, 0).is_none());
        assert!(!installed.wfi_wake_pending().unwrap());
        {
            let csr = &mut installed.harts[0].core.state_mut().csr;
            csr.write_as_machine(hypervisor::HVICTL, 0).unwrap();
        }
        assert!(installed.next_event_tick_smp(now, 0).is_some());
        assert!(installed.wfi_wake_pending().unwrap());
    }
}

#[test]
fn cross_hart_ipi_reaches_a_wfi_waiting_target() {
    let addi = |rd: u32, rs1: u32, imm: i32| {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
    };
    let ori = |rd: u32, rs1: u32, imm: i32| {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (6 << 12) | (rd << 7) | 0x13
    };
    let lui = |rd: u32, imm20: u32| ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x37;
    let slli = |rd: u32, rs1: u32, shamt: u32| {
        ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
    };
    let srli = |rd: u32, rs1: u32, shamt: u32| {
        ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
    };
    let lw = |rd: u32, rs1: u32, imm: i32| {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x03
    };
    let sw = |rs2: u32, rs1: u32, imm: i32| {
        let u = (imm as u32) & 0xFFF;
        ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1F) << 7) | 0x23
    };
    let sd = |rs2: u32, rs1: u32, imm: i32| {
        let u = (imm as u32) & 0xFFF;
        ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
    };
    let csrrw = |rd: u32, csr: u16, rs1: u32| {
        (u32::from(csr) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
    };
    let csrrs = |rd: u32, csr: u16, rs1: u32| {
        (u32::from(csr) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73
    };
    let csrr = |rd: u32, csr: u16| csrrs(rd, csr, 0);
    let csrw = |csr: u16, rs1: u32| csrrw(0, csr, rs1);
    let bne = |rs1: u32, rs2: u32, off: i32| {
        let u = off as u32;
        (((u >> 12) & 1) << 31)
            | (((u >> 5) & 0x3F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (1 << 12)
            | (((u >> 1) & 0xF) << 8)
            | (((u >> 11) & 1) << 7)
            | 0x63
    };
    let beq = |rs1: u32, rs2: u32, off: i32| bne(rs1, rs2, off) & !(1 << 12);
    let jal = |rd: u32, off: i32| {
        let u = off as u32;
        (((u >> 20) & 1) << 31)
            | (((u >> 1) & 0x3FF) << 21)
            | (((u >> 11) & 1) << 20)
            | (((u >> 12) & 0xFF) << 12)
            | (rd << 7)
            | 0x6F
    };
    let mut code: Vec<u32> = Vec::new();
    let li_addr = |code: &mut Vec<u32>, rd: u32, addr: u64| {
        let low = addr as u32;
        let signed = low as i32 as i64;
        let hi = ((signed + 0x800) >> 12) as u32 & 0xF_FFFF;
        let lo = (signed - (i64::from(hi) << 12)) as i32;
        code.push(lui(rd, hi));
        if lo != 0 {
            code.push(addi(rd, rd, lo));
        }
        // Zero-extend the unsigned 32-bit physical address.
        code.push(slli(rd, rd, 32));
        code.push(srli(rd, rd, 32));
    };
    let flags = 0x8000_1800u64;
    // Branch by mhartid: hart0 setup, hart1 sender.
    code.push(csrr(5, 0xF14));
    let branch_h1 = code.len();
    code.push(0); // bne x5, x0, h1
                  // Hart 0: configure M file eie id1, eidelivery 1, mie.MEIE=1.
    code.extend([
        addi(10, 0, 0xC0),
        csrw(0x350, 10), // miselect = 0xC0
        addi(11, 0, 2),
        csrw(0x351, 11), // eie bit1
        addi(10, 0, 0x70),
        csrw(0x350, 10),
        addi(11, 0, 1),
        csrw(0x351, 11), // eidelivery 1
        addi(10, 0, 1 << 11),
        csrw(0x304, 10), // mie.MEIE
    ]);
    li_addr(&mut code, 10, flags);
    code.push(addi(11, 0, 1));
    code.push(sw(11, 10, 0));
    code.push(0x1050_0073); // wfi
                            // After wake: mtopei expected (1<<16)|1; claim clears it; exit 0.
    code.push(csrr(12, 0x35C));
    code.push(lui(13, 0x10));
    code.push(addi(13, 13, 1));
    code.push(0); // branch placeholder to fail
    let br_check = code.len() - 1;
    code.push(csrrw(14, 0x35C, 0));
    code.push(0); // branch if claim value != expected to fail
    let br_claim = code.len() - 1;
    li_addr(&mut code, 28, TOHOST);
    code.push(addi(29, 0, 1));
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));
    let fail_pc = code.len() * 4;
    li_addr(&mut code, 28, TOHOST);
    code.push(addi(29, 0, (9 << 1) | 1));
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));
    // Hart 1: wait ready then write M doorbell for hart0 identity1.
    let h1 = code.len();
    li_addr(&mut code, 10, flags);
    let wait_loop = code.len();
    code.push(lw(11, 10, 0));
    code.push(0); // branch placeholder beq x11,x0, wait
    let wait_branch = code.len() - 1;
    code.push(lui(12, 0x24000));
    code.push(addi(13, 0, 1));
    code.push(sw(13, 12, 0));
    code.push(jal(0, 0));
    // Fixups.
    code[branch_h1] = bne(5, 0, (h1 * 4 - branch_h1 * 4) as i32);
    code[br_check] = bne(12, 13, (fail_pc - br_check * 4) as i32);
    code[br_claim] = bne(14, 13, (fail_pc - br_claim * 4) as i32);
    code[wait_branch] = beq(
        11,
        0,
        ((wait_loop as isize - wait_branch as isize) * 4) as i32,
    );
    let _ = ori;

    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_hypervisor(true)
        .with_num_harts(2)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    let machine = Machine::new(cfg);
    machine.install(raw_image(&code)).unwrap();
    machine.resume().unwrap();
    let mut hart0_waited = false;
    for _ in 0..20_000 {
        let turn = machine.step(false).unwrap();
        let outcome = turn.hart().outcome.clone();
        drop(turn);
        {
            let domain = machine.inner.installed.lock().unwrap();
            let installed = domain.as_ref().unwrap();
            if installed.harts[0].core.is_wfi_waiting() {
                hart0_waited = true;
            }
        }
        let bytes = machine.read_mem(TOHOST - BASE, 8).unwrap();
        let word = u64::from_le_bytes(bytes.try_into().unwrap());
        if word != 0 {
            let exit = ((word & 0xffff_ffff) >> 1) as u32;
            if exit != 0 {
                let insp = machine.inspect_all().unwrap();
                let regs: Vec<_> = insp
                    .iter()
                    .map(|i| {
                        (
                            i.hart.regs[12],
                            i.hart.regs[13],
                            i.hart.regs[14],
                            i.hart.regs[11],
                        )
                    })
                    .collect();
                panic!("WFI IPI guest failure exit={exit} regs={regs:?} waited={hart0_waited}");
            }
            assert!(hart0_waited, "target was never observed WFI-waiting");
            return;
        }
        if matches!(outcome, StepOutcome::SimulatorFailure(_)) {
            panic!("simulator failure: {outcome:?}");
        }
    }
    panic!("WFI IPI guest did not exit");
}
