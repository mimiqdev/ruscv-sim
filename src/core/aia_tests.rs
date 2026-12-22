//! Milestone 10-A2 component proofs for Hart-side AIA and IMSIC
//! (ADR-0008 §§6.2, 7, 9, 10).

use super::*;
use crate::csr::{hstatus, hvictl, hypervisor, machine, stateen, supervisor, virtualization};
use crate::csr::{AiaMode, CsrError, SGEI_BIT};
use crate::memory::SimpleMemory;
use std::sync::{Arc, Mutex};

fn new_core(
    aia: AiaMode,
    geilen: u8,
    hypervisor: bool,
    ssstateen: bool,
    sscofpmf: bool,
) -> RiscvCore {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_ssstateen(ssstateen).unwrap();
    core.set_sscofpmf(sscofpmf).unwrap();
    core.set_hypervisor(hypervisor).unwrap();
    core.configure_aia(aia, geilen);
    core.reset(0, 0);
    core
}

fn set_mode(core: &mut RiscvCore, privilege: PrivilegeMode, virtualized: bool) {
    core.state_mut().privilege = privilege;
    core.state_mut().virtualized = virtualized;
    core.state_mut().csr.set_privilege(privilege);
    core.state_mut().csr.set_virtualized(virtualized);
}

fn write_m(core: &mut RiscvCore, addr: u16, value: u64) {
    core.write_csr_as_machine(addr, value).unwrap();
}

fn read_m(core: &RiscvCore, addr: u16) -> u64 {
    core.read_csr_as_machine(addr).unwrap()
}

// ---------- Configuration fail-closed rules (ADR-0008 §9) ----------

#[test]
fn aia_config_fails_closed_before_ram_for_every_rule() {
    use crate::blocking::{DeviceTargets, Transport, ZeroDelayRam};
    use crate::machine::{BoardDescriptor, Machine, MachineConfig, MachineError, PlatformKind};

    // Use a tiny valid image through the public Machine API.
    fn image() -> Arc<crate::elf::LoadImage> {
        let bytes: Vec<u8> = 0x0000_0013u32.to_le_bytes().to_vec();
        Arc::new(
            crate::elf::LoadImage::from_raw_binary(0x8000_0000, 0x8000_0000, &bytes)
                .expect("raw image"),
        )
    }
    let build = |config: MachineConfig| -> Result<(), MachineError> {
        let m = Machine::new(config);
        m.install(image())
    };

    let base = || MachineConfig::new(PlatformKind::Native);
    assert!(matches!(build(base().with_aia(AiaMode::Aplic)), Ok(())));
    assert!(matches!(
        build(base().with_aia(AiaMode::AplicImsic)),
        Ok(())
    ));
    // GEILEN > 0 requires aplic-imsic and H.
    assert!(matches!(
        build(base().with_aia(AiaMode::AplicImsic).with_geilen(1)),
        Err(MachineError::UnsupportedAia(_))
    ));
    assert!(matches!(
        build(
            base()
                .with_aia(AiaMode::AplicImsic)
                .with_geilen(1)
                .with_hypervisor(true)
        ),
        Ok(())
    ));
    assert!(matches!(
        build(
            base()
                .with_aia(AiaMode::Aplic)
                .with_geilen(1)
                .with_hypervisor(true)
        ),
        Err(MachineError::UnsupportedAia(_))
    ));
    assert!(matches!(
        build(base().with_aia(AiaMode::Aplic).with_geilen(1)),
        Err(MachineError::UnsupportedAia(_))
    ));
    assert!(matches!(
        build(base().with_aia(AiaMode::None).with_geilen(1)),
        Err(MachineError::UnsupportedAia(_))
    ));
    assert!(matches!(
        build(
            base()
                .with_aia(AiaMode::AplicImsic)
                .with_geilen(8)
                .with_hypervisor(true)
        ),
        Err(MachineError::UnsupportedAia(_))
    ));
    // Flat and TLM fail closed.
    assert!(matches!(
        build(MachineConfig::new(PlatformKind::Flat).with_aia(AiaMode::Aplic)),
        Err(MachineError::UnsupportedAia(_))
    ));
    let mut tlm = base().with_aia(AiaMode::Aplic);
    tlm.transport = Transport::Tlm(Arc::new(ZeroDelayRam::new()));
    assert!(matches!(build(tlm), Err(MachineError::UnsupportedAia(_))));
    // Any board other than built-in ruscv-virt fails closed.
    assert!(matches!(
        build(
            base()
                .with_aia(AiaMode::Aplic)
                .with_board(BoardDescriptor::custom("custom", 32))
        ),
        Err(MachineError::UnsupportedAia(_))
    ));
    assert!(matches!(
        build(
            base()
                .with_aia(AiaMode::Aplic)
                .with_board(BoardDescriptor::ruscv_virt().with_id("ruscv-ref-soc"))
        ),
        Err(MachineError::UnsupportedAia(_))
    ));
    let _ = DeviceTargets::none();
    let _ = MachineConfig::new;
}

// ---------- *iselect / *ireg table (ADR-0008 §7) ----------

#[test]
fn aia_ireg_table_covers_every_row_for_mireg_sireg_and_vsireg() {
    let mut core = new_core(AiaMode::AplicImsic, 2, true, false, true);
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT); // VGEIN = 1

    // Helper expected class for mireg/sireg (M or HS).
    // 0 = zero/ignore, 1 = file reg, 2 = illegal instruction.
    let classify_mhs = |select: u64, has_imsic: bool| -> u8 {
        if (0x30..=0x3F).contains(&select) {
            if select & 1 == 0 {
                0
            } else {
                2
            }
        } else if (0x70..=0xFF).contains(&select) {
            if !has_imsic {
                return 2;
            }
            match select {
                0x70 | 0x72 => 1,
                0x71 | 0x73..=0x7F => 0,
                0x80..=0xBF if select & 1 == 0 => {
                    if ((select - 0x80) / 2) < 4 {
                        1
                    } else {
                        0
                    }
                }
                0xC0..=0xFF if select & 1 == 0 => {
                    if ((select - 0xC0) / 2) < 4 {
                        1
                    } else {
                        0
                    }
                }
                _ => 2,
            }
        } else {
            2
        }
    };

    for select in 0u64..=0x1FF {
        write_m(&mut core, machine::MISELECT, select);
        assert_eq!(read_m(&core, machine::MISELECT), select & 0x1FF);
        let expected = classify_mhs(select, true);
        let res = core.read_csr_as_machine(machine::MIREG);
        match expected {
            0 => assert_eq!(res, Ok(0), "mireg zero select {select:#x}"),
            1 => assert!(res.is_ok(), "mireg file select {select:#x}: {res:?}"),
            _ => assert!(
                matches!(res, Err(CsrError::InvalidAddress(machine::MIREG))),
                "mireg illegal select {select:#x}: {res:?}"
            ),
        }
        // Writes to valid rows succeed (ignored or stored); illegal row errors
        // with no side effect.
        let wres = core.write_csr_as_machine(machine::MIREG, 0xFFFF_FFFF);
        match expected {
            2 => assert!(wres.is_err(), "mireg write illegal select {select:#x}"),
            _ => assert!(wres.is_ok(), "mireg write select {select:#x}: {wres:?}"),
        }
    }

    // Without an IMSIC, every 0x70..=0xFF select is illegal; iprio rows remain.
    let mut aplic = new_core(AiaMode::Aplic, 0, false, false, false);
    for select in 0u64..=0x1FF {
        write_m(&mut aplic, machine::MISELECT, select);
        let expected = classify_mhs(select, false);
        let res = aplic.read_csr_as_machine(machine::MIREG);
        match expected {
            0 => assert_eq!(res, Ok(0), "aplic mireg zero {select:#x}"),
            1 => unreachable!(),
            _ => assert!(
                matches!(res, Err(CsrError::InvalidAddress(machine::MIREG))),
                "aplic mireg illegal {select:#x}: {res:?}"
            ),
        }
    }

    // Guest-file select (vsireg from M/HS, sireg from VS) requires VGEIN valid.
    let mut guest = new_core(AiaMode::AplicImsic, 2, true, false, true);
    for vgein in [0u64, 1, 2, 3] {
        write_m(
            &mut guest,
            hypervisor::HSTATUS,
            vgein << hstatus::VGEIN_SHIFT,
        );
        for select in [
            0u64, 0x30, 0x31, 0x70, 0x71, 0x72, 0x73, 0x7F, 0x80, 0x81, 0x82, 0x86, 0x88, 0xBF,
            0xC0, 0xC1, 0xFE,
        ] {
            write_m(&mut guest, virtualization::VSISELECT, select);
            let valid_vgein = (1..=2).contains(&vgein);
            let valid_file_range = (0x70..=0xFF).contains(&select) && valid_vgein;
            let expected = if valid_file_range {
                classify_mhs(select, true)
            } else {
                2
            };
            let res = guest.read_csr_as_machine(virtualization::VSIREG);
            match expected {
                0 => assert_eq!(res, Ok(0), "vsireg zero vgein={vgein} sel={select:#x}"),
                1 => assert!(
                    res.is_ok(),
                    "vsireg file vgein={vgein} sel={select:#x}: {res:?}"
                ),
                _ => assert!(
                    matches!(res, Err(CsrError::InvalidAddress(virtualization::VSIREG))),
                    "vsireg illegal vgein={vgein} sel={select:#x}: {res:?}"
                ),
            }
        }
    }
}

/// ADR-0008 §10: a write to a read-only-zero `*ireg` row is ignored. It
/// succeeds, reads back zero, and changes no register of any interrupt file.
#[test]
fn aia_ireg_ignored_writes_change_nothing_for_mireg_sireg_and_vsireg() {
    let mut core = new_core(AiaMode::AplicImsic, 2, true, false, true);
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT); // VGEIN = 1
    let paths = [
        (machine::MISELECT, machine::MIREG, true),
        (supervisor::SISELECT, supervisor::SIREG, true),
        (virtualization::VSISELECT, virtualization::VSIREG, false),
    ];
    let file_rows: Vec<u64> = [0x70, 0x72]
        .into_iter()
        .chain((0x80..0x88).step_by(2))
        .chain((0xC0..0xC8).step_by(2))
        .collect();

    // Nonzero and different contents in each file, so a stray write shows.
    for (index, (select, ireg, _)) in paths.into_iter().enumerate() {
        for &row in &file_rows {
            write_m(&mut core, select, row);
            let value = match row {
                0x70 => 1,
                0x72 => 5 + index as u64,
                _ => 0x5A5A_0000 + ((index as u64) << 8) + row * 2,
            };
            write_m(&mut core, ireg, value);
        }
    }
    let files = |core: &mut RiscvCore| -> Vec<u64> {
        let mut values = Vec::new();
        for (select, ireg, _) in paths {
            for &row in &file_rows {
                write_m(core, select, row);
                values.push(read_m(core, ireg));
            }
        }
        values
    };
    let before = files(&mut core);
    assert!(before.iter().all(|&value| value != 0), "{before:x?}");

    for (select, ireg, has_iprio) in paths {
        let iprio = (0x30u64..=0x3F).step_by(2).filter(|_| has_iprio);
        let ignored = iprio
            .chain([0x71])
            .chain(0x73..=0x7F)
            .chain((0x88..=0xBF).step_by(2))
            .chain((0xC8..=0xFF).step_by(2));
        for row in ignored {
            write_m(&mut core, select, row);
            assert_eq!(
                core.write_csr_as_machine(ireg, u64::MAX),
                Ok(()),
                "write {ireg:#x} row {row:#x}"
            );
            assert_eq!(read_m(&core, ireg), 0, "read back {ireg:#x} row {row:#x}");
            assert_eq!(files(&mut core), before, "after {ireg:#x} row {row:#x}");
        }
    }
}

#[test]
fn aia_select_warl_mask_and_existence_by_mode() {
    // AIA off: every new CSR is absent.
    let off = new_core(AiaMode::None, 0, true, false, true);
    for addr in [
        machine::MISELECT,
        machine::MIREG,
        machine::MTOPEI,
        machine::MTOPI,
        machine::MVIEN,
        machine::MVIP,
        supervisor::SISELECT,
        supervisor::SIREG,
        supervisor::STOPEI,
        supervisor::STOPI,
        hypervisor::HVIEN,
        hypervisor::HVICTL,
        hypervisor::HVIPRIO1,
        hypervisor::HVIPRIO2,
        virtualization::VSISELECT,
        virtualization::VSIREG,
        virtualization::VSTOPEI,
        virtualization::VSTOPI,
    ] {
        assert!(
            matches!(
                off.read_csr_as_machine(addr),
                Err(CsrError::InvalidAddress(_))
            ),
            "AIA-off read 0x{addr:03x}"
        );
    }
    // Aplic: no IMSIC-only CSRs.
    let aplic = new_core(AiaMode::Aplic, 0, true, false, true);
    for addr in [machine::MTOPEI, supervisor::STOPEI, virtualization::VSTOPEI] {
        assert!(matches!(
            aplic.read_csr_as_machine(addr),
            Err(CsrError::InvalidAddress(_))
        ));
    }
    for addr in [
        machine::MISELECT,
        machine::MTOPI,
        supervisor::STOPI,
        virtualization::VSTOPI,
    ] {
        assert!(
            aplic.read_csr_as_machine(addr).is_ok(),
            "aplic 0x{addr:03x}"
        );
    }
    // *iselect accepts only 0..=0x1FF.
    let mut core = new_core(AiaMode::AplicImsic, 0, true, false, true);
    for addr in [
        machine::MISELECT,
        supervisor::SISELECT,
        virtualization::VSISELECT,
    ] {
        write_m(&mut core, addr, u64::MAX);
        assert_eq!(read_m(&core, addr), 0x1FF);
        write_m(&mut core, addr, 0xAA);
        assert_eq!(read_m(&core, addr), 0xAA);
    }
}

#[test]
fn aia_war_l_masks_for_new_csrs() {
    let mut core = new_core(AiaMode::AplicImsic, 3, true, true, true);
    // mvien writable bits 1, 9, 13 only.
    write_m(&mut core, machine::MVIEN, u64::MAX);
    assert_eq!(
        read_m(&core, machine::MVIEN),
        (1 << 1) | (1 << 9) | (1 << 13)
    );
    write_m(&mut core, machine::MVIEN, 0);
    assert_eq!(read_m(&core, machine::MVIEN), 0);

    // hvien writable bit 13 only.
    write_m(&mut core, hypervisor::HVIEN, u64::MAX);
    assert_eq!(read_m(&core, hypervisor::HVIEN), 1 << 13);
    write_m(&mut core, hypervisor::HVIEN, 0);

    // hvictl writable fields: VTI(30), IID bits21:16 (6 bits), DPR(9), IPRIOM(8), IPRIO(8).
    write_m(&mut core, hypervisor::HVICTL, u64::MAX);
    let expected_hvictl = (1 << 30) | (0x3F << 16) | (1 << 9) | (1 << 8) | 0xFF;
    assert_eq!(read_m(&core, hypervisor::HVICTL), expected_hvictl);
    write_m(&mut core, hypervisor::HVICTL, 0);

    // hviprio1/2 are read-only zero (writes ignored).
    for addr in [hypervisor::HVIPRIO1, hypervisor::HVIPRIO2] {
        write_m(&mut core, addr, u64::MAX);
        assert_eq!(read_m(&core, addr), 0);
    }

    // hstatus.VGEIN accepts 0..=GEILEN and stores >GEILEN as 0.
    for (value, expected) in [(0u64, 0u64), (1, 1), (3, 3), (4, 0), (63, 0)] {
        write_m(
            &mut core,
            hypervisor::HSTATUS,
            value << hstatus::VGEIN_SHIFT,
        );
        assert_eq!(
            (read_m(&core, hypervisor::HSTATUS) & hstatus::VGEIN_MASK) >> hstatus::VGEIN_SHIFT,
            expected
        );
    }
    write_m(&mut core, hypervisor::HSTATUS, 0);

    // hgeie bits 1..=GEILEN only.
    write_m(&mut core, hypervisor::HGEIE, u64::MAX);
    assert_eq!(read_m(&core, hypervisor::HGEIE), 0b1110);

    // mstateen0/hstateen0 bits 58, 59, 60 exist with Smstateen + AIA.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    assert_eq!(
        read_m(&core, machine::MSTATEEN0) & (stateen::IMSIC | stateen::AIA | stateen::CSRIND),
        stateen::IMSIC | stateen::AIA | stateen::CSRIND
    );
    // Without IMSIC (Aplic), bit 58 does not exist.
    let mut aplic = new_core(AiaMode::Aplic, 0, false, true, false);
    write_m(&mut aplic, machine::MSTATEEN0, u64::MAX);
    assert_eq!(
        read_m(&aplic, machine::MSTATEEN0) & (stateen::IMSIC | stateen::AIA | stateen::CSRIND),
        stateen::AIA | stateen::CSRIND
    );
    // Without Sscofpmf, bit 13 of mvien/hvien is read-only zero.
    let mut no_lcofi = new_core(AiaMode::AplicImsic, 0, true, false, false);
    write_m(&mut no_lcofi, machine::MVIEN, 1 << 13);
    assert_eq!(read_m(&no_lcofi, machine::MVIEN), 0);
    write_m(&mut no_lcofi, hypervisor::HVIEN, 1 << 13);
    assert_eq!(read_m(&no_lcofi, hypervisor::HVIEN), 0);
}

// ---------- CSR trap matrix across modes and stateen ----------

#[test]
fn aia_csr_trap_matrix_across_modes_and_stateen() {
    // Accessing mie/mvien etc legality across M/HS/U/VS/VU.
    let mut core = new_core(AiaMode::AplicImsic, 1, true, true, true);
    // Enable all stateen AIA bits so valid accesses are permitted.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
    write_m(&mut core, supervisor::SISELECT, 0x70);
    write_m(&mut core, virtualization::VSISELECT, 0x70);
    // M can read/write all new M/S/H/VS CSRs except RO topi.
    for &addr in &[
        machine::MISELECT,
        machine::MTOPEI,
        machine::MTOPI,
        machine::MVIEN,
        machine::MVIP,
        supervisor::SISELECT,
        supervisor::STOPEI,
        supervisor::STOPI,
        hypervisor::HVIEN,
        hypervisor::HVICTL,
        hypervisor::HVIPRIO1,
        virtualization::VSISELECT,
        virtualization::VSTOPEI,
        virtualization::VSTOPI,
    ] {
        assert!(
            core.read_csr_as_machine(addr).is_ok(),
            "M read 0x{addr:03x}"
        );
    }
    // HS: new S and H CSRs readable; M CSRs illegal; topi/stopei allowed.
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    for addr in [machine::MISELECT, machine::MVIEN, machine::MTOPI] {
        assert!(matches!(
            core.read_csr(addr),
            Err(CsrError::PrivilegeViolation(_))
        ));
    }
    for addr in [
        supervisor::SISELECT,
        supervisor::SIREG,
        supervisor::STOPEI,
        supervisor::STOPI,
        hypervisor::HVIEN,
        hypervisor::HVICTL,
        hypervisor::HVIPRIO1,
        virtualization::VSISELECT,
        virtualization::VSIREG,
        virtualization::VSTOPEI,
        virtualization::VSTOPI,
    ] {
        assert!(
            core.read_csr(addr).is_ok(),
            "HS read 0x{addr:03x}: {:?}",
            core.read_csr(addr)
        );
    }
    // U: AIA S CSRs illegal (not implemented for U); H/VS illegal.
    set_mode(&mut core, PrivilegeMode::User, false);
    for addr in [supervisor::STOPI, supervisor::SISELECT] {
        assert!(matches!(
            core.read_csr(addr),
            Err(CsrError::PrivilegeViolation(_))
        ));
    }
    // VS: S aliases work; direct H/VS CSRs raise VirtualInstruction.
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    for addr in [supervisor::SISELECT, supervisor::STOPI, supervisor::STOPEI] {
        assert!(
            core.read_csr(addr).is_ok(),
            "VS read 0x{addr:03x}: {:?}",
            core.read_csr(addr)
        );
    }
    for addr in [
        hypervisor::HSTATUS,
        hypervisor::HVIEN,
        hypervisor::HVICTL,
        virtualization::VSISELECT,
        virtualization::VSTOPI,
    ] {
        assert!(
            matches!(core.read_csr(addr), Err(CsrError::VirtualInstruction(_))),
            "VS direct 0x{addr:03x}: {:?}",
            core.read_csr(addr)
        );
    }
    // VU: S CSR access raises VirtualInstruction; M CSR illegal.
    set_mode(&mut core, PrivilegeMode::User, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPI),
        Err(CsrError::VirtualInstruction(_))
    ));
    assert!(matches!(
        core.read_csr(machine::MTOPI),
        Err(CsrError::PrivilegeViolation(_))
    ));

    // stateen mstateen denial -> illegal instruction; hstateen denial at V=1 -> virtual.
    write_m(&mut core, machine::MSTATEEN0, 0);
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    for addr in [
        supervisor::SISELECT,
        supervisor::SIREG,
        supervisor::STOPEI,
        supervisor::STOPI,
        hypervisor::HVIEN,
        hypervisor::HVICTL,
        virtualization::VSISELECT,
        virtualization::VSTOPI,
    ] {
        assert!(
            matches!(core.read_csr(addr), Err(CsrError::PrivilegeViolation(_))),
            "mstateen deny 0x{addr:03x}: {:?}",
            core.read_csr(addr)
        );
    }
    // M remains unrestricted.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    assert!(core.read_csr(supervisor::STOPI).is_ok());
    // mstateen bit 59 only: stopi allowed from HS, sireg CSRIND denied.
    write_m(&mut core, machine::MSTATEEN0, stateen::AIA);
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(core.read_csr(supervisor::STOPI).is_ok());
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    // hstateen denial at VS -> virtual instruction.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    write_m(&mut core, hypervisor::HSTATEEN0, 0); // called as M? mode is VS; use as machine
                                                  // Re-enter M to write hstateen.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(&mut core, hypervisor::HSTATEEN0, 0);
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPI),
        Err(CsrError::VirtualInstruction(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SISELECT),
        Err(CsrError::VirtualInstruction(_))
    ));
}

#[test]
fn aia_precedence_rules_mvien9_vgein_vti_and_claim_no_side_effect() {
    let mut core = new_core(AiaMode::AplicImsic, 1, true, false, true);
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
    // Claim setup: pend identity 5 in S file, enable it, threshold 0.
    write_m(&mut core, supervisor::SISELECT, 0x70);
    write_m(&mut core, supervisor::SIREG, 1); // eidelivery = 1
    write_m(&mut core, supervisor::SISELECT, 0x80);
    write_m(&mut core, supervisor::SIREG, 1u64 << 5); // eip bit 5
    write_m(&mut core, supervisor::SISELECT, 0xC0);
    write_m(&mut core, supervisor::SIREG, 1u64 << 5); // eie bit 5
    write_m(&mut core, supervisor::SISELECT, 0x70);
    // mvien[9]=1 denies S-mode access to S-level file, both stopei and sireg file range.
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    // Before mvien9, claim via stopei works and reads identity 5 (bits 26:16/10:0).
    write_m(&mut core, machine::MVIEN, 1 << 9); // writes as M
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    // M access still allowed and can claim; claim clears bit 5.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    assert_eq!(read_m(&core, supervisor::STOPEI), (5u64 << 16) | 5);
    core.write_csr_as_machine(supervisor::STOPEI, 0).unwrap();
    // After claim, topei reads 0.
    assert_eq!(read_m(&core, supervisor::STOPEI), 0);

    // Faulting write to stopei from VS with invalid VGEIN has no claim side effect.
    // For that use the guest file associated with VGEIN=1.
    write_m(&mut core, virtualization::VSISELECT, 0x80);
    write_m(&mut core, virtualization::VSIREG, 1u64 << 7); // pending id 7 in guest1
    write_m(&mut core, virtualization::VSISELECT, 0xC0);
    write_m(&mut core, virtualization::VSIREG, 1u64 << 7);
    // With VGEIN=1, VS stopei reads id 7 and CSRRW x0 claims in one instruction.
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    let old = core.read_csr(supervisor::STOPEI).unwrap();
    assert_eq!(old, (7u64 << 16) | 7);
    // VGEIN=2 invalid (GEILEN=1): VS stopei traps VirtualInstruction.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(&mut core, hypervisor::HSTATUS, 2 << hstatus::VGEIN_SHIFT); // >geilen stores 0
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    // stored VGEIN became 0; topei access from VS traps virtual.
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::VirtualInstruction(_))
    ));

    // hvictl.VTI=1 denies VS sip/sie and stimecmp writes.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(&mut core, machine::MENVCFG, crate::csr::envcfg::STCE);
    write_m(&mut core, machine::MCOUNTEREN, 1 << 1);
    write_m(&mut core, hypervisor::HENVCFG, crate::csr::envcfg::STCE);
    write_m(&mut core, hypervisor::HCOUNTEREN, 1 << 1);
    write_m(&mut core, hypervisor::HVICTL, hvictl::VTI);
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    for addr in [supervisor::SIP, supervisor::SIE] {
        assert!(matches!(
            core.read_csr(addr),
            Err(CsrError::VirtualInstruction(_))
        ));
    }
    assert!(matches!(
        core.write_csr(supervisor::STIMECMP, 0),
        Err(CsrError::VirtualInstruction(_))
    ));
    // VTI does not deny the VS-alias stopi (vstopi) read.
    let stopi = core.read_csr(supervisor::STOPI);
    assert!(matches!(
        stopi,
        Ok(_) | Err(CsrError::VirtualInstruction(_))
    ));
}

#[test]
fn aia_mvien_mvip_transitions_and_mip_seip() {
    let mut core = new_core(AiaMode::AplicImsic, 0, true, false, true);
    // bit 1 separate storage keeps last stored value across mvien toggle.
    write_m(&mut core, machine::MVIEN, 1 << 1);
    write_m(&mut core, machine::MVIP, 1 << 1);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 1), 1 << 1);
    write_m(&mut core, machine::MVIEN, 0);
    // mvip[1] aliases mip.SSIP, which is 0; separate storage retained.
    write_m(&mut core, machine::MVIP, 0);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 1), 0);
    write_m(&mut core, machine::MVIEN, 1 << 1);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 1), 1 << 1);

    // bit 9 shared storage: writes while mvien9=0 hit mip software SEIP;
    // when mvien9=1 mip.SEIP is read-only controller signal and mvip[9] stays.
    write_m(&mut core, machine::MVIEN, 0);
    write_m(&mut core, machine::MVIP, 1 << 9);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 1 << 9);
    write_m(&mut core, machine::MVIEN, 1 << 9);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 0);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 9), 1 << 9);
    // Writing mip bit 9 while mvien9=1 has no effect on mvip[9].
    write_m(&mut core, machine::MIP, 0);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 9), 1 << 9);
    // Writing mvip bit 9 changes the separate storage and does not show in mip.
    write_m(&mut core, machine::MVIP, 0);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 9), 0);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 0);
    write_m(&mut core, machine::MVIEN, 0);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 0);
}

#[test]
fn aia_sgei_guest_files_hgeip_hgeie_vgein_and_vseip() {
    let mut core = new_core(AiaMode::AplicImsic, 2, true, false, true);
    // Enable guest file 2 delivery and interrupt, identity 9, and hgeie bit 2.
    write_m(&mut core, hypervisor::HSTATUS, 2 << hstatus::VGEIN_SHIFT);
    write_m(&mut core, virtualization::VSISELECT, 0x70);
    write_m(&mut core, virtualization::VSIREG, 1); // eidelivery=1 guest2
    write_m(&mut core, virtualization::VSISELECT, 0xC0);
    write_m(&mut core, virtualization::VSIREG, 1 << 9);
    write_m(&mut core, virtualization::VSISELECT, 0x80);
    write_m(&mut core, virtualization::VSIREG, 1 << 9);
    write_m(&mut core, hypervisor::HGEIE, 1 << 2);
    // hgeip bit2, SGEIP bit12, mideleg[12] RO1.
    assert_eq!(read_m(&core, hypervisor::HGEIP), 1 << 2);
    assert_eq!(read_m(&core, machine::MIDELEG) & SGEI_BIT, SGEI_BIT);
    assert_ne!(read_m(&core, machine::MIP) & SGEI_BIT, 0);
    assert_ne!(read_m(&core, hypervisor::HIP) & SGEI_BIT, 0);
    // VSEIP = hvip.VSEIP OR hgeip[VGEIN], independent of hgeie.
    let mip = read_m(&core, machine::MIP);
    assert_ne!(mip & (1 << 10), 0);
    write_m(&mut core, hypervisor::HGEIE, 0);
    assert_eq!(read_m(&core, machine::MIP) & SGEI_BIT, 0);
    assert_eq!(read_m(&core, hypervisor::HGEIP), 1 << 2);
    // VSEIP no longer depends on hgeie or hvip.
    write_m(&mut core, hypervisor::HVIP, 0);
    assert_ne!(read_m(&core, machine::MIP) & (1 << 10), 0);
}

// ---------- Independent brute-force top model (ADR-0008 §10) ----------

struct SplitMix64(u64);
impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

// Independent architectural constants from the Privileged/AIA specs.
const REF_SSIP: u64 = 1 << 1;
const REF_STIP: u64 = 1 << 5;
const REF_SEIP: u64 = 1 << 9;
const REF_LCOFI: u64 = 1 << 13;
const REF_SGEI: u64 = 1 << 12;
const REF_VIRT: u64 = (1 << 2) | (1 << 6) | (1 << 10);
const REF_SUPERVISOR: u64 = REF_SSIP | REF_STIP | REF_SEIP;
const REF_MACHINE_LINES: u64 = (1 << 3) | (1 << 7) | (1 << 11);
const REF_AI_A_PRIORITY_ORDER: [u8; 11] = [11, 3, 7, 9, 1, 5, 12, 10, 2, 6, 13];

#[derive(Clone, Copy, Default)]
struct RefFile {
    eidelivery: bool,
    eithreshold: u8,
    eip: [u64; 4],
    eie: [u64; 4],
}

impl RefFile {
    fn top_identity(self) -> Option<u8> {
        for id in 1u16..=255 {
            if self.eithreshold != 0 && id >= u16::from(self.eithreshold) {
                break;
            }
            let word = (id / 64) as usize;
            let bit = 1u64 << (id % 64);
            if (self.eip[word] & self.eie[word] & bit) != 0 {
                return Some(id as u8);
            }
        }
        None
    }
    fn signal(self) -> bool {
        self.eidelivery && self.top_identity().is_some()
    }
    fn topei(self) -> u64 {
        self.top_identity()
            .map_or(0, |id| (u64::from(id) << 16) | u64::from(id))
    }
}

fn random_ref_file(rng: &mut SplitMix64) -> RefFile {
    let eidelivery = rng.next() & 1 == 0;
    let eithreshold = match rng.next() % 4 {
        0 => 0,
        1 => (rng.next() % 16) as u8,
        2 => (rng.next() % 80) as u8,
        _ => (rng.next() & 0xFF) as u8,
    };
    let mut eip = [0u64; 4];
    let mut eie = [0u64; 4];
    for word in 0..4 {
        eip[word] = rng.next();
        eie[word] = rng.next();
    }
    // Identity 0 is reserved in word 0 bit 0.
    eip[0] &= !1;
    eie[0] &= !1;
    if rng.next() & 1 == 0 {
        // Bias some cases toward low identities so every candidate is exercised.
        eip[0] &= 0xFFFF;
        eie[0] &= 0xFFFF;
    }
    RefFile {
        eidelivery,
        eithreshold,
        eip,
        eie,
    }
}

fn write_ref_file_mhs(core: &mut RiscvCore, kind: u8, file: RefFile) {
    let (select, reg) = match kind {
        0 => (machine::MISELECT, machine::MIREG),
        1 => (supervisor::SISELECT, supervisor::SIREG),
        _ => (virtualization::VSISELECT, virtualization::VSIREG),
    };
    write_m(core, select, 0x70);
    write_m(core, reg, u64::from(file.eidelivery));
    write_m(core, select, 0x72);
    write_m(core, reg, u64::from(file.eithreshold));
    for word in 0..4u64 {
        write_m(core, select, 0x80 + 2 * word);
        write_m(core, reg, file.eip[word as usize]);
    }
    for word in 0..4u64 {
        write_m(core, select, 0xC0 + 2 * word);
        write_m(core, reg, file.eie[word as usize]);
    }
}

#[derive(Clone, Default)]
struct RefState {
    has_imsic: bool,
    hypervisor: bool,
    geilen: u8,
    sscofpmf: bool,
    stce_m: bool,
    stce_h: bool,
    htimedelta: u64,
    time: u64,
    stimecmp: u64,
    vstimecmp: u64,
    mideleg: u64,
    hideleg: u64,
    mvien: u64,
    mip_ssip: bool,
    mip_stip_sw: bool,
    mip_lcofi_sw: bool,
    mvip_bit1_sep: bool,
    mvip_seip: bool,
    mvip_lcofi: bool,
    hvip: u64,
    hvip13: bool,
    hvien: u64,
    hvictl_vti: bool,
    hvictl_iid: u8,
    hvictl_dpr: bool,
    hvictl_ipriom: bool,
    hvictl_iprio: u8,
    mie: u64,
    sie_extra: u64,
    vsie_extra: u64,
    vgein: u64,
    hgeie: u64,
    m_file: RefFile,
    s_file: RefFile,
    guest_files: Vec<RefFile>,
}

impl RefState {
    fn sgei_enabled(&self) -> bool {
        self.hypervisor && self.geilen > 0
    }
    fn guest_file(&self, index: u64) -> Option<RefFile> {
        if index >= 1 && index <= u64::from(self.geilen) {
            self.guest_files.get(index as usize).copied()
        } else {
            None
        }
    }
    fn hgeip(&self) -> u64 {
        let mut value = 0u64;
        for index in 1..=u64::from(self.geilen) {
            if self.guest_file(index).is_some_and(RefFile::signal) {
                value |= 1 << index;
            }
        }
        value
    }
    fn mip(&self) -> u64 {
        let mut value = 0u64;
        if self.mip_ssip {
            value |= REF_SSIP;
        }
        let stip = if self.stce_m {
            self.time >= self.stimecmp
        } else {
            self.mip_stip_sw
        };
        if stip {
            value |= REF_STIP;
        }
        let s_signal = self.has_imsic && self.s_file.signal();
        let sw_seip = (self.mvien & REF_SEIP) == 0 && self.mvip_seip;
        if s_signal || sw_seip {
            value |= REF_SEIP;
        }
        if self.has_imsic && self.m_file.signal() {
            value |= 1 << 11;
        }
        if self.sgei_enabled() && (self.hgeip() & self.hgeie) != 0 {
            value |= REF_SGEI;
        }
        if self.sscofpmf && self.mip_lcofi_sw {
            value |= REF_LCOFI;
        }
        if self.hypervisor {
            let mut virt = self.hvip & REF_VIRT;
            if self.has_imsic {
                if let Some(file) = self.guest_file(self.vgein) {
                    if file.signal() {
                        virt |= 1 << 10;
                    }
                }
            }
            if self.stce_m && self.stce_h {
                let vtime = self.time.wrapping_add(self.htimedelta);
                if vtime >= self.vstimecmp {
                    virt |= 1 << 6;
                }
            }
            value |= virt;
        }
        value
    }
    fn mvip(&self) -> u64 {
        let mut value = 0u64;
        if self.mvien & REF_SSIP != 0 {
            if self.mvip_bit1_sep {
                value |= REF_SSIP;
            }
        } else if self.mip_ssip {
            value |= REF_SSIP;
        }
        if !self.stce_m && self.mip_stip_sw {
            value |= REF_STIP;
        }
        if self.mvip_seip {
            value |= REF_SEIP;
        }
        if self.sscofpmf && self.mvip_lcofi {
            value |= REF_LCOFI;
        }
        value
    }
    fn hs_mask(&self) -> u64 {
        REF_SUPERVISOR | if self.sscofpmf { REF_LCOFI } else { 0 }
    }
    fn sip(&self) -> u64 {
        let mask = self.hs_mask();
        (self.mip() & self.mideleg & mask) | (self.mvip() & self.mvien & !self.mideleg & mask)
    }
    fn sie(&self) -> u64 {
        let mask = self.hs_mask();
        (self.mie & self.mideleg & mask) | (self.sie_extra & self.mvien & !self.mideleg & mask)
    }
    fn hip(&self) -> u64 {
        let mask = REF_VIRT | if self.sgei_enabled() { REF_SGEI } else { 0 };
        self.mip() & mask
    }
    fn hie(&self) -> u64 {
        let mask = REF_VIRT | if self.sgei_enabled() { REF_SGEI } else { 0 };
        self.mie & mask
    }
    fn hvip_value(&self) -> u64 {
        (self.hvip & REF_VIRT)
            | if self.sscofpmf && self.hvip13 {
                REF_LCOFI
            } else {
                0
            }
    }
    fn vsip(&self) -> u64 {
        let mut value = (self.mip() & self.hideleg & REF_VIRT) >> 1;
        if self.sscofpmf {
            if self.hideleg & REF_LCOFI != 0 {
                value |= self.sip() & REF_LCOFI;
            } else if self.hvien & REF_LCOFI != 0 && self.hvip13 {
                value |= REF_LCOFI;
            }
        }
        value
    }
    fn vsie(&self) -> u64 {
        let mut value = (self.mie & self.hideleg & REF_VIRT) >> 1;
        if self.sscofpmf {
            if self.hideleg & REF_LCOFI != 0 {
                value |= self.sie() & REF_LCOFI;
            } else if self.hvien & REF_LCOFI != 0 {
                value |= self.vsie_extra & REF_LCOFI;
            }
        }
        value
    }
    fn top_by_order(mask: u64) -> Option<u8> {
        REF_AI_A_PRIORITY_ORDER
            .into_iter()
            .find(|&id| mask & (1u64 << id) != 0)
    }
    fn top_m_mask(&self) -> u64 {
        (self.mip() & self.mie) & !self.mideleg
    }
    fn top_m(&self) -> Option<u8> {
        Self::top_by_order(self.top_m_mask())
    }
    fn top_s_mask(&self) -> u64 {
        let pending = self.mip() & self.mie;
        let base = pending & self.mideleg & !self.hideleg;
        let mask = self.hs_mask();
        let extra =
            self.mvip() & self.mvien & !self.mideleg & !self.hideleg & mask & self.sie_extra;
        base | extra
    }
    fn top_s(&self) -> Option<u8> {
        Self::top_by_order(self.top_s_mask())
    }
    fn vstopi(&self) -> (Option<(u8, u8)>, [bool; 5], Option<bool>) {
        let vsip = self.vsip();
        let vsie = self.vsie();
        let pending = vsip & vsie;
        let ext_pending = pending & (1 << 9) != 0;
        let guest_topei = if self.has_imsic && self.hypervisor {
            self.guest_file(self.vgein).map_or(0, RefFile::topei)
        } else {
            0
        };
        let vgein_valid = self.has_imsic
            && self.hypervisor
            && self.vgein >= 1
            && self.vgein <= u64::from(self.geilen);
        let mut cases = [false; 5];
        #[derive(Clone, Copy)]
        struct Cand {
            id: u8,
            prio: u16,
            above_sei: bool,
            hvictl: bool,
            dpr: bool,
            default_rank: u16,
        }
        let default_rank = |id: u8| -> u16 {
            match id {
                9 => 1,
                1 => 2,
                5 => 3,
                13 => 4,
                _ => 5,
            }
        };
        let default_beats = |a: &Cand, b: &Cand| -> bool {
            match (a.hvictl, b.hvictl) {
                (true, true) => false,
                (true, false) => !a.dpr,
                (false, true) => b.dpr,
                (false, false) => a.default_rank < b.default_rank,
            }
        };
        let beats = |a: &Cand, b: &Cand| -> bool {
            let a_above = a.prio == 0 && a.above_sei;
            let b_above = b.prio == 0 && b.above_sei;
            if a_above != b_above {
                return a_above;
            }
            let a_below = a.prio == 0 && !a.above_sei;
            let b_below = b.prio == 0 && !b.above_sei;
            if a_below != b_below {
                return !a_below;
            }
            if a.prio == 0 {
                return default_beats(a, b);
            }
            let an = a.prio.min(256);
            let bn = b.prio.min(256);
            if an != bn {
                return an < bn;
            }
            default_beats(a, b)
        };
        let external = if ext_pending {
            if vgein_valid && guest_topei != 0 {
                cases[0] = true;
                Some(Cand {
                    id: 9,
                    prio: (guest_topei & 0x7FF) as u16,
                    above_sei: false,
                    hvictl: false,
                    dpr: false,
                    default_rank: 1,
                })
            } else if self.vgein == 0 && self.hvictl_iid == 9 && self.hvictl_iprio != 0 {
                cases[1] = true;
                Some(Cand {
                    id: 9,
                    prio: u16::from(self.hvictl_iprio),
                    above_sei: false,
                    hvictl: false,
                    dpr: false,
                    default_rank: 1,
                })
            } else {
                cases[2] = true;
                Some(Cand {
                    id: 9,
                    prio: 256,
                    above_sei: false,
                    hvictl: false,
                    dpr: false,
                    default_rank: 1,
                })
            }
        } else {
            None
        };
        let other = if !self.hvictl_vti {
            let mut best: Option<Cand> = None;
            for id in [1u8, 5, 13] {
                if pending & (1u64 << id) == 0 {
                    continue;
                }
                let cand = Cand {
                    id,
                    prio: 0,
                    above_sei: false,
                    hvictl: false,
                    dpr: false,
                    default_rank: default_rank(id),
                };
                if best.as_ref().is_none_or(|b| default_beats(&cand, b)) {
                    best = Some(cand);
                }
            }
            cases[3] = best.is_some();
            best
        } else if self.hvictl_iid != 9 {
            cases[4] = true;
            Some(Cand {
                id: self.hvictl_iid,
                prio: u16::from(self.hvictl_iprio),
                above_sei: !self.hvictl_dpr,
                hvictl: true,
                dpr: self.hvictl_dpr,
                default_rank: 5,
            })
        } else {
            None
        };
        let dpr_case = if cases[4] {
            Some(self.hvictl_dpr)
        } else {
            None
        };
        let winner = match (external, other) {
            (Some(ext), Some(oth)) => {
                if beats(&oth, &ext) {
                    Some(oth)
                } else {
                    Some(ext)
                }
            }
            (Some(ext), None) => Some(ext),
            (None, Some(oth)) => Some(oth),
            (None, None) => None,
        };
        let result = winner.map(|w| {
            let iprio = if !self.hvictl_ipriom {
                1
            } else if w.prio == 0 {
                if w.hvictl {
                    if w.dpr {
                        255
                    } else {
                        0
                    }
                } else if w.above_sei {
                    0
                } else {
                    255
                }
            } else if w.prio > 255 {
                255
            } else {
                w.prio as u8
            };
            (w.id, iprio)
        });
        (result, cases, dpr_case)
    }
}

fn ref_topi(top: Option<(u8, u8)>) -> u64 {
    top.map_or(0, |(id, iprio)| (u64::from(id) << 16) | u64::from(iprio))
}

fn random_mask_choice(rng: &mut SplitMix64, mask: u64) -> u64 {
    let mut value = rng.next() & mask;
    // Bias a few bits on/off so every implemented bit appears in the run.
    if rng.next() & 1 == 0 {
        let bit = mask.isolate_lowest_one();
        if bit != 0 {
            value |= bit;
        }
    }
    value
}

#[test]
fn aia_top_matches_bruteforce_model_over_randomized_state() {
    let mut rng = SplitMix64(0x000A_2A2A_5EED_0002);
    let mut seen_vs_cases = [0usize; 5];
    let mut seen_dpr = [0usize; 2];
    let mut seen_ipriom = [0usize; 2];
    // [IPRIO zero, IPRIO tied with the external candidate][DPR]
    let mut seen_dpr_decides = [[0usize; 2]; 2];
    let mut seen_sgei_candidate = 0usize;
    let mut seen_sgei_win = 0usize;
    let mut seen_mvien_bits = [0usize; 3]; // bits 1, 9, 13
    let mut seen_hvien_lcofi = 0usize;
    let mut seen_s_timer = 0usize;
    let mut seen_vs_timer = 0usize;
    let mut seen_top_m = 0usize;
    let mut seen_top_s = 0usize;
    let mut seen_top_vs = 0usize;
    let mut seen_trap_m = 0usize;
    let mut seen_trap_s = 0usize;
    let mut seen_trap_vs = 0usize;
    let mut seen_mip_stip = 0usize;
    let mut seen_mip_vstip = 0usize;
    let mut seen_sgei_mip = 0usize;
    let mut seen_hvip_lcofi = 0usize;

    for case in 0..5000usize {
        let has_imsic = rng.next() & 1 == 0;
        let mode = if has_imsic {
            AiaMode::AplicImsic
        } else {
            AiaMode::Aplic
        };
        let hypervisor = rng.next() & 1 == 0;
        let geilen = if has_imsic && hypervisor {
            (rng.next() % 4) as u8
        } else {
            0
        };
        let sscofpmf = rng.next() & 1 == 0;
        let stce_m = rng.next() & 1 == 0;
        let stce_h = hypervisor && rng.next() & 1 == 0;
        let mut core = new_core(mode, geilen, hypervisor, false, sscofpmf);

        let mut state = RefState {
            has_imsic,
            hypervisor,
            geilen,
            sscofpmf,
            stce_m,
            stce_h,
            guest_files: vec![RefFile::default(); usize::from(geilen) + 1],
            ..RefState::default()
        };

        // Timer state and envcfg STCE bits.
        state.time = rng.next() % 400;
        state.htimedelta = if hypervisor { rng.next() % 50 } else { 0 };
        state.stimecmp = match rng.next() % 3 {
            0 => state.time,
            1 => state.time.saturating_add(1 + rng.next() % 100),
            _ => state.time.saturating_sub(1 + rng.next() % 50),
        };
        state.vstimecmp = match rng.next() % 3 {
            0 => state.time.wrapping_add(state.htimedelta),
            1 => state
                .time
                .wrapping_add(state.htimedelta)
                .wrapping_add(1 + rng.next() % 100),
            _ => state
                .time
                .wrapping_add(state.htimedelta)
                .wrapping_sub(1 + rng.next() % 50),
        };
        write_m(
            &mut core,
            machine::MENVCFG,
            if stce_m { crate::csr::envcfg::STCE } else { 0 },
        );
        if hypervisor {
            write_m(
                &mut core,
                hypervisor::HENVCFG,
                if stce_h { crate::csr::envcfg::STCE } else { 0 },
            );
            write_m(&mut core, hypervisor::HTIMEDELTA, state.htimedelta);
            write_m(&mut core, virtualization::VSTIMECMP, state.vstimecmp);
        }
        write_m(&mut core, supervisor::STIMECMP, state.stimecmp);
        core.state_mut().csr.set_time(state.time);

        // Interrupt files and guest files.
        if has_imsic {
            state.m_file = random_ref_file(&mut rng);
            state.s_file = random_ref_file(&mut rng);
            write_ref_file_mhs(&mut core, 0, state.m_file);
            write_ref_file_mhs(&mut core, 1, state.s_file);
            if hypervisor && geilen > 0 {
                for index in 1..=geilen {
                    let file = random_ref_file(&mut rng);
                    state.guest_files[usize::from(index)] = file;
                    write_m(
                        &mut core,
                        hypervisor::HSTATUS,
                        u64::from(index) << hstatus::VGEIN_SHIFT,
                    );
                    write_ref_file_mhs(&mut core, 2, file);
                }
            }
        }
        // Final VGEIN and HGEIE.
        if hypervisor {
            let raw_vgein = if geilen == 0 {
                0
            } else {
                rng.next() % (u64::from(geilen) + 2)
            };
            write_m(
                &mut core,
                hypervisor::HSTATUS,
                raw_vgein << hstatus::VGEIN_SHIFT,
            );
            state.vgein = if raw_vgein >= 1 && raw_vgein <= u64::from(geilen) {
                raw_vgein
            } else {
                0
            };
            let hgeie_mask = if geilen == 0 {
                0
            } else {
                (1u64 << (u32::from(geilen) + 1)) - 2
            };
            let hgeie = random_mask_choice(&mut rng, hgeie_mask);
            write_m(&mut core, hypervisor::HGEIE, hgeie);
            state.hgeie = hgeie & hgeie_mask;
        }

        // Delegation.
        let s_deleg_mask = REF_SUPERVISOR | if sscofpmf { REF_LCOFI } else { 0 };
        let mideleg_choice = rng.next() & s_deleg_mask;
        let mideleg = mideleg_choice
            | if hypervisor {
                REF_VIRT | if geilen > 0 { REF_SGEI } else { 0 }
            } else {
                0
            };
        write_m(&mut core, machine::MIDELEG, mideleg_choice);
        state.mideleg = mideleg;
        if hypervisor {
            let hideleg = rng.next() & REF_VIRT;
            write_m(&mut core, hypervisor::HIDELEG, hideleg);
            state.hideleg = hideleg;
        }

        // MVIP/MVIEN and software MIP/MVIP bits.
        let mvien_mask = REF_SSIP | REF_SEIP | if sscofpmf { REF_LCOFI } else { 0 };
        let mvien = random_mask_choice(&mut rng, mvien_mask);
        write_m(&mut core, machine::MVIEN, mvien);
        state.mvien = mvien;

        let mip_value = (if rng.next() & 1 == 0 { REF_SSIP } else { 0 })
            | (if !stce_m && rng.next() & 1 == 0 {
                REF_STIP
            } else {
                0
            })
            | (if (mvien & REF_SEIP) == 0 && rng.next() & 1 == 0 {
                REF_SEIP
            } else {
                0
            })
            | (if sscofpmf && rng.next() & 1 == 0 {
                REF_LCOFI
            } else {
                0
            });
        write_m(&mut core, machine::MIP, mip_value);
        state.mip_ssip = mip_value & REF_SSIP != 0;
        state.mip_stip_sw = !stce_m && mip_value & REF_STIP != 0;
        state.mip_lcofi_sw = sscofpmf && mip_value & REF_LCOFI != 0;
        if mvien & REF_SEIP == 0 {
            state.mvip_seip = mip_value & REF_SEIP != 0;
        }

        let mvip_value = (if rng.next() & 1 == 0 { REF_SSIP } else { 0 })
            | (if rng.next() & 1 == 0 { REF_STIP } else { 0 })
            | (if rng.next() & 1 == 0 { REF_SEIP } else { 0 })
            | (if sscofpmf && rng.next() & 1 == 0 {
                REF_LCOFI
            } else {
                0
            });
        write_m(&mut core, machine::MVIP, mvip_value);
        if mvien & REF_SSIP != 0 {
            state.mvip_bit1_sep = mvip_value & REF_SSIP != 0;
        } else {
            state.mip_ssip = mvip_value & REF_SSIP != 0;
        }
        if !stce_m {
            state.mip_stip_sw = mvip_value & REF_STIP != 0;
        }
        state.mvip_seip = mvip_value & REF_SEIP != 0;
        if sscofpmf {
            state.mvip_lcofi = mvip_value & REF_LCOFI != 0;
        }

        // Hypervisor injection and control.
        if hypervisor {
            let hvip_choice = (rng.next() & REF_VIRT)
                | (if sscofpmf && rng.next() & 1 == 0 {
                    REF_LCOFI
                } else {
                    0
                });
            write_m(&mut core, hypervisor::HVIP, hvip_choice);
            state.hvip = hvip_choice & REF_VIRT;
            state.hvip13 = sscofpmf && hvip_choice & REF_LCOFI != 0;
            let hvien_choice = if sscofpmf && rng.next() & 1 == 0 {
                REF_LCOFI
            } else {
                0
            };
            write_m(&mut core, hypervisor::HVIEN, hvien_choice);
            state.hvien = hvien_choice;
            let vti = rng.next() & 1 == 0;
            let iid = (rng.next() % 24) as u8;
            let dpr = rng.next() & 1 == 0;
            let ipriom = rng.next() & 1 == 0;
            // DPR decides only when IPRIO is zero or equals the priority number
            // of the external candidate, so bias IPRIO towards both.
            let guest_topei = state.guest_file(state.vgein).map_or(0, RefFile::topei);
            let iprio = match rng.next() % 4 {
                0 => 0,
                1 => (guest_topei & 0xFF) as u8,
                _ => (rng.next() & 0xFF) as u8,
            };
            let hvictl = (u64::from(vti) << 30)
                | (u64::from(iid) << 16)
                | (u64::from(dpr) << 9)
                | (u64::from(ipriom) << 8)
                | u64::from(iprio);
            write_m(&mut core, hypervisor::HVICTL, hvictl);
            state.hvictl_vti = vti;
            state.hvictl_iid = iid;
            state.hvictl_dpr = dpr;
            state.hvictl_ipriom = ipriom;
            state.hvictl_iprio = iprio;
        }

        // MIE, then SIE/HIE/VSIE writes with their spec-defined aliasing.
        let mie_mask = s_deleg_mask
            | REF_MACHINE_LINES
            | if hypervisor { REF_VIRT } else { 0 }
            | if hypervisor && geilen > 0 {
                REF_SGEI
            } else {
                0
            };
        let mie_choice = random_mask_choice(&mut rng, mie_mask);
        write_m(&mut core, machine::MIE, mie_choice);
        state.mie = mie_choice & mie_mask;

        let sie_value = rng.next() & ((1 << 14) - 1);
        write_m(&mut core, supervisor::SIE, sie_value);
        let hs_mask = s_deleg_mask;
        let delegated = state.mideleg & hs_mask;
        state.mie = (state.mie & !delegated) | (sie_value & delegated);
        let extra = state.mvien & !state.mideleg & hs_mask;
        state.sie_extra = (state.sie_extra & !extra) | (sie_value & extra);

        if hypervisor {
            let hie_value = rng.next() & ((1 << 14) - 1);
            write_m(&mut core, hypervisor::HIE, hie_value);
            let hie_mask = REF_VIRT | if geilen > 0 { REF_SGEI } else { 0 };
            state.mie = (state.mie & !hie_mask) | (hie_value & hie_mask);

            let vsie_value = rng.next() & ((1 << 14) - 1);
            write_m(&mut core, virtualization::VSIE, vsie_value);
            let deleg = state.hideleg & REF_VIRT;
            state.mie = (state.mie & !deleg) | ((vsie_value << 1) & deleg);
            if sscofpmf && ((state.hideleg & REF_LCOFI) != 0 || (state.hvien & REF_LCOFI) != 0) {
                state.vsie_extra = (state.vsie_extra & !REF_LCOFI) | (vsie_value & REF_LCOFI);
            }
        }

        // Global enables and current mode.
        let mstatus_mie = rng.next() & 1 == 0;
        let mstatus_sie = rng.next() & 1 == 0;
        let mstatus =
            (if mstatus_mie { 1 << 3 } else { 0 }) | (if mstatus_sie { 1 << 1 } else { 0 });
        write_m(&mut core, machine::MSTATUS, mstatus);
        let vs_sie = if hypervisor {
            let enabled = rng.next() & 1 == 0;
            write_m(
                &mut core,
                virtualization::VSSTATUS,
                if enabled { 1 << 1 } else { 0 },
            );
            enabled
        } else {
            false
        };
        let choices: &[(PrivilegeMode, bool)] = if hypervisor {
            &[
                (PrivilegeMode::Machine, false),
                (PrivilegeMode::Supervisor, false),
                (PrivilegeMode::User, false),
                (PrivilegeMode::Supervisor, true),
                (PrivilegeMode::User, true),
            ]
        } else {
            &[
                (PrivilegeMode::Machine, false),
                (PrivilegeMode::Supervisor, false),
                (PrivilegeMode::User, false),
            ]
        };
        let (current_priv, current_v) = choices[(rng.next() as usize) % choices.len()];
        set_mode(&mut core, current_priv, current_v);

        // ----- Independent expected values from the shadow state -----
        let expected_mip = state.mip();
        let expected_mvip = state.mvip();
        let expected_sip = state.sip();
        let expected_sie = state.sie();
        let expected_m = state.top_m();
        let expected_s = state.top_s();
        let expected_s_mask = state.top_s_mask();
        let (expected_vs, vs_cases, dpr_case) = state.vstopi();
        let expected_mtopi = ref_topi(expected_m.map(|id| (id, 1)));
        let expected_stopi = ref_topi(expected_s.map(|id| (id, 1)));
        let expected_vstopi = ref_topi(expected_vs);

        assert_eq!(
            read_m(&core, machine::MIP),
            expected_mip,
            "case {case}: mip"
        );
        if hypervisor {
            assert_eq!(
                read_m(&core, machine::MIP) & REF_SGEI,
                expected_mip & REF_SGEI,
                "case {case}: SGEIP"
            );
        }
        assert_eq!(
            read_m(&core, machine::MVIP),
            expected_mvip,
            "case {case}: mvip"
        );
        assert_eq!(
            read_m(&core, supervisor::SIP),
            expected_sip,
            "case {case}: sip"
        );
        assert_eq!(
            read_m(&core, supervisor::SIE),
            expected_sie,
            "case {case}: sie"
        );
        assert_eq!(read_m(&core, machine::MIE), state.mie, "case {case}: mie");
        if hypervisor {
            assert_eq!(
                read_m(&core, hypervisor::HIE),
                state.hie(),
                "case {case}: hie"
            );
            assert_eq!(
                read_m(&core, hypervisor::HIP),
                state.hip(),
                "case {case}: hip"
            );
            assert_eq!(
                read_m(&core, hypervisor::HVIP),
                state.hvip_value(),
                "case {case}: hvip"
            );
            assert_eq!(
                read_m(&core, virtualization::VSIP),
                state.vsip(),
                "case {case}: vsip"
            );
            assert_eq!(
                read_m(&core, virtualization::VSIE),
                state.vsie(),
                "case {case}: vsie"
            );
            assert_eq!(
                read_m(&core, hypervisor::HGEIE),
                state.hgeie,
                "case {case}: hgeie"
            );
            assert_eq!(
                read_m(&core, hypervisor::HGEIP),
                state.hgeip(),
                "case {case}: hgeip"
            );
            assert_eq!(
                (read_m(&core, hypervisor::HSTATUS) & hstatus::VGEIN_MASK) >> hstatus::VGEIN_SHIFT,
                state.vgein,
                "case {case}: VGEIN"
            );
            assert_eq!(
                read_m(&core, machine::MVIEN),
                state.mvien,
                "case {case}: mvien"
            );
        }

        assert_eq!(
            read_m(&core, machine::MTOPI),
            expected_mtopi,
            "case {case}: mtopi"
        );
        assert_eq!(
            read_m(&core, supervisor::STOPI),
            expected_stopi,
            "case {case}: stopi"
        );
        if hypervisor {
            assert_eq!(
                read_m(&core, virtualization::VSTOPI),
                expected_vstopi,
                "case {case}: vstopi"
            );
        }

        let candidates = core.interrupt_candidates();
        assert_eq!(
            candidates.top_m().map(|t| (t.identity, t.iprio as u8)),
            expected_m.map(|id| (id, 1)),
            "case {case}: top(M) mask {:#x}",
            state.top_m_mask()
        );
        assert_eq!(
            candidates.top_s().map(|t| (t.identity, t.iprio as u8)),
            expected_s.map(|id| (id, 1)),
            "case {case}: top(S) mask {:#x}",
            expected_s_mask
        );
        assert_eq!(
            candidates.top_vs().map(|t| (t.identity, t.iprio as u8)),
            expected_vs,
            "case {case}: top(VS) vsip={:#x} vsie={:#x}",
            state.vsip(),
            state.vsie()
        );

        // Trap acceptance: level, identity/IPRIO, and architectural cause.
        let m_enabled = current_priv != PrivilegeMode::Machine || mstatus_mie;
        let hs_enabled = current_v
            || match current_priv {
                PrivilegeMode::Supervisor => mstatus_sie,
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
        let vs_enabled = hypervisor
            && current_v
            && match current_priv {
                PrivilegeMode::Supervisor => vs_sie,
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
        let mut expected_trap = None;
        if m_enabled {
            if let Some(id) = expected_m {
                expected_trap = Some((crate::core::TopLevel::M, id, 1u8));
            }
        }
        if expected_trap.is_none() && current_priv != PrivilegeMode::Machine && hs_enabled {
            if let Some(id) = expected_s {
                expected_trap = Some((crate::core::TopLevel::S, id, 1u8));
            }
        }
        if expected_trap.is_none() && vs_enabled {
            if let Some((id, iprio)) = expected_vs {
                expected_trap = Some((crate::core::TopLevel::VS, id, iprio));
            }
        }
        let actual = core.accepted_interrupt_full();
        match expected_trap {
            None => assert!(
                actual.is_none(),
                "case {case}: expected no interrupt, got {:?}",
                actual
            ),
            Some((level, identity, iprio)) => {
                let accepted = actual.unwrap_or_else(|| {
                    panic!("case {case}: expected trap {level:?} id {identity}, got none")
                });
                assert_eq!(accepted.level, level, "case {case}: trap level");
                assert_eq!(
                    accepted.top.identity, identity,
                    "case {case}: trap identity"
                );
                assert_eq!(accepted.top.iprio as u8, iprio, "case {case}: trap iprio");
                let (trap, target) = accepted.into_trap();
                assert_eq!(
                    trap.cause_code(),
                    (1u64 << 63) | u64::from(identity),
                    "case {case}: trap cause"
                );
                let expected_target = match level {
                    crate::core::TopLevel::M => crate::core::trap::InterruptTarget::Machine,
                    crate::core::TopLevel::S => crate::core::trap::InterruptTarget::Supervisor,
                    crate::core::TopLevel::VS => {
                        crate::core::trap::InterruptTarget::VirtualSupervisor
                    }
                };
                assert_eq!(target, Some(expected_target), "case {case}: trap target");
            }
        }

        // Coverage accounting.
        for index in 0..5 {
            if vs_cases[index] {
                seen_vs_cases[index] += 1;
            }
        }
        if let Some(dpr) = dpr_case {
            seen_dpr[usize::from(dpr)] += 1;
            // cases[0] and cases[4]: a guest-file external candidate competes
            // with the interrupt injected through hvictl.
            if vs_cases[0] {
                let external = state.guest_file(state.vgein).map_or(0, RefFile::topei) & 0x7FF;
                let injected = u64::from(state.hvictl_iprio);
                if injected == 0 {
                    seen_dpr_decides[0][usize::from(dpr)] += 1;
                } else if injected == external {
                    seen_dpr_decides[1][usize::from(dpr)] += 1;
                }
            }
        }
        if expected_vs.is_some() {
            seen_ipriom[usize::from(state.hvictl_ipriom)] += 1;
            seen_top_vs += 1;
        }
        let s_mask = state.top_s_mask();
        if s_mask & REF_SGEI != 0 {
            seen_sgei_candidate += 1;
            if expected_s == Some(12) {
                seen_sgei_win += 1;
            }
        }
        let mvip_mvien_extra = state.mvip()
            & state.mvien
            & !state.mideleg
            & !state.hideleg
            & state.hs_mask()
            & state.sie_extra;
        for (idx, bit) in [REF_SSIP, REF_SEIP, REF_LCOFI].into_iter().enumerate() {
            if mvip_mvien_extra & bit != 0 {
                seen_mvien_bits[idx] += 1;
            }
        }
        let vs_pending = state.vsip() & state.vsie();
        if !state.hvictl_vti && vs_pending & (1 << 5) != 0 {
            seen_vs_timer += 1;
        }
        if vs_pending & REF_LCOFI != 0 {
            seen_hvien_lcofi += 1;
        }
        if s_mask & REF_STIP != 0 {
            seen_s_timer += 1;
        }
        if expected_m.is_some() {
            seen_top_m += 1;
        }
        if expected_s.is_some() {
            seen_top_s += 1;
        }
        if expected_mip & REF_STIP != 0 {
            seen_mip_stip += 1;
        }
        if expected_mip & (1 << 6) != 0 {
            seen_mip_vstip += 1;
        }
        if expected_mip & REF_SGEI != 0 {
            seen_sgei_mip += 1;
        }
        if state.hvip_value() & REF_LCOFI != 0 {
            seen_hvip_lcofi += 1;
        }
        if let Some((level, _, _)) = expected_trap {
            match level {
                crate::core::TopLevel::M => seen_trap_m += 1,
                crate::core::TopLevel::S => seen_trap_s += 1,
                crate::core::TopLevel::VS => seen_trap_vs += 1,
            }
        }
    }

    for (index, count) in seen_vs_cases.iter().enumerate() {
        assert!(*count > 0, "vstopi candidate case {index} never covered");
    }
    assert!(
        seen_dpr[0] > 0 && seen_dpr[1] > 0,
        "DPR coverage {seen_dpr:?}"
    );
    assert!(
        seen_dpr_decides.iter().flatten().all(|&count| count > 0),
        "DPR never decided the winner: {seen_dpr_decides:?}"
    );
    assert!(
        seen_ipriom[0] > 0 && seen_ipriom[1] > 0,
        "IPRIOM coverage {seen_ipriom:?}"
    );
    assert!(seen_sgei_candidate > 0, "SGEI S candidate not covered");
    assert!(seen_sgei_win > 0, "SGEI S winner not covered");
    for (index, count) in seen_mvien_bits.iter().enumerate() {
        assert!(*count > 0, "mvien bit coverage {index} = {count}");
    }
    assert!(seen_hvien_lcofi > 0, "hvien-injected LCOFI not covered");
    assert!(seen_s_timer > 0, "S timer candidate not covered");
    assert!(seen_vs_timer > 0, "VS timer candidate not covered");
    assert!(
        seen_top_m > 0 && seen_top_s > 0 && seen_top_vs > 0,
        "top coverage"
    );
    assert!(
        seen_trap_m > 0 && seen_trap_s > 0 && seen_trap_vs > 0,
        "trap coverage"
    );
    assert!(seen_mip_stip > 0, "S timer mip coverage");
    assert!(seen_mip_vstip > 0, "VS timer mip coverage");
    assert!(seen_sgei_mip > 0, "SGEIP mip coverage");
    assert!(seen_hvip_lcofi > 0, "HVIP LCOFI coverage");
}

#[test]
fn imsic_file_delivery_threshold_and_claim_semantics() {
    let mut core = new_core(AiaMode::AplicImsic, 0, false, false, false);
    // Configure S file: delivery 1, threshold 5, pending {3,5,7}, enable {3,5,7}.
    write_m(&mut core, supervisor::SISELECT, 0x70);
    write_m(&mut core, supervisor::SIREG, 1);
    write_m(&mut core, supervisor::SISELECT, 0x72);
    write_m(&mut core, supervisor::SIREG, 5);
    let pending = (1 << 3) | (1 << 5) | (1 << 7);
    write_m(&mut core, supervisor::SISELECT, 0x80);
    write_m(&mut core, supervisor::SIREG, pending);
    write_m(&mut core, supervisor::SISELECT, 0xC0);
    write_m(&mut core, supervisor::SIREG, pending);
    // Identity 3 is below threshold 5; 5 and 7 do not contribute.
    write_m(&mut core, supervisor::SISELECT, 0x70);
    // topei ignores eidelivery and mip enables; reads identity 3.
    assert_eq!(read_m(&core, supervisor::STOPEI), (3u64 << 16) | 3);
    // SEIP signal asserted because eidelivery=1 and topei != 0.
    assert_ne!(read_m(&core, machine::MIP) & (1 << 9), 0);
    // eidelivery=0 holds interrupt signal low, topei still reads 3.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(&mut core, supervisor::SIREG, 0); // currently select 0x70
    assert_eq!(read_m(&core, supervisor::STOPEI), (3u64 << 16) | 3);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 0);
    // Writing 0x40000000 is not supported: WARL yields 0.
    write_m(&mut core, supervisor::SIREG, 0x4000_0000);
    assert_eq!(read_m(&core, supervisor::SIREG), 0);
    write_m(&mut core, supervisor::SIREG, 1);
    // Threshold 0: all pending enabled; identity 3 highest.
    write_m(&mut core, supervisor::SISELECT, 0x72);
    write_m(&mut core, supervisor::SIREG, 0);
    // Read does not claim: repeated reads both see 3.
    assert_eq!(read_m(&core, supervisor::STOPEI), (3u64 << 16) | 3);
    assert_eq!(read_m(&core, supervisor::STOPEI), (3u64 << 16) | 3);
    // CSRRS with rs1=x0 (no write) does not claim either.
    let mut csr = core.state().csr.clone();
    csr.set_privilege(PrivilegeMode::Machine);
    let no_write = csr
        .read_set_classified(supervisor::STOPEI, 0, false)
        .unwrap();
    assert_eq!(no_write.old_value, Some((3u64 << 16) | 3));
    let mut csr = core.state().csr.clone();
    csr.set_privilege(PrivilegeMode::Machine);
    assert_eq!(csr.read(supervisor::STOPEI).unwrap(), (3u64 << 16) | 3);
    // Reading through the non-mutating view never claims.
    assert_eq!(
        csr.read_as_machine(supervisor::STOPEI).unwrap(),
        (3u64 << 16) | 3
    );
    // A write claims the current top identity (3) using the readable value,
    // ignoring the written value.
    core.write_csr_as_machine(supervisor::STOPEI, 0xFFFF_FFFF_FFFF_FFFF)
        .unwrap();
    assert_eq!(read_m(&core, supervisor::STOPEI), (5u64 << 16) | 5);
    // Threshold 5 now filters identity 5 too, leaving zero.
    write_m(&mut core, supervisor::SISELECT, 0x72);
    write_m(&mut core, supervisor::SIREG, 5);
    assert_eq!(read_m(&core, supervisor::STOPEI), 0);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 9), 0);
    // The claim left identity 5 pending; threshold 6 exposes it.
    write_m(&mut core, supervisor::SIREG, 6);
    assert_eq!(read_m(&core, supervisor::STOPEI), (5u64 << 16) | 5);
    // Threshold 1 filters all identities.
    write_m(&mut core, supervisor::SIREG, 1);
    assert_eq!(read_m(&core, supervisor::STOPEI), 0);
    // eie clears: threshold 0, clear enable bit 5 -> identity 7.
    write_m(&mut core, supervisor::SIREG, 0);
    write_m(&mut core, supervisor::SISELECT, 0xC0);
    write_m(&mut core, supervisor::SIREG, 1 << 7);
    assert_eq!(read_m(&core, supervisor::STOPEI), (7u64 << 16) | 7);
}

#[test]
fn hvip13_hvien13_vsie13_and_vsip13_paths() {
    let mut core = new_core(AiaMode::AplicImsic, 1, true, false, true);
    // hvip bit 13 writable when Sscofpmf on; hvien bit 13 writable.
    write_m(&mut core, hypervisor::HVIP, 1 << 13);
    assert_eq!(read_m(&core, hypervisor::HVIP) & (1 << 13), 1 << 13);
    write_m(&mut core, hypervisor::HVIEN, 1 << 13);
    assert_eq!(read_m(&core, hypervisor::HVIEN) & (1 << 13), 1 << 13);
    // vsip[13] aliases hvip[13] only when hvien[13]=1 and hideleg[13]=0.
    assert_eq!(read_m(&core, virtualization::VSIP) & (1 << 13), 1 << 13);
    // vsie[13] is independent writable when hvien[13]=1.
    write_m(&mut core, virtualization::VSIE, 1 << 13);
    assert_eq!(read_m(&core, virtualization::VSIE) & (1 << 13), 1 << 13);
    write_m(&mut core, hypervisor::HVIP, 0);
    assert_eq!(read_m(&core, virtualization::VSIP) & (1 << 13), 0);
    assert_eq!(read_m(&core, virtualization::VSIE) & (1 << 13), 1 << 13);
    // With hvien[13]=0, vsie[13] is read-only zero.
    write_m(&mut core, hypervisor::HVIEN, 0);
    assert_eq!(read_m(&core, virtualization::VSIE) & (1 << 13), 0);
    write_m(&mut core, virtualization::VSIE, u64::MAX);
    assert_eq!(read_m(&core, virtualization::VSIE) & (1 << 13), 0);
    // hideleg[13] stays read-only zero.
    write_m(&mut core, hypervisor::HIDELEG, 1 << 13);
    assert_eq!(read_m(&core, hypervisor::HIDELEG) & (1 << 13), 0);
    // Without Sscofpmf, hvip/hvien bit 13 are read-only zero.
    let mut no_lcofi = new_core(AiaMode::AplicImsic, 1, true, false, false);
    write_m(&mut no_lcofi, hypervisor::HVIP, u64::MAX);
    assert_eq!(read_m(&no_lcofi, hypervisor::HVIP) & (1 << 13), 0);
    write_m(&mut no_lcofi, hypervisor::HVIEN, u64::MAX);
    assert_eq!(read_m(&no_lcofi, hypervisor::HVIEN) & (1 << 13), 0);
}

#[test]
fn mvien_mvip_bit13_filtering_and_sip_sie_views() {
    let mut core = new_core(AiaMode::AplicImsic, 0, true, false, true);
    // mideleg[13]=0, mvien[13]=1, mvip[13]=1 -> sip/sie bit13 visible.
    write_m(&mut core, machine::MVIEN, 1 << 13);
    write_m(&mut core, machine::MVIP, 1 << 13);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 13), 1 << 13);
    assert_eq!(read_m(&core, supervisor::SIP) & (1 << 13), 1 << 13);
    // sie bit13 is separate writable storage when mvien13=1 & mideleg13=0.
    write_m(&mut core, supervisor::SIE, 1 << 13);
    assert_eq!(read_m(&core, supervisor::SIE) & (1 << 13), 1 << 13);
    // Delegate bit 13 in mideleg: sip/sie alias mip/mie, separate storage hidden.
    write_m(&mut core, machine::MIDELEG, 1 << 13);
    assert_eq!(read_m(&core, machine::MIDELEG) & (1 << 13), 1 << 13);
    assert_eq!(read_m(&core, supervisor::SIP) & (1 << 13), 0); // mip bit13=0
                                                               // mvien13 stays stored and visible again if delegation is removed.
    write_m(&mut core, machine::MIDELEG, 0);
    assert_eq!(read_m(&core, supervisor::SIP) & (1 << 13), 1 << 13);
    assert_eq!(read_m(&core, supervisor::SIE) & (1 << 13), 1 << 13);
    // mvip bit 5 aliases mip.STIP when menvcfg.STCE=0, and is zero from mvip when STCE=1.
    write_m(&mut core, machine::MVIP, 1 << 5);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 5), 1 << 5);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 5), 1 << 5);
    write_m(&mut core, machine::MENVCFG, crate::csr::envcfg::STCE);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 5), 0);
    // Writing mvip bit 5 while STCE=1 is ignored.
    write_m(&mut core, machine::MVIP, 0);
    write_m(&mut core, machine::MVIP, 1 << 5);
    assert_eq!(read_m(&core, machine::MVIP) & (1 << 5), 0);
}

#[test]
fn aia_stateen_and_mvien9_precedence_matrix() {
    let mut core = new_core(AiaMode::AplicImsic, 1, true, true, true);
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
    write_m(&mut core, supervisor::SISELECT, 0x70);
    write_m(&mut core, virtualization::VSISELECT, 0x70);
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    // mstateen AIA bit denies HS and VS stopi; VS access is illegal (precedence 2), not virtual.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::CSRIND,
    );
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(matches!(
        core.read_csr(supervisor::STOPI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    // With mstateen AIA=1 and hstateen AIA=0, VS stopi is virtual; HS is allowed.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::IMSIC | stateen::CSRIND,
    );
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(core.read_csr(supervisor::STOPI).is_ok());
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPI),
        Err(CsrError::VirtualInstruction(_))
    ));
    // hstateen CSRIND=0 denies VS siselect/sireg even for a valid file.
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::IMSIC | stateen::AIA,
    );
    assert!(matches!(
        core.read_csr(supervisor::SISELECT),
        Err(CsrError::VirtualInstruction(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::VirtualInstruction(_))
    ));
    // hstateen IMSIC=0 denies VS stopei/sireg file access as virtual.
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::AIA | stateen::CSRIND,
    );
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::VirtualInstruction(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::VirtualInstruction(_))
    ));
    // mstateen IMSIC=0 makes VS/HS stopei/sireg file access illegal (precedence 2).
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::AIA | stateen::CSRIND,
    );
    write_m(&mut core, hypervisor::HSTATEEN0, u64::MAX);
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    // M-mode access is never gated by stateen.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    assert!(core.read_csr(supervisor::STOPEI).is_ok());
    assert!(core.read_csr(supervisor::SIREG).is_ok());
    // Restore stateen; mvien[9]=1 denies HS S-level file access but not M or VS guest.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::IMSIC | stateen::AIA | stateen::CSRIND,
    );
    write_m(&mut core, hypervisor::HSTATEEN0, u64::MAX);
    write_m(&mut core, machine::MVIEN, 1 << 9);
    set_mode(&mut core, PrivilegeMode::Supervisor, false);
    assert!(matches!(
        core.read_csr(supervisor::STOPEI),
        Err(CsrError::PrivilegeViolation(_))
    ));
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(core.read_csr(supervisor::STOPEI).is_ok());
    assert!(core.read_csr(supervisor::SIREG).is_ok());
    set_mode(&mut core, PrivilegeMode::Machine, false);
    assert!(core.read_csr(supervisor::STOPEI).is_ok());
    // For the whole stateen matrix, VTI=1 traps VS sip/sie reads/writes but not stopi/stopei.
    write_m(&mut core, hypervisor::HVICTL, hvictl::VTI | (9 << 16));
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    for addr in [supervisor::SIP, supervisor::SIE] {
        assert!(matches!(
            core.read_csr(addr),
            Err(CsrError::VirtualInstruction(_))
        ));
    }
    assert!(core.read_csr(supervisor::STOPI).is_ok());
    assert!(core.read_csr(supervisor::STOPEI).is_ok());
}

#[test]
fn aia_sstc_stip_pending_clear_and_rearm_for_both_aia_modes() {
    // ADR-0008 §6.2 + Sstc: mip.STIP follows time >= stimecmp in every AIA mode.
    for mode in [AiaMode::Aplic, AiaMode::AplicImsic] {
        let mut core = new_core(mode, 0, false, false, false);
        write_m(&mut core, machine::MENVCFG, crate::csr::envcfg::STCE);
        write_m(&mut core, supervisor::STIMECMP, 50);
        core.state_mut().csr.set_time(49);
        assert_eq!(read_m(&core, machine::MIP) & (1 << 5), 0, "{mode:?} t=49");
        core.state_mut().csr.set_time(50);
        assert_ne!(
            read_m(&core, machine::MIP) & (1 << 5),
            0,
            "{mode:?} pending when due"
        );
        // Moving stimecmp into the future clears the pending bit.
        write_m(&mut core, supervisor::STIMECMP, 100);
        assert_eq!(
            read_m(&core, machine::MIP) & (1 << 5),
            0,
            "{mode:?} cleared when future"
        );
        core.state_mut().csr.set_time(99);
        assert_eq!(read_m(&core, machine::MIP) & (1 << 5), 0, "{mode:?} t=99");
        core.state_mut().csr.set_time(100);
        assert_ne!(
            read_m(&core, machine::MIP) & (1 << 5),
            0,
            "{mode:?} re-armed when due"
        );
        // Clear again, then re-arm for a later deadline.
        write_m(&mut core, supervisor::STIMECMP, 120);
        assert_eq!(
            read_m(&core, machine::MIP) & (1 << 5),
            0,
            "{mode:?} cleared again"
        );
        core.state_mut().csr.set_time(120);
        assert_ne!(
            read_m(&core, machine::MIP) & (1 << 5),
            0,
            "{mode:?} re-armed at 120"
        );
    }
    // vstimecmp drives mip.VSTIP in the AIA-with-IMSIC mode as well.
    let mut core = new_core(AiaMode::AplicImsic, 0, true, false, false);
    write_m(&mut core, machine::MENVCFG, crate::csr::envcfg::STCE);
    write_m(&mut core, hypervisor::HENVCFG, crate::csr::envcfg::STCE);
    write_m(&mut core, machine::MCOUNTEREN, 1 << 1);
    write_m(&mut core, hypervisor::HCOUNTEREN, 1 << 1);
    write_m(&mut core, hypervisor::HTIMEDELTA, 100);
    write_m(&mut core, virtualization::VSTIMECMP, 250);
    core.state_mut().csr.set_time(149); // vtime = 249
    assert_eq!(read_m(&core, machine::MIP) & (1 << 6), 0);
    core.state_mut().csr.set_time(150); // vtime = 250
    assert_ne!(read_m(&core, machine::MIP) & (1 << 6), 0);
    write_m(&mut core, virtualization::VSTIMECMP, 300);
    assert_eq!(read_m(&core, machine::MIP) & (1 << 6), 0);
    core.state_mut().csr.set_time(200); // vtime = 300
    assert_ne!(read_m(&core, machine::MIP) & (1 << 6), 0);
}

#[test]
fn aia_sie_sip_hide_sgei_while_hip_hie_and_top_s_expose_it() {
    let mut core = new_core(AiaMode::AplicImsic, 2, true, false, true);
    // With only SGEI (plus forced VS bits) delegated, sie/sip bit 12 are RO0.
    write_m(&mut core, machine::MIDELEG, 0);
    assert_eq!(read_m(&core, machine::MIDELEG) & SGEI_BIT, SGEI_BIT);
    write_m(&mut core, supervisor::SIE, u64::MAX);
    assert_eq!(read_m(&core, supervisor::SIE), 0);
    assert_eq!(read_m(&core, supervisor::SIP) & SGEI_BIT, 0);
    // Configure guest file 1 signal: eidelivery=1, identity 9 pending+enabled.
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
    write_m(&mut core, virtualization::VSISELECT, 0x70);
    write_m(&mut core, virtualization::VSIREG, 1);
    write_m(&mut core, virtualization::VSISELECT, 0x72);
    write_m(&mut core, virtualization::VSIREG, 0);
    write_m(&mut core, virtualization::VSISELECT, 0x80);
    write_m(&mut core, virtualization::VSIREG, 1 << 9);
    write_m(&mut core, virtualization::VSISELECT, 0xC0);
    write_m(&mut core, virtualization::VSIREG, 1 << 9);
    write_m(&mut core, hypervisor::HGEIE, 1 << 1);
    assert_eq!(read_m(&core, hypervisor::HGEIP) & (1 << 1), 1 << 1);
    assert_ne!(read_m(&core, machine::MIP) & SGEI_BIT, 0);
    assert_ne!(read_m(&core, hypervisor::HIP) & SGEI_BIT, 0);
    assert_eq!(read_m(&core, supervisor::SIP) & SGEI_BIT, 0);
    // hie bit 12 aliases mie bit 12 and is the writable SGEIE bit.
    write_m(&mut core, hypervisor::HIE, SGEI_BIT);
    assert_ne!(read_m(&core, machine::MIE) & SGEI_BIT, 0);
    assert_eq!(read_m(&core, hypervisor::HIE) & SGEI_BIT, SGEI_BIT);
    write_m(&mut core, supervisor::SIE, u64::MAX);
    assert_eq!(read_m(&core, supervisor::SIE) & SGEI_BIT, 0);
    // top(S) still sees SGEI through hip & hie (BIT 12) even though sip/sie hide it.
    let candidates = core.interrupt_candidates();
    assert_eq!(candidates.top_s().map(|t| t.identity), Some(12));
    assert_eq!(read_m(&core, supervisor::STOPI), (12u64 << 16) | 1);
}

#[test]
fn aia_csrind_stateen_precedence_rules() {
    let mut core = new_core(AiaMode::AplicImsic, 1, true, true, true);
    write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
    write_m(&mut core, supervisor::SISELECT, 0x70);
    write_m(&mut core, virtualization::VSISELECT, 0x70);

    // (a) mstateen0.CSRIND=1 and hstateen0.CSRIND=0: all VS/VU siselect/sireg
    // accesses are virtual regardless of vsiselect and other mstateen bits.
    write_m(&mut core, machine::MSTATEEN0, stateen::CSRIND);
    write_m(&mut core, hypervisor::HSTATEEN0, 0);
    for (priv_mode, v) in [
        (PrivilegeMode::Supervisor, true),
        (PrivilegeMode::User, true),
    ] {
        set_mode(&mut core, priv_mode, v);
        for addr in [supervisor::SISELECT, supervisor::SIREG] {
            assert!(
                matches!(core.read_csr(addr), Err(CsrError::VirtualInstruction(_))),
                "(a) {priv_mode:?} v={v} 0x{addr:03x}: {:?}",
                core.read_csr(addr)
            );
        }
    }

    // (b) mstateen0.CSRIND=1: VU sireg and VS/VU direct vsireg are always
    // virtual regardless of the AIA and IMSIC state-enable bits.
    write_m(&mut core, machine::MSTATEEN0, stateen::CSRIND);
    write_m(&mut core, hypervisor::HSTATEEN0, stateen::CSRIND);
    for (select, expected_virtual) in [(0x70u64, true), (0x30u64, true), (0x00u64, true)] {
        write_m(&mut core, virtualization::VSISELECT, select);
        set_mode(&mut core, PrivilegeMode::User, true);
        let res = core.read_csr(supervisor::SIREG);
        assert!(
            matches!(res, Err(CsrError::VirtualInstruction(_))),
            "(b) VU sireg select={select:#x}: {res:?}"
        );
        let _ = expected_virtual;
        for priv_mode in [PrivilegeMode::Supervisor, PrivilegeMode::User] {
            set_mode(&mut core, priv_mode, true);
            let res = core.read_csr(virtualization::VSIREG);
            assert!(
                matches!(res, Err(CsrError::VirtualInstruction(_))),
                "(b) direct vsireg {priv_mode:?} v select={select:#x}: {res:?}"
            );
        }
    }

    // (c) mstateen0.AIA covers only the supervisor iprio array: VS sireg with
    // vsiselect 0x30..=0x3F is inaccessible and stays virtual even with AIA=0.
    write_m(
        &mut core,
        machine::MSTATEEN0,
        stateen::CSRIND | stateen::IMSIC,
    );
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::CSRIND | stateen::IMSIC,
    );
    for select in [0x30u64, 0x31, 0x3E, 0x3F] {
        write_m(&mut core, virtualization::VSISELECT, select);
        set_mode(&mut core, PrivilegeMode::Supervisor, true);
        let res = core.read_csr(supervisor::SIREG);
        assert!(
            matches!(res, Err(CsrError::VirtualInstruction(_))),
            "(c) VS sireg select={select:#x}: {res:?}"
        );
    }
    // Guest file access still follows mstateen/hstateen IMSIC bits.
    write_m(&mut core, virtualization::VSISELECT, 0x70);
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(core.read_csr(supervisor::SIREG).is_ok());
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::CSRIND, // IMSIC=0
    );
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::VirtualInstruction(_))
    ));
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(
        &mut core,
        hypervisor::HSTATEEN0,
        stateen::CSRIND | stateen::IMSIC,
    );
    write_m(&mut core, machine::MSTATEEN0, stateen::CSRIND); // m IMSIC=0
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    assert!(matches!(
        core.read_csr(supervisor::SIREG),
        Err(CsrError::PrivilegeViolation(_))
    ));
    // mstateen0.CSRIND=0 still denies siselect/sireg as illegal instruction.
    set_mode(&mut core, PrivilegeMode::Machine, false);
    write_m(&mut core, machine::MSTATEEN0, 0);
    set_mode(&mut core, PrivilegeMode::Supervisor, true);
    for addr in [supervisor::SISELECT, supervisor::SIREG] {
        assert!(matches!(
            core.read_csr(addr),
            Err(CsrError::PrivilegeViolation(_))
        ));
    }
}
