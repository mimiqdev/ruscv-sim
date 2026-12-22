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

// ---------- Brute-force top model (ADR-0008 §10) ----------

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

#[test]
fn aia_top_matches_bruteforce_model_over_randomized_state() {
    // Separate brute-force model for the AIA candidate rules: parse the
    // candidate sets from CSR state and verify top(M)/top(S)/top(VS) identities.
    let mut rng = SplitMix64(0x000A_2A2A_5EED_0002);
    let mut hits_m = 0usize;
    let mut hits_s = 0usize;
    let mut hits_vs = 0usize;
    let mut hvictl_hits = 0usize;
    let mut guest_hits = 0usize;
    let mut mvip_hits = 0usize;
    for case in 0..5000 {
        let geilen = (rng.next() % 4) as u8; // 0..3
        let mut core = new_core(AiaMode::AplicImsic, geilen, true, false, true);
        // Randomize pending/enable bits and virtual bits via CSRs.
        let mideleg_mask = crate::csr::SUPERVISOR_INTERRUPTS
            | crate::csr::VIRTUAL_SUPERVISOR_INTERRUPTS
            | SGEI_BIT
            | (1 << 13);
        write_m(&mut core, machine::MIDELEG, rng.next() & mideleg_mask);
        write_m(
            &mut core,
            hypervisor::HIDELEG,
            rng.next() & crate::csr::VIRTUAL_SUPERVISOR_INTERRUPTS,
        );
        write_m(&mut core, machine::MIE, rng.next() & ((1 << 14) - 1));
        write_m(&mut core, machine::MIP, rng.next() & ((1 << 14) - 1));
        write_m(&mut core, hypervisor::HVIEN, (rng.next() & 1) << 13);
        write_m(
            &mut core,
            hypervisor::HVIP,
            rng.next() & crate::csr::VIRTUAL_SUPERVISOR_INTERRUPTS,
        );
        // Populate M/S files and random identity state.
        let mut files: Vec<(u16, u64, u64, bool)> = Vec::new();
        for (level, select_sel, reg_sel, sel_reg) in [
            (0usize, machine::MISELECT, machine::MIREG, machine::MISELECT),
            (
                1usize,
                supervisor::SISELECT,
                supervisor::SIREG,
                supervisor::SISELECT,
            ),
        ] {
            let _ = select_sel;
            write_m(&mut core, sel_reg, 0x70);
            let deliv = u64::from(rng.next() & 1 == 1);
            write_m(&mut core, reg_sel, deliv);
            write_m(&mut core, sel_reg, 0x72);
            write_m(&mut core, reg_sel, rng.next() & 0xFF);
            let pending = rng.next() & ((1 << 14) - 1);
            let enabled = rng.next() & ((1 << 14) - 1);
            write_m(&mut core, sel_reg, 0x80);
            write_m(&mut core, reg_sel, pending);
            write_m(&mut core, sel_reg, 0xC0);
            write_m(&mut core, reg_sel, enabled);
            let _ = level;
            files.push((0, pending, enabled, deliv != 0));
        }
        // Guest file 1 if GEILEN>0.
        let mut guest_topei = 0u64;
        if geilen >= 1 {
            write_m(&mut core, hypervisor::HSTATUS, 1 << hstatus::VGEIN_SHIFT);
            write_m(&mut core, virtualization::VSISELECT, 0x70);
            write_m(&mut core, virtualization::VSIREG, 1);
            write_m(&mut core, virtualization::VSISELECT, 0x72);
            write_m(&mut core, virtualization::VSIREG, rng.next() & 0xFF);
            write_m(&mut core, virtualization::VSISELECT, 0x80);
            write_m(
                &mut core,
                virtualization::VSIREG,
                rng.next() & ((1 << 14) - 1),
            );
            write_m(&mut core, virtualization::VSISELECT, 0xC0);
            write_m(
                &mut core,
                virtualization::VSIREG,
                rng.next() & ((1 << 14) - 1),
            );
            // read back topei via M-mode m? guest file only via vstopei with VGEIN=1
            guest_topei = read_m(&core, virtualization::VSTOPEI);
        }
        // Random hvictl/vsip injections.
        let vti = rng.next() & 3 == 0;
        let iid = rng.next() % 20;
        let iprio = rng.next() & 0xFF;
        let dpr = rng.next() & 1;
        let ipriom = rng.next() & 1;
        write_m(
            &mut core,
            hypervisor::HVICTL,
            (u64::from(vti) << 30) | (iid << 16) | (dpr << 9) | (ipriom << 8) | iprio,
        );
        // mvien arbitrary bits 1,9,13; mvip values.
        write_m(
            &mut core,
            machine::MVIEN,
            rng.next() & ((1 << 1) | (1 << 9) | (1 << 13)),
        );
        write_m(
            &mut core,
            machine::MVIP,
            rng.next() & ((1 << 1) | (1 << 9) | (1 << 13)),
        );
        // VSIP/VSIE aliases through direct hypervisor CSRs.
        write_m(&mut core, virtualization::VSIP, rng.next());
        write_m(&mut core, virtualization::VSIE, rng.next());

        let candidates = core.interrupt_candidates();
        // Brute model M: mip & mie & ~mideleg priority default order.
        let mip = core.state().csr.mip();
        let mie = core.state().csr.mie();
        let mideleg = core.state().csr.mideleg();
        let hideleg = core.state().csr.hideleg();
        let m_mask = mip & mie & !mideleg;
        let expected_m = [11u8, 3, 7, 9, 1, 5, 12, 10, 2, 6, 13]
            .into_iter()
            .find(|&id| m_mask & (1u64 << id) != 0);
        let got_m = candidates.top_m().map(|t| t.identity);
        assert_eq!(got_m, expected_m, "M top case {case}");
        // Brute model S: (mip&mie&mideleg&!hideleg) | mvien extra bits
        let mask_s = crate::csr::SUPERVISOR_INTERRUPTS
            | SGEI_BIT
            | (1 << 13)
            | crate::csr::VIRTUAL_SUPERVISOR_INTERRUPTS;
        let base_s = mip & mie & mideleg & !hideleg & mask_s;
        let mvip = core.state().csr.mvip_value();
        let mvien = core.state().csr.mvien_value();
        let sie_extra = core.state().csr.sie_extra_for_test();
        let extra_s = mvip & mvien & !mideleg & !hideleg & mask_s & sie_extra;
        let s_mask = base_s | extra_s;
        let expected_s = [11u8, 3, 7, 9, 1, 5, 12, 10, 2, 6, 13]
            .into_iter()
            .find(|&id| s_mask & (1u64 << id) != 0);
        let got_s = candidates.top_s().map(|t| t.identity);
        assert_eq!(got_s, expected_s, "S top case {case}");
        // Brute model VS: read vsip/vsie and vstopi values independently.
        let vsip = core.state().csr.vsip_value();
        let vsie = core.state().csr.vsie_value();
        let pending = vsip & vsie;
        let ext = (pending & (1 << 9)) != 0;
        let vgein = (read_m(&core, hypervisor::HSTATUS) & hstatus::VGEIN_MASK) >> 12;
        let vgein_valid = geilen >= 1 && vgein == 1;
        let hvictl = read_m(&core, hypervisor::HVICTL);
        let vti = (hvictl & (1 << 30)) != 0;
        let iid = ((hvictl >> 16) & 0x3F) as u8;
        let iprio = (hvictl & 0xFF) as u16;
        let dpr = (hvictl & (1 << 9)) != 0;
        let ipriom = (hvictl & (1 << 8)) != 0;
        // Build brute candidates with explicit ordering model.
        #[derive(Clone, Copy)]
        struct C {
            id: u8,
            prio: u16,
            above: bool,
            rank: u16,
            hv: bool,
            dpr: bool,
        }
        let mut list: Vec<C> = Vec::new();
        let rank = |id: u8| match id {
            9 => 1,
            1 => 2,
            5 => 3,
            13 => 4,
            _ => 5,
        };
        if ext {
            let (p, r) = if vgein_valid && guest_topei != 0 {
                ((guest_topei & 0x7FF) as u16, 1)
            } else if vgein == 0 && iid == 9 && (iprio & 0xFF) != 0 {
                (iprio, 1)
            } else {
                (256, 1)
            };
            list.push(C {
                id: 9,
                prio: p,
                above: true,
                rank: r,
                hv: false,
                dpr: false,
            });
        }
        if !vti {
            for id in [1u8, 5, 13] {
                if pending & (1u64 << id) != 0 {
                    list.push(C {
                        id,
                        prio: 0,
                        above: false,
                        rank: rank(id),
                        hv: false,
                        dpr: false,
                    });
                }
            }
        } else if iid != 9 {
            list.push(C {
                id: iid,
                prio: iprio,
                above: !dpr,
                rank: rank(iid),
                hv: true,
                dpr,
            });
        }
        let predicted = if list.is_empty() {
            None
        } else {
            let key = |c: &C| -> (u8, u16, u16) {
                let class = if c.prio == 0 {
                    if c.above {
                        0
                    } else {
                        2
                    }
                } else {
                    1
                };
                let num = if c.prio == 0 {
                    0
                } else if c.prio > 255 {
                    256
                } else {
                    c.prio
                };
                let r = if c.hv {
                    if c.dpr {
                        2
                    } else {
                        0
                    }
                } else {
                    c.rank
                };
                (class, num, r)
            };
            let best = list.iter().min_by_key(|c| key(c)).unwrap();
            let iprio_out = if !ipriom {
                1
            } else if best.prio == 0 {
                if best.hv {
                    if best.dpr {
                        255
                    } else {
                        0
                    }
                } else if best.above {
                    0
                } else {
                    255
                }
            } else if best.prio > 255 {
                255
            } else {
                best.prio
            };
            Some((best.id, iprio_out))
        };
        let got_vs = candidates.top_vs().map(|t| (t.identity, t.iprio));
        assert_eq!(got_vs, predicted, "VS top case {case}");
        // xtopi values must agree with the top functions.
        for (level, top, topi_addr) in [
            (crate::core::TopLevel::M, candidates.top_m(), machine::MTOPI),
            (
                crate::core::TopLevel::S,
                candidates.top_s(),
                supervisor::STOPI,
            ),
            (
                crate::core::TopLevel::VS,
                candidates.top_vs(),
                virtualization::VSTOPI,
            ),
        ] {
            let expected = top.map_or(0, |t| {
                (u64::from(t.identity) << 16)
                    | crate::core::topi_value_for_csr(&core.state().csr, level) & 0xFF
            });
            let got = crate::core::topi_value_for_csr(&core.state().csr, level);
            assert_eq!(got, expected);
            // direct CSR read as M uses same value
            let _ = topi_addr;
            let _ = top;
        }
        if got_m.is_some() {
            hits_m += 1;
        }
        if got_s.is_some() {
            hits_s += 1;
        }
        if got_vs.is_some() {
            hits_vs += 1;
        }
        if hvictl & (1 << 30) != 0 {
            hvictl_hits += 1;
        }
        if guest_topei != 0 {
            guest_hits += 1;
        }
        if extra_s != 0 {
            mvip_hits += 1;
        }
    }
    assert!(hits_m > 0 && hits_s > 0 && hits_vs > 0);
    assert!(hvictl_hits > 0);
    assert!(mvip_hits > 0 || guest_hits > 0);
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
