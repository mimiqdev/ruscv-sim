//! Randomized equivalence proof for the ADR-0008 §6.1 interrupt-selection
//! refactor (Milestone 10-A1).

use super::*;
use crate::csr::{
    hypervisor, machine, mstatus, virtualization, LCOFI_BIT, SUPERVISOR_INTERRUPTS,
    VIRTUAL_SUPERVISOR_INTERRUPTS,
};
use crate::memory::SimpleMemory;
use std::sync::{Arc, Mutex};

const ITERATIONS: usize = 10_000;

const ALL_INTERRUPT_BITS: u64 = SUPERVISOR_INTERRUPTS
    | VIRTUAL_SUPERVISOR_INTERRUPTS
    | (1 << 3)
    | (1 << 7)
    | (1 << 11)
    | LCOFI_BIT;

const REFERENCE_PRIORITY: [(u64, InterruptCause); 10] = [
    (
        1u64 << (InterruptCause::MachineExternal as u32),
        InterruptCause::MachineExternal,
    ),
    (
        1u64 << (InterruptCause::MachineSoftware as u32),
        InterruptCause::MachineSoftware,
    ),
    (
        1u64 << (InterruptCause::MachineTimer as u32),
        InterruptCause::MachineTimer,
    ),
    (
        1u64 << (InterruptCause::SupervisorExternal as u32),
        InterruptCause::SupervisorExternal,
    ),
    (
        1u64 << (InterruptCause::SupervisorSoftware as u32),
        InterruptCause::SupervisorSoftware,
    ),
    (
        1u64 << (InterruptCause::SupervisorTimer as u32),
        InterruptCause::SupervisorTimer,
    ),
    (
        1u64 << (InterruptCause::VirtualSupervisorExternal as u32),
        InterruptCause::VirtualSupervisorExternal,
    ),
    (
        1u64 << (InterruptCause::VirtualSupervisorSoftware as u32),
        InterruptCause::VirtualSupervisorSoftware,
    ),
    (
        1u64 << (InterruptCause::VirtualSupervisorTimer as u32),
        InterruptCause::VirtualSupervisorTimer,
    ),
    (
        1u64 << (InterruptCause::LocalCounterOverflow as u32),
        InterruptCause::LocalCounterOverflow,
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinningLevel {
    Machine,
    Supervisor,
    VirtualSupervisor,
}

fn reference_priority(candidates: u64) -> Option<(u8, InterruptCause)> {
    REFERENCE_PRIORITY
        .iter()
        .enumerate()
        .find(|(_, (bit, _))| candidates & bit != 0)
        .map(|(priority, &(_, cause))| (priority as u8, cause))
}

/// Test-only copy of the pre-refactor `accepted_interrupt` logic.
fn reference_accepted_interrupt(core: &RiscvCore) -> Option<(WinningLevel, InterruptCause)> {
    let mip_mie = core.state.csr.mip() & core.state.csr.mie();
    if mip_mie == 0 {
        return None;
    }
    let mideleg = core.state.csr.mideleg();
    let m_enabled = core.state.privilege != PrivilegeMode::Machine
        || (core.state.csr.mstatus() & mstatus::MIE) != 0;
    if m_enabled {
        let m_pending = mip_mie & !mideleg;
        if m_pending != 0 {
            if let Some((_, cause)) = REFERENCE_PRIORITY
                .into_iter()
                .find(|(bit, _)| m_pending & bit != 0)
            {
                return Some((WinningLevel::Machine, cause));
            }
        }
    }
    if core.state.privilege == PrivilegeMode::Machine {
        return None;
    }
    let hypervisor = core.state.csr.hypervisor();
    let v = hypervisor && core.state.virtualized;
    let hideleg = if hypervisor {
        core.state.csr.hideleg()
    } else {
        0
    };
    let hs_enabled = v
        || match core.state.privilege {
            PrivilegeMode::Supervisor => (core.state.csr.mstatus() & mstatus::SIE) != 0,
            PrivilegeMode::User => true,
            PrivilegeMode::Machine => false,
        };
    if hs_enabled {
        let hs_pending = mip_mie & mideleg & !hideleg;
        if hs_pending != 0 {
            return REFERENCE_PRIORITY
                .into_iter()
                .find(|(bit, _)| hs_pending & bit != 0)
                .map(|(_, cause)| (WinningLevel::Supervisor, cause));
        }
    }
    if v {
        let vs_enabled = match core.state.privilege {
            PrivilegeMode::Supervisor => (core.state.csr.vsstatus() & mstatus::SIE) != 0,
            PrivilegeMode::User => true,
            PrivilegeMode::Machine => false,
        };
        if vs_enabled {
            let vs_pending = mip_mie & mideleg & hideleg;
            if vs_pending != 0 {
                return REFERENCE_PRIORITY
                    .into_iter()
                    .find(|(bit, _)| vs_pending & bit != 0)
                    .map(|(_, cause)| (WinningLevel::VirtualSupervisor, cause));
            }
        }
    }
    None
}

/// Test-only copy of the pre-refactor WFI wake test.
fn reference_wfi_wake(core: &RiscvCore) -> bool {
    (core.state.csr.mip() & core.state.csr.mie()) != 0
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn bool(&mut self) -> bool {
        self.next() & 1 != 0
    }

    fn masked(&mut self, mask: u64) -> u64 {
        let raw = self.next();
        if raw & 0xF == 0 {
            raw
        } else {
            raw & mask
        }
    }
}

#[derive(Default)]
struct Coverage {
    machine_win: usize,
    supervisor_win: usize,
    virtual_supervisor_win: usize,
    no_winner: usize,
    wake_without_trap: usize,
    top_m_nonempty: usize,
    top_s_nonempty: usize,
    top_vs_nonempty: usize,
}

fn new_core(hypervisor_enabled: bool, sscofpmf_enabled: bool) -> RiscvCore {
    let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
    let mut core = RiscvCore::new(mem.clone(), mem);
    core.set_sscofpmf(sscofpmf_enabled).unwrap();
    core.set_hypervisor(hypervisor_enabled).unwrap();
    core.reset(0, 0);
    core
}

#[test]
fn randomized_top_matches_reference_for_acceptance_and_wfi_wake() {
    let mut rng = SplitMix64(0x000A_1A1A_5EED_0001);
    for hypervisor_enabled in [false, true] {
        for sscofpmf_enabled in [false, true] {
            let mut core = new_core(hypervisor_enabled, sscofpmf_enabled);
            let mut coverage = Coverage::default();
            for case in 0..ITERATIONS {
                let mstatus_value = rng.masked(mstatus::MIE | mstatus::SIE);
                let vsstatus_value = rng.masked(mstatus::SIE);
                let mideleg_value = rng.masked(ALL_INTERRUPT_BITS);
                let hideleg_value = rng.masked(VIRTUAL_SUPERVISOR_INTERRUPTS);
                let mie_value = rng.masked(ALL_INTERRUPT_BITS);
                let mip_value = rng.masked(ALL_INTERRUPT_BITS);
                let hvip_value = rng.masked(VIRTUAL_SUPERVISOR_INTERRUPTS);
                let privilege = match rng.next() % 3 {
                    0 => PrivilegeMode::User,
                    1 => PrivilegeMode::Supervisor,
                    _ => PrivilegeMode::Machine,
                };
                let virtualized = rng.bool();

                core.write_csr_as_machine(machine::MSTATUS, mstatus_value)
                    .unwrap();
                if hypervisor_enabled {
                    core.write_csr_as_machine(virtualization::VSSTATUS, vsstatus_value)
                        .unwrap();
                }
                core.write_csr_as_machine(machine::MIDELEG, mideleg_value)
                    .unwrap();
                if hypervisor_enabled {
                    core.write_csr_as_machine(hypervisor::HIDELEG, hideleg_value)
                        .unwrap();
                }
                core.write_csr_as_machine(machine::MIE, mie_value).unwrap();
                core.write_csr_as_machine(machine::MIP, mip_value).unwrap();
                if hypervisor_enabled {
                    core.write_csr_as_machine(hypervisor::HVIP, hvip_value)
                        .unwrap();
                }
                core.state_mut().privilege = privilege;
                core.state_mut().virtualized = virtualized;
                core.sync_csr_extension_metadata();

                let expected = reference_accepted_interrupt(&core);
                let actual = core.accepted_interrupt();
                assert_eq!(
                    actual,
                    expected.map(|(_, cause)| cause),
                    "trap acceptance mismatch: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled} case={case} privilege={privilege:?} V={} mip={:#x} mie={:#x} mideleg={:#x} hideleg={:#x} mstatus={:#x} vsstatus={:#x}",
                    core.state().virtualized,
                    core.state().csr.mip(),
                    core.state().csr.mie(),
                    core.state().csr.mideleg(),
                    core.state().csr.hideleg(),
                    core.state().csr.mstatus(),
                    core.state().csr.vsstatus(),
                );

                let reference_wake = reference_wfi_wake(&core);
                let new_wake = core.any_top_pending();
                assert_eq!(
                    new_wake,
                    reference_wake,
                    "WFI wake mismatch: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled} case={case} mip={:#x} mie={:#x}",
                    core.state().csr.mip(),
                    core.state().csr.mie(),
                );

                let csr = &core.state().csr;
                let pending = csr.mip() & csr.mie();
                let mideleg = csr.mideleg();
                let hideleg = if csr.hypervisor() { csr.hideleg() } else { 0 };
                let m_candidates = pending & !mideleg;
                let s_candidates = pending & mideleg & !hideleg;
                let vs_candidates = pending & mideleg & hideleg;
                let candidates = core.interrupt_candidates();
                let top_m = candidates.top_m();
                let top_s = candidates.top_s();
                let top_vs = candidates.top_vs();
                assert_eq!(
                    top_m.map(|top| (top.priority, top.cause)),
                    reference_priority(m_candidates),
                    "top(M) mismatch: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled} case={case}"
                );
                assert_eq!(
                    top_s.map(|top| (top.priority, top.cause)),
                    reference_priority(s_candidates),
                    "top(S) mismatch: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled} case={case}"
                );
                assert_eq!(
                    top_vs.map(|top| (top.priority, top.cause)),
                    reference_priority(vs_candidates),
                    "top(VS) mismatch: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled} case={case}"
                );
                for top in [top_m, top_s, top_vs].into_iter().flatten() {
                    assert_eq!(u64::from(top.identity), top.cause as u64);
                }
                assert_eq!(new_wake, (m_candidates | s_candidates | vs_candidates) != 0);

                coverage.top_m_nonempty += usize::from(top_m.is_some());
                coverage.top_s_nonempty += usize::from(top_s.is_some());
                coverage.top_vs_nonempty += usize::from(top_vs.is_some());
                match expected {
                    Some((WinningLevel::Machine, _)) => coverage.machine_win += 1,
                    Some((WinningLevel::Supervisor, _)) => coverage.supervisor_win += 1,
                    Some((WinningLevel::VirtualSupervisor, _)) => {
                        coverage.virtual_supervisor_win += 1;
                    }
                    None => coverage.no_winner += 1,
                }
                if reference_wake && expected.is_none() {
                    coverage.wake_without_trap += 1;
                }
            }

            assert!(
                coverage.machine_win > 0,
                "M level never won: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled}"
            );
            assert!(
                coverage.supervisor_win > 0,
                "HS level never won: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled}"
            );
            assert!(
                coverage.no_winner > 0,
                "no-winner case missing: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled}"
            );
            assert!(coverage.wake_without_trap > 0, "wake-without-trap case missing: H={hypervisor_enabled} Sscofpmf={sscofpmf_enabled}");
            assert!(coverage.top_m_nonempty > 0);
            assert!(coverage.top_s_nonempty > 0);
            if hypervisor_enabled {
                assert!(
                    coverage.virtual_supervisor_win > 0,
                    "VS level never won: Sscofpmf={sscofpmf_enabled}"
                );
                assert!(coverage.top_vs_nonempty > 0);
            } else {
                assert_eq!(coverage.virtual_supervisor_win, 0);
                assert_eq!(coverage.top_vs_nonempty, 0);
            }
        }
    }
}

/// Every bit that can be both pending and enabled has a priority entry, so a
/// WFI wake always has a top candidate. SGEIP (bit 12) and other unimplemented
/// identities are not writable in `mie` or `mip`.
#[test]
fn every_enabled_pending_bit_has_a_priority_entry() {
    let prioritized = REFERENCE_PRIORITY
        .iter()
        .fold(0, |mask, (bit, _)| mask | bit);
    for hypervisor_enabled in [false, true] {
        for sscofpmf_enabled in [false, true] {
            let mut core = new_core(hypervisor_enabled, sscofpmf_enabled);
            core.write_csr_as_machine(machine::MIE, u64::MAX).unwrap();
            core.write_csr_as_machine(machine::MIP, u64::MAX).unwrap();
            if hypervisor_enabled {
                core.write_csr_as_machine(hypervisor::HIE, u64::MAX)
                    .unwrap();
                core.write_csr_as_machine(hypervisor::HVIP, u64::MAX)
                    .unwrap();
            }
            let csr = &core.state().csr;
            assert_ne!(csr.mip() & csr.mie(), 0);
            assert_eq!(csr.mie() & !prioritized, 0);
            assert_eq!(csr.mip() & !prioritized, 0);

            for bit in (0..64).map(|shift| 1u64 << shift) {
                core.write_csr_as_machine(machine::MIE, bit).unwrap();
                let candidates = core.interrupt_candidates();
                let has_top = candidates.top_m().is_some()
                    || candidates.top_s().is_some()
                    || candidates.top_vs().is_some();
                assert_eq!(core.any_top_pending(), reference_wfi_wake(&core));
                assert_eq!(core.any_top_pending(), has_top);
            }
        }
    }
}

#[test]
fn interrupt_code_with_high_bits_is_not_delegated_modulo_u32() {
    let mut core = new_core(true, false);
    core.write_csr_as_machine(machine::MTVEC, 0x1000).unwrap();
    core.write_csr_as_machine(crate::csr::supervisor::STVEC, 0x2000)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSTVEC, 0x3000)
        .unwrap();
    core.write_csr_as_machine(machine::MIDELEG, 1u64 << 5)
        .unwrap();
    core.write_csr_as_machine(hypervisor::HIDELEG, 1u64 << 5)
        .unwrap();

    let high_code = (1u64 << 63) | (1u64 << 32) | 5;
    for (priv_mode, virtualized) in [
        (PrivilegeMode::Supervisor, false),
        (PrivilegeMode::Supervisor, true),
    ] {
        let mut handler = TrapHandler::new();
        core.state_mut().privilege = priv_mode;
        core.state_mut().virtualized = virtualized;
        core.state_mut().csr.set_privilege(priv_mode);
        core.state_mut().csr.set_virtualized(virtualized);

        let target = handler
            .handle_trap_checked_with_extra_and_target(
                Trap::InterruptCode(high_code),
                0x8000,
                0,
                TrapExtra::default(),
                None,
                core.state_mut(),
            )
            .unwrap();
        assert_eq!(target, 0x1000);
        assert_eq!(core.state().privilege, PrivilegeMode::Machine);
        assert!(!core.state().virtualized);
    }
}
