//! `RiscvCore` single-step fetch, decode, dispatch, retirement, and run loop.

use super::*;

/// Fixed default priority order of the implemented major interrupts
/// (ADR-0004 Milestone 6 amendment, ADR-0008 §6.1). Kept unchanged for AIA-off.
const INTERRUPT_PRIORITY: [(u64, InterruptCause); 10] = [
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

/// AIA default priority order: SGEI (12) sits between STI (5) and VSEI (10).
const INTERRUPT_PRIORITY_AIA: [(u64, InterruptCause); 11] = [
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
        1u64 << (InterruptCause::SupervisorGuestExternal as u32),
        InterruptCause::SupervisorGuestExternal,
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

/// Highest-priority candidate at one privilege level (ADR-0008 §6.1).
///
/// Returns the major identity, fixed priority rank (0 is highest), and
/// architectural trap cause. It ignores the current privilege mode and all
/// global interrupt enables; delegation is already part of the candidate set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopInterrupt {
    /// Major interrupt identity (the interrupt cause number).
    pub(crate) identity: u8,
    /// Fixed priority rank; smaller values have higher priority.
    pub(crate) priority: u8,
    /// Architectural trap cause for this candidate.
    pub(crate) cause: InterruptCause,
    /// Priority number reported by `*topi` (bits 7:0).
    pub(crate) iprio: u16,
}

/// Privilege level a `top` candidate belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopLevel {
    M,
    S,
    VS,
}

/// One selected interrupt from the three `top` functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcceptedInterrupt {
    pub(crate) level: TopLevel,
    pub(crate) top: TopInterrupt,
    aia: bool,
}

impl AcceptedInterrupt {
    pub(crate) fn into_trap(self) -> (Trap, Option<crate::core::trap::InterruptTarget>) {
        use crate::core::trap::InterruptTarget;
        let identity = u16::from(self.top.identity);
        let target = match self.level {
            TopLevel::M => InterruptTarget::Machine,
            TopLevel::S => InterruptTarget::Supervisor,
            TopLevel::VS => InterruptTarget::VirtualSupervisor,
        };
        let cause = self.top.cause;
        // A VS-level candidate with AIA uses VS numbering. Never translate its
        // identity through `InterruptCause::vs_code`; the legacy pre-AIA path
        // keeps the HS-numbered VirtualSupervisor* causes and their mapping.
        let trap = match self.level {
            TopLevel::VS if !self.aia => Trap::Interrupt(cause),
            TopLevel::VS => match cause {
                InterruptCause::VirtualSupervisorSoftware
                | InterruptCause::VirtualSupervisorTimer
                | InterruptCause::VirtualSupervisorExternal => {
                    Trap::InterruptCode(u64::from(identity))
                }
                _ if (cause as u64) == u64::from(identity) => Trap::Interrupt(cause),
                _ => Trap::InterruptCode(u64::from(identity)),
            },
            _ => {
                if (cause as u64) == u64::from(identity) {
                    Trap::Interrupt(cause)
                } else if let Some(c) = InterruptCause::from_identity(identity) {
                    Trap::Interrupt(c)
                } else {
                    Trap::InterruptCode(u64::from(identity))
                }
            }
        };
        (trap, Some(target))
    }

    fn to_trap(self) -> (Trap, Option<crate::core::trap::InterruptTarget>) {
        self.into_trap()
    }
}

/// One sample of the interrupt candidates at each privilege level, partitioned
/// from `mip & mie` by delegation (ADR-0008 §6.1).
#[derive(Debug, Clone, Copy)]
pub(crate) struct InterruptCandidates {
    m: u64,
    s: u64,
    vs: u64,
    aia: bool,
    vs_aia: Option<TopInterrupt>,
}

impl InterruptCandidates {
    /// True when at least one level has a candidate.
    #[inline]
    pub(crate) fn any(self) -> bool {
        if self.aia {
            self.m != 0 || self.s != 0 || self.vs_aia.is_some()
        } else {
            (self.m | self.s | self.vs) != 0
        }
    }

    /// Highest-priority M-level candidate, ignoring privilege and global enables.
    #[inline]
    pub(crate) fn top_m(self) -> Option<TopInterrupt> {
        Self::top(self.m, self.aia)
    }

    /// Highest-priority S/HS-level candidate, ignoring privilege and global enables.
    #[inline]
    pub(crate) fn top_s(self) -> Option<TopInterrupt> {
        Self::top(self.s, self.aia)
    }

    /// Highest-priority VS-level candidate, ignoring privilege and global enables.
    #[inline]
    pub(crate) fn top_vs(self) -> Option<TopInterrupt> {
        if self.aia {
            self.vs_aia
        } else {
            Self::top(self.vs, false)
        }
    }

    #[inline]
    fn top(candidates: u64, aia: bool) -> Option<TopInterrupt> {
        if candidates == 0 {
            return None;
        }
        if aia {
            INTERRUPT_PRIORITY_AIA
                .iter()
                .enumerate()
                .find(|(_, (bit, _))| candidates & bit != 0)
                .map(|(priority, &(bit, cause))| TopInterrupt {
                    identity: bit.trailing_zeros() as u8,
                    priority: priority as u8,
                    cause,
                    iprio: 1,
                })
        } else {
            INTERRUPT_PRIORITY
                .iter()
                .enumerate()
                .find(|(_, (bit, _))| candidates & bit != 0)
                .map(|(priority, &(bit, cause))| TopInterrupt {
                    identity: bit.trailing_zeros() as u8,
                    priority: priority as u8,
                    cause,
                    iprio: 1,
                })
        }
    }
}

/// One VS-level candidate before ordering (AIA §VSLevel `vstopi` list).
#[derive(Debug, Clone, Copy)]
struct VsCandidate {
    identity: u8,
    priority_number: u16,
    default_above_sei: bool,
    tie_rank: u16,
    hvictl: bool,
    dpr: bool,
}

fn default_rank_vs(identity: u8) -> u16 {
    match identity {
        9 => 1,
        1 => 2,
        5 => 3,
        13 => 4,
        _ => 5,
    }
}

fn effective_vs_key(cand: &VsCandidate) -> (u16, u16, u16) {
    let class = if cand.priority_number == 0 {
        if cand.default_above_sei {
            0
        } else {
            2
        }
    } else {
        1
    };
    let number = if cand.priority_number == 0 {
        0
    } else if cand.priority_number > 255 {
        256
    } else {
        cand.priority_number
    };
    let rank = if cand.hvictl {
        if cand.dpr {
            2
        } else {
            0
        }
    } else {
        cand.tie_rank
    };
    (class, number, rank)
}

fn compute_vs_aia_top(csr: &crate::csr::CsrFile) -> Option<TopInterrupt> {
    let vsip = csr.vsip_value();
    let vsie = csr.vsie_value();
    let pending = vsip & vsie;
    let vti = csr.hvictl_vti();
    let iid = csr.hvictl_iid();
    let hvictl_dpr = csr.hvictl_dpr();
    let hvictl_iprio = csr.hvictl_iprio();
    let ipriom = csr.hvictl_ipriom();
    let geilen = csr.aia_geilen();
    let has_imsic = csr.aia_has_imsic();
    let vgein = csr.vgein();
    let vgein_valid = has_imsic && vgein >= 1 && vgein <= u64::from(geilen);
    let guest_topei = csr.guest_topei_value();
    let ext_pending = (pending & (1u64 << 9)) != 0;

    // The AIA candidate list reduces to at most two finalists: one virtual
    // supervisor external interrupt and one non-external candidate.
    let external = ext_pending.then(|| {
        let (num, tie_rank) = if vgein_valid && guest_topei != 0 {
            ((guest_topei & 0x7FF) as u16, 1)
        } else if vgein == 0 && iid == 9 && hvictl_iprio != 0 {
            (u16::from(hvictl_iprio), 1)
        } else {
            (256, 1)
        };
        VsCandidate {
            identity: 9,
            priority_number: num,
            default_above_sei: true,
            tie_rank,
            hvictl: false,
            dpr: false,
        }
    });
    let other = if !vti {
        let mask = pending & !(1u64 << 9);
        // Only VS-numbered standard supervisor interrupts exist here: 1,5,13.
        let mut best: Option<VsCandidate> = None;
        for id in [1u8, 5, 13] {
            if mask & (1u64 << id) == 0 {
                continue;
            }
            let candidate = VsCandidate {
                identity: id,
                priority_number: 0,
                default_above_sei: false,
                tie_rank: default_rank_vs(id),
                hvictl: false,
                dpr: false,
            };
            if best
                .as_ref()
                .is_none_or(|current| effective_vs_key(&candidate) < effective_vs_key(current))
            {
                best = Some(candidate);
            }
        }
        best
    } else if iid != 9 {
        Some(VsCandidate {
            identity: iid,
            priority_number: u16::from(hvictl_iprio),
            default_above_sei: !hvictl_dpr,
            tie_rank: default_rank_vs(iid),
            hvictl: true,
            dpr: hvictl_dpr,
        })
    } else {
        None
    };
    let winner = match (external, other) {
        (Some(a), Some(b)) => {
            if effective_vs_key(&a) <= effective_vs_key(&b) {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let iprio = if !ipriom {
        1
    } else if winner.priority_number == 0 {
        if winner.hvictl {
            if hvictl_dpr {
                255
            } else {
                0
            }
        } else if winner.default_above_sei {
            0
        } else {
            255
        }
    } else if winner.priority_number > 255 {
        255
    } else {
        winner.priority_number
    };
    Some(TopInterrupt {
        identity: winner.identity,
        priority: default_rank_vs(winner.identity) as u8,
        cause: InterruptCause::from_identity(u16::from(winner.identity))
            .unwrap_or(InterruptCause::SupervisorExternal),
        iprio,
    })
}

/// Sample the `top` candidates for one CSR state.
pub(crate) fn interrupt_candidates_for_csr(csr: &crate::csr::CsrFile) -> InterruptCandidates {
    if csr.aia().is_some() {
        let pending = csr.mip() & csr.mie();
        let mideleg = csr.mideleg();
        let hideleg = if csr.hypervisor() { csr.hideleg() } else { 0 };
        let m = pending & !mideleg;
        let delegated = pending & mideleg & !hideleg;
        let s = delegated | csr.mvien_s_candidates();
        InterruptCandidates {
            m,
            s,
            vs: 0,
            aia: true,
            vs_aia: compute_vs_aia_top(csr),
        }
    } else {
        let pending = csr.mip() & csr.mie();
        if pending == 0 {
            return InterruptCandidates {
                m: 0,
                s: 0,
                vs: 0,
                aia: false,
                vs_aia: None,
            };
        }
        let mideleg = csr.mideleg();
        let hideleg = if csr.hypervisor() { csr.hideleg() } else { 0 };
        let delegated = pending & mideleg;
        InterruptCandidates {
            m: pending & !mideleg,
            s: delegated & !hideleg,
            vs: delegated & hideleg,
            aia: false,
            vs_aia: None,
        }
    }
}

/// Read the `*topi` CSR value for one level from the single `top` source.
pub(crate) fn topi_value_for_csr(csr: &crate::csr::CsrFile, level: TopLevel) -> u64 {
    let candidates = interrupt_candidates_for_csr(csr);
    let top = match level {
        TopLevel::M => candidates.top_m(),
        TopLevel::S => candidates.top_s(),
        TopLevel::VS => candidates.top_vs(),
    };
    top.map_or(0, |top| {
        (u64::from(top.identity) << 16) | (u64::from(top.iprio) & 0xFF)
    })
}

impl RiscvCore {
    /// Execute one Hart turn and return its typed semantic outcome.
    ///
    /// Architectural exceptions are entered here and returned as
    /// [`StepOutcome::TrapEntered`].  Only host/backend or invariant failures
    /// use [`StepOutcome::SimulatorFailure`]; no error-string inspection is
    /// involved in that classification.
    pub fn step_outcome(&mut self) -> StepOutcome {
        self.step_transition(false).outcome
    }

    /// Execute once and optionally materialize authoritative completed Hart
    /// facts. There is no observer callback during this call. Delivery is an
    /// outer operation on the returned immutable observation.
    pub fn step_transition(&mut self, observe: bool) -> HartTransition {
        self.state.csr.begin_observation(false);
        self.sync_csr_extension_metadata();
        if !self.hypervisor || self.state.privilege == PrivilegeMode::Machine {
            self.state.virtualized = false;
            self.state.csr.set_virtualized(false);
        }
        let before = observe.then(|| self.state.clone());
        let before_pc = self.state.pc;
        let before_privilege = self.state.privilege;
        let minstret_before = self.state.csr.minstret_value();
        self.observation_demand = observe;
        self.observed_before_ext = None;
        self.observed_ext_vrf = None;
        self.memory_journal = observe.then(|| RefCell::new(Vec::new()));
        self.gpr_destinations = 0;
        let (outcome, instruction_attempted, stepped) = self.execute_turn();
        // A single-step publishes DebugHalted. The retirement or trap that
        // D9 already counted is still the control fact and the observation.
        let fact = stepped.as_ref().unwrap_or(&outcome);
        let control = ControlFacts {
            before_pc,
            after_pc: self.state.pc,
            before_privilege,
            after_privilege: self.state.privilege,
            instruction_attempted,
            retired: matches!(fact, StepOutcome::InstructionRetired(_)),
            trap_entered: matches!(fact, StepOutcome::TrapEntered(_)),
            minstret_before,
            minstret_after: self.state.csr.minstret_value(),
        };
        let memory = self.memory_journal.take().map(RefCell::into_inner);
        let before_ext = self.observed_before_ext.take();
        let precomputed_vrf = self.observed_ext_vrf.take();
        let observation = before.and_then(|before| {
            let ext_obs = match (precomputed_vrf, before_ext.as_ref()) {
                (Some(vrf), _) => Some(observation::ExtObservation::PrecomputedVrf(vrf)),
                (None, Some((idx, st))) => {
                    Some(observation::ExtObservation::Pending(*idx, st.as_ref()))
                }
                (None, None) => None,
            };
            observation::build(
                &before,
                &mut self.state,
                ext_obs,
                &self.ext_states,
                fact,
                self.gpr_destinations,
                memory.unwrap_or_default(),
            )
        });
        self.state.csr.begin_observation(false);
        self.state.csr.begin_fp_csr_observation(false);
        self.state.fpr.begin_observation(false);
        self.observation_demand = false;
        self.gpr_destinations = 0;
        HartTransition {
            outcome,
            control,
            observation,
        }
    }

    /// Return the outcome, whether an instruction attempt began, and the
    /// instruction or trap a single-step wrapped, when one committed.
    pub(super) fn execute_turn(&mut self) -> (StepOutcome, bool, Option<StepOutcome>) {
        if let Some(failure) = &self.unresolved_physical_access {
            return (StepOutcome::SimulatorFailure(failure.clone()), false, None);
        }

        // CoreState is the architectural mode authority at this boundary.
        // Keep CSR access checks synchronized even when a debugger/test edits
        // the public state through `state_mut`.
        if self.state.csr.get_privilege() != self.state.privilege {
            self.state.csr.set_privilege(self.state.privilege);
        }
        if self.state.csr.virtualized() != self.state.virtualized {
            self.state.csr.set_virtualized(self.state.virtualized);
        }
        self.sync_csr_extension_metadata();

        // Debug Mode does not retire. A repeated call keeps the recorded cause.
        if self.debug.halted {
            let cause = self
                .debug
                .cause
                .expect("Debug Mode records the cause that entered it");
            return (
                StepOutcome::DebugHalted {
                    cause,
                    completed_turn: false,
                },
                false,
                None,
            );
        }

        // haltreq is higher than a takeable interrupt and higher than step.
        // Debug 1.0 cause-priority table. Contract D6. A waiting WFI has
        // already retired, so dpc is that instruction plus 4.
        if self.debug.haltreq {
            return (
                self.enter_debug(DebugCause::HaltReq, self.state.pc, false),
                false,
                None,
            );
        }

        // Setting `step` while already in a WFI wait returns Waiting.
        if self.wfi_wait {
            let wake = self.any_top_pending();
            if !wake {
                return (StepOutcome::Waiting, false, None);
            }
            self.wfi_wait = false;
        }

        // stepie is fixed 0, so a takeable interrupt waits until after the step.
        if self.debug.take_interrupt_this_turn() {
            if let Some(accepted) = self.accepted_interrupt_full() {
                // Privileged §3.1.9 evaluates the interrupt before the next
                // instruction. A takeable pending interrupt is taken at this
                // PC, including a WFI. mepc is that address.
                let (trap, target) = accepted.to_trap();
                return (
                    self.enter_trap_commit_with_target(
                        trap,
                        self.state.pc,
                        0,
                        TrapExtra::default(),
                        None,
                        target,
                    ),
                    false,
                    None,
                );
            }
        }

        let outcome = self.execute_instruction();
        if self.debug.step {
            let stepped = match &outcome {
                StepOutcome::InstructionRetired(_) | StepOutcome::TrapEntered(_) => {
                    Some(outcome.clone())
                }
                _ => None,
            };
            return (self.finish_step(outcome), true, stepped);
        }
        (outcome, true, None)
    }

    pub(super) fn enter_debug(
        &mut self,
        cause: DebugCause,
        dpc: u64,
        completed_turn: bool,
    ) -> StepOutcome {
        self.debug.halted = true;
        self.debug.cause = Some(cause);
        self.debug.prv = self.state.privilege;
        self.debug.v = self.hypervisor && self.state.virtualized;
        self.debug.dpc = debug_mode::legal_dpc(dpc, self.isa.allows_compressed());
        self.clear_reservation();
        self.wfi_wait = false;
        StepOutcome::DebugHalted {
            cause,
            completed_turn,
        }
    }

    pub(super) fn finish_step(&mut self, outcome: StepOutcome) -> StepOutcome {
        match outcome {
            StepOutcome::DebugHalted { .. }
            | StepOutcome::SimulatorFailure(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::Waiting => outcome,
            StepOutcome::InstructionRetired(retired) => {
                self.wfi_wait = false;
                self.enter_debug(DebugCause::Step, retired.next_pc, true)
            }
            StepOutcome::TrapEntered(_) => self.enter_debug(DebugCause::Step, self.state.pc, true),
        }
    }

    /// Sample the candidates of all three levels once.
    #[inline]
    pub(crate) fn interrupt_candidates(&self) -> InterruptCandidates {
        interrupt_candidates_for_csr(&self.state.csr)
    }

    /// True when any of `top(M)`, `top(S)`, or `top(VS)` is non-empty.
    #[inline]
    pub(crate) fn any_top_pending(&self) -> bool {
        self.interrupt_candidates().any()
    }

    pub(super) fn accepted_interrupt_full(&self) -> Option<AcceptedInterrupt> {
        let candidates = self.interrupt_candidates();
        if !candidates.any() {
            return None;
        }
        let csr = &self.state.csr;
        let m_enabled = self.state.privilege != PrivilegeMode::Machine
            || (csr.mstatus() & crate::csr::mstatus::MIE) != 0;
        if m_enabled {
            if let Some(top) = candidates.top_m() {
                return Some(AcceptedInterrupt {
                    level: TopLevel::M,
                    top,
                    aia: candidates.aia,
                });
            }
        }
        if self.state.privilege == PrivilegeMode::Machine {
            return None;
        }
        let hypervisor = csr.hypervisor();
        let v = hypervisor && self.state.virtualized;
        // Per Privileged Spec §18.5.1, select by target privilege first (M -> HS -> VS),
        // then interrupt priority within that target privilege. HS-level interrupts are
        // always globally enabled while V=1, and include non-hideleg virtual interrupts.
        let hs_enabled = v
            || match self.state.privilege {
                PrivilegeMode::Supervisor => (csr.mstatus() & crate::csr::mstatus::SIE) != 0,
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
        if hs_enabled {
            if let Some(top) = candidates.top_s() {
                return Some(AcceptedInterrupt {
                    level: TopLevel::S,
                    top,
                    aia: candidates.aia,
                });
            }
        }
        if v {
            let vs_enabled = match self.state.privilege {
                PrivilegeMode::Supervisor => (csr.vsstatus() & crate::csr::mstatus::SIE) != 0,
                PrivilegeMode::User => true,
                PrivilegeMode::Machine => false,
            };
            if vs_enabled {
                if let Some(top) = candidates.top_vs() {
                    return Some(AcceptedInterrupt {
                        level: TopLevel::VS,
                        top,
                        aia: candidates.aia,
                    });
                }
            }
        }
        None
    }

    pub(super) fn accepted_interrupt(&self) -> Option<InterruptCause> {
        self.accepted_interrupt_full()
            .map(|accepted| accepted.top.cause)
    }

    /// One parcel fetch's raw bytes. `va`/`paddr` are the same address
    /// before and after translation; the typed compatibility route converts
    /// `va` by the configured base while the raw port takes `paddr`.
    pub(super) fn fetch_parcel(
        &mut self,
        va: u64,
        paddr: u64,
        width: PhysicalWidth,
    ) -> Result<u64, MemoryError> {
        if let Some(access) = self.instruction_access.as_ref() {
            let mut port = access
                .lock()
                .map_err(|_| MemoryError::Backend("failed to lock instruction access".into()))?;
            let adapter = self.physical_adapter(&mut *port, None);
            let raw = adapter.read_raw(paddr, width, PhysicalAccessKind::Fetch)?;
            Ok(u64::from_le_bytes(raw))
        } else {
            let offset = va
                .checked_sub(self.base_addr)
                .ok_or(MemoryError::InvalidAddress(va))?;
            let mem = self
                .instruction_mem
                .lock()
                .map_err(|_| MemoryError::Backend("failed to lock instruction memory".into()))?;
            match width {
                PhysicalWidth::Halfword => mem.read_half(offset).map(u64::from),
                PhysicalWidth::Word => mem.read_word(offset).map(u64::from),
                _ => unreachable!("instruction fetch is a halfword or word parcel"),
            }
        }
    }

    /// One complete fetch attempt: the parcels this instruction occupies.
    ///
    /// Contract D4. Under `rv64ima` this is the single aligned 4-byte
    /// transaction. Under `rv64imac` it is the 16-bit parcel at `pc`, plus a
    /// second parcel at `pc + 2` only when the first's low two bits are
    /// `0b11`. Each parcel is translated separately, so a straddling
    /// instruction's second parcel can fault on another page while the
    /// first already arrived.
    ///
    /// On success the returned bits are what the Hart decodes — the
    /// original parcel for a compressed instruction — and the length is 2
    /// or 4. A parcel failure is surfaced as the step's fetch fault with
    /// `tval` set to that parcel's virtual address; the first parcel's
    /// fault is reached before the second fetch is ever issued, so
    /// first-parcel priority is structural.
    pub(super) fn fetch_parcels(&mut self, pc_before: u64) -> Result<(u32, u8), StepOutcome> {
        let width = if self.isa.allows_compressed() {
            PhysicalWidth::Halfword
        } else {
            PhysicalWidth::Word
        };
        let first = self.translate_address(
            pc_before,
            width.bytes(),
            translation::AccessKind::Fetch,
            pc_before,
            None,
        )?;
        let first_bits = match self.fetch_parcel(pc_before, first, width) {
            Ok(bits) => bits,
            Err(error) => return Err(self.fetch_fault(pc_before, pc_before, error)),
        };
        if !self.isa.allows_compressed() || first_bits & 0b11 != 0b11 {
            // rv64ima: the fetched word is the instruction (D4, unchanged).
            // rv64imac: a compressed instruction occupies only its first
            // parcel.
            return Ok((first_bits as u32, width.bytes() as u8));
        }
        let second_va = pc_before.wrapping_add(2);
        let second = self.translate_address(
            second_va,
            2,
            translation::AccessKind::Fetch,
            pc_before,
            None,
        )?;
        let second_bits = match self.fetch_parcel(second_va, second, PhysicalWidth::Halfword) {
            Ok(bits) => bits,
            // A second-parcel fault reports `tval` as that parcel's
            // virtual address while `xepc` is the instruction's pc (D4).
            Err(error) => return Err(self.fetch_fault(pc_before, second_va, error)),
        };
        Ok(((second_bits << 16 | first_bits) as u32, 4))
    }

    /// Classify a raw fetch transaction failure. Rejection, misalignment and
    /// out-of-bounds are an instruction access fault at `tval_va`; backend
    /// and protocol completions are simulator failures and `Unknown` latches
    /// the sticky quarantine — never a guest trap.
    pub(super) fn fetch_fault(
        &mut self,
        pc_before: u64,
        tval_va: u64,
        error: MemoryError,
    ) -> StepOutcome {
        match error {
            MemoryError::InvalidAddress(_)
            | MemoryError::Misaligned(_, _)
            | MemoryError::OutOfBounds => self.enter_trap(
                Trap::Exception(ExceptionCause::InstructionAccessFault),
                pc_before,
                tval_va,
                None,
            ),
            MemoryError::Backend(message) | MemoryError::Protocol(message) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, message)
            }
            MemoryError::Unknown(message) => self.unresolved_physical_failure(pc_before, message),
        }
    }

    /// The `mtval` an illegal fetch reports for `instruction` (archived Zca
    /// contract D2; F/D contract D8).
    ///
    /// A fetched word whose low two bits are not `0b11` does not encode a
    /// 32-bit instruction: its low half is a 16-bit encoding. Pinned Spike
    /// reads the first parcel before it knows the length and reports that
    /// parcel zero-extended, and the D8 Zcd controls require the same value
    /// under `rv64imafd`. `rv64imac` fetches parcels directly, so this value
    /// is already the parcel there. The `rv64ima` profile keeps its
    /// pre-milestone full-word value (contract §1: unchanged, bit for bit).
    pub(super) fn illegal_word_tval(&self, instruction: u32) -> u64 {
        if self.isa.has_fp() && instruction & 0b11 != 0b11 {
            u64::from(instruction & 0xffff)
        } else {
            u64::from(instruction)
        }
    }

    pub(super) fn decode_instruction_or_extension(
        &mut self,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> Result<DecodedInstruction, StepOutcome> {
        if instruction_length == 2 {
            // Contract D8: only the profile that also implements Zcd expands
            // the four FP-compressed parcels. Every other compressed profile
            // keeps them FP-illegal, so they trap with the parcel in `tval`.
            let compressed = if self.isa.has_zcd() {
                crate::isa::rv64c::CompressedDecoder::with_profile(
                    crate::isa::rv64c::ZcaProfile::Zcd,
                )
            } else {
                crate::isa::rv64c::CompressedDecoder::new()
            };
            return match compressed.decode_16bit(instruction as u16) {
                Ok(decoded) => Ok(decoded),
                Err(_) => {
                    if let Some(matched) = self
                        .extensions
                        .as_ref()
                        .and_then(|reg| reg.lookup_instruction(instruction, 2))
                    {
                        return Err(self.execute_extension_instruction(
                            matched,
                            pc_before,
                            instruction,
                            2,
                        ));
                    }
                    Err(self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    ))
                }
            };
        }

        match self
            .decoder
            .decode_with_rva23(instruction, self.isa.has_rva23_scalar())
        {
            Ok(decoded) => Ok(decoded),
            Err(error) => Err(match error {
                DecodeError::InvalidInstruction(_) | DecodeError::ReservedInstruction => {
                    if let Some(matched) = self
                        .extensions
                        .as_ref()
                        .and_then(|reg| reg.lookup_instruction(instruction, 4))
                    {
                        return Err(self.execute_extension_instruction(
                            matched,
                            pc_before,
                            instruction,
                            4,
                        ));
                    }
                    self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        self.illegal_word_tval(instruction),
                        Some(instruction),
                    )
                }
                DecodeError::UnimplementedInstruction => self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::UnsupportedLegalInstruction,
                    "decoded legal instruction is not implemented",
                ),
            }),
        }
    }

    /// Data translation (D2, D3, D6, D9). The Sv39 walk runs on the data
    /// port for every load, store, and AMO effective address before the
    /// executor issues its own access, returning `(translation_delta, translated_pa)`.
    pub(super) fn translate_data_access(
        &mut self,
        decoded: &DecodedInstruction,
        data_access: Option<(bool, u64, u64)>,
        pc_before: u64,
        instruction: u32,
    ) -> Result<(Option<u64>, Option<u64>), StepOutcome> {
        let Some((is_store, address, width)) = data_access else {
            return Ok((None, None));
        };
        let kind = if is_store {
            translation::AccessKind::Store
        } else {
            translation::AccessKind::Load
        };
        let is_rmw_amo = decoded.opcode == Opcode::Amo
            && !Self::is_load_reserved(decoded)
            && ((decoded.raw >> 27) & 0x1f) != 0b00011;
        let check_mode = if is_rmw_amo {
            translation::PhysicalCheckMode::ReadAndWrite
        } else {
            translation::PhysicalCheckMode::Standard
        };
        let paddr = self.translate_address_with_mode(
            address,
            width as usize,
            kind,
            check_mode,
            pc_before,
            Some(instruction),
        )?;
        Ok((Some(paddr.wrapping_sub(address)), Some(paddr)))
    }

    /// True when `decoded` cannot mutate `CoreState` before returning an error,
    /// allowing unobserved non-debug execution directly on `self.state`.
    pub(super) fn can_execute_in_place(decoded: &DecodedInstruction) -> bool {
        matches!(
            decoded.opcode,
            Opcode::Lui
                | Opcode::Auipc
                | Opcode::Jal
                | Opcode::Jalr
                | Opcode::Branch
                | Opcode::Load
                | Opcode::Store
                | Opcode::OpImm
                | Opcode::Op
                | Opcode::OpImm32
                | Opcode::Op32
                | Opcode::MiscMem
        )
    }

    pub(super) fn execute_with_optional_journal(
        executor: &mut Executor,
        config: &DispatchMemoryConfig<'_>,
        decoded: &DecodedInstruction,
        target_state: &mut CoreState,
        view: &mut dyn MemoryInterface,
        translation_delta: u64,
    ) -> Result<(Option<crate::csr::CsrAccess>, Option<u8>), DispatchExecError> {
        let result = if config.memory_journal.is_some() {
            let mut memory = ObservedMemory::new(
                view,
                config.memory_journal,
                config.base_addr,
                translation_delta,
            );
            executor.execute_transition(decoded, target_state, &mut memory)
        } else {
            executor.execute_transition(decoded, target_state, view)
        };
        result.map_err(DispatchExecError::Execute)
    }

    pub(super) fn dispatch_execute_with_memory(
        executor: &mut Executor,
        config: &DispatchMemoryConfig<'_>,
        target_state: &mut CoreState,
        decoded: &DecodedInstruction,
    ) -> Result<ExecutedTransition, DispatchExecError> {
        if let (Opcode::Amo, Some(access)) = (decoded.opcode, config.data_access_port) {
            // The standard A8 route (dev-plan §7.1/§7.2): one admitted AMO/
            // LR/SC issues exactly one atomic envelope through the same
            // validated data port the ordinary accesses use. The port mutex
            // is the outer lock for the complete Hart step, so the backend's
            // conditional section is covered by exactly one lock domain and
            // no Hart state is touched inside it.
            let mut port = access.lock().map_err(|_| {
                DispatchExecError::HostBackend("failed to lock physical data access")
            })?;
            let mut atomic_view = Self::build_physical_atomic_adapter(
                &mut *port,
                config.base_addr,
                config.physical_storage_alignment,
                config.translation_delta,
                config.memory_journal,
            );
            let committed =
                crate::isa::rv64a::execute_amo_port(decoded, target_state, &mut atomic_view)
                    .map_err(DispatchExecError::Execute)?;
            return Ok(ExecutedTransition {
                csr_access: None,
                destination: decoded.rd,
                committed_port_store: committed,
            });
        }

        if !Self::uses_non_atomic_access(decoded) && decoded.opcode != Opcode::Amo {
            let mut no_mem = NoMemory;
            let (csr_access, destination) = executor
                .execute_transition(decoded, target_state, &mut no_mem)
                .map_err(DispatchExecError::Execute)?;
            return Ok(ExecutedTransition {
                csr_access,
                destination,
                committed_port_store: false,
            });
        }

        if let (true, Some(access)) = (
            Self::uses_non_atomic_access(decoded),
            config.data_access_port,
        ) {
            let mut port = access.lock().map_err(|_| {
                DispatchExecError::HostBackend("failed to lock physical data access")
            })?;
            let mut physical_view = Self::build_physical_adapter(
                &mut *port,
                config.base_addr,
                config.physical_storage_alignment,
                config.translation_delta,
            );
            let (csr_access, destination) = Self::execute_with_optional_journal(
                executor,
                config,
                decoded,
                target_state,
                &mut physical_view,
                config.translation_delta.unwrap_or(0),
            )?;
            return Ok(ExecutedTransition {
                csr_access,
                destination,
                committed_port_store: matches!(config.data_access, Some((true, _, _))),
            });
        }

        // Legacy typed view for cores created without physical ports, or legacy
        // AMO when no physical data port is attached. Hold the outer
        // data-memory lock for the complete Executor/helper call.
        let mut mem = config
            .data_mem
            .lock()
            .map_err(|_| DispatchExecError::HostBackend("failed to lock data memory"))?;
        let mut legacy_view = LegacyTypedMemoryAdapter::new(&mut *mem, config.base_addr);
        let (csr_access, destination) = Self::execute_with_optional_journal(
            executor,
            config,
            decoded,
            target_state,
            &mut legacy_view,
            0,
        )?;
        Ok(ExecutedTransition {
            csr_access,
            destination,
            committed_port_store: false,
        })
    }

    pub(super) fn settle_execute_error(
        &mut self,
        error: DispatchExecError,
        instruction: &DecodedInstruction,
        pc_before: u64,
        raw: u32,
    ) -> StepOutcome {
        match error {
            DispatchExecError::Execute(err) => {
                self.classify_execute_error(err, instruction, pc_before, raw)
            }
            DispatchExecError::HostBackend(msg) => {
                self.simulator_failure(pc_before, SimulatorFailureKind::HostBackend, msg)
            }
        }
    }

    pub(super) fn finalize_single_step_retirement(
        &mut self,
        mut plan: SingleStepRetirePlan,
    ) -> StepOutcome {
        let privilege = self.state.privilege;
        let virtualized = self.state.virtualized;
        let debugging = self.debug_word.is_some();

        let (next_pc, next_privilege, minstret, invalidate_fast_from_csr) = {
            let target_state = plan.staged.as_mut().unwrap_or(&mut self.state);
            target_state.instruction_length = plan.instruction_length;
            // Executor-owned taken branches/jumps/returns leave PC in place;
            // ordinary instructions receive their `pc + length` fall-through
            // (contract D5).
            if !target_state.branch_taken {
                target_state.pc = target_state
                    .pc
                    .wrapping_add(u64::from(plan.instruction_length));
            }
            target_state.regs[0] = 0;

            let minstret = if plan.explicit_minstret_write || debugging {
                target_state.csr.minstret_value()
            } else {
                target_state
                    .csr
                    .increment_minstret_with_inhibit(plan.pre_mcountinhibit)
            };
            if !plan.explicit_mcycle_write && !debugging {
                target_state
                    .csr
                    .increment_mcycle_with_inhibit(plan.pre_mcountinhibit);
            }
            if !debugging
                && plan.instruction_length == 4
                && (plan.instruction & 0x0000_707F) == 0x0000_000F
                && plan.instruction != 0x8330_000F
                && !(self.isa.has_rva23_scalar() && plan.instruction == 0x0100_000F)
            {
                target_state.csr.record_hpm_event_in_mode(
                    crate::csr::mhpmevent::EVENT_FENCE,
                    privilege,
                    virtualized,
                );
            }
            let invalidate_fast_from_csr = target_state.csr.take_fast_cache_invalidation();
            (
                target_state.pc,
                target_state.privilege,
                minstret,
                invalidate_fast_from_csr,
            )
        };

        self.gpr_destinations = plan.gpr_destinations & !1u32;

        if let Some(staged) = plan.staged {
            if self.state.reservation.is_some() && (plan.is_lr || staged.reservation.is_none()) {
                if let Some(discarded) = self.state.reservation.take() {
                    self.release_ram_reservation(&discarded);
                }
            }
            self.state = staged;
        }

        if invalidate_fast_from_csr || plan.invalidate_fast_cache {
            self.invalidate_fast_cache();
        }

        match plan.tlb_invalidation {
            SingleStepTlbInvalidation::None => {}
            SingleStepTlbInvalidation::All => self.invalidate_tlb(),
            SingleStepTlbInvalidation::Fence => {
                let raw = plan.instruction;
                let rs1 = ((raw >> 15) & 0x1F) as usize;
                let rs2 = ((raw >> 20) & 0x1F) as usize;
                let is_sfence_or_sinval =
                    Self::is_sfence_vma(raw) || (self.svinval && Self::is_sinval_vma(raw));
                let is_hfence_vvma = self.state.csr.hypervisor()
                    && (Self::is_hfence_vvma(raw) || (self.svinval && Self::is_hinval_vvma(raw)));
                let is_hfence_gvma = self.state.csr.hypervisor()
                    && (Self::is_hfence_gvma(raw) || (self.svinval && Self::is_hinval_gvma(raw)));
                if is_sfence_or_sinval {
                    let vaddr = self.state.regs[rs1];
                    let asid =
                        (self.state.regs[rs2] & crate::csr::SATP_ASID_IMPLEMENTED_MASK) as u16;
                    if self.state.csr.hypervisor() && self.state.virtualized {
                        let vmid = self.state.csr.hgatp_vmid();
                        match (rs1 != 0, rs2 != 0) {
                            (false, false) => self.invalidate_tlb_vmid(vmid),
                            (false, true) => self.invalidate_tlb_vmid_asid(vmid, asid),
                            (true, false) => self.invalidate_tlb_vmid_va(vmid, vaddr),
                            (true, true) => self.invalidate_tlb_vmid_va_asid(vmid, vaddr, asid),
                        }
                    } else {
                        match (rs1 != 0, rs2 != 0) {
                            (false, false) => self.invalidate_tlb_host(),
                            (false, true) => self.invalidate_tlb_asid(asid),
                            (true, false) => self.invalidate_tlb_va(vaddr),
                            (true, true) => self.invalidate_tlb_va_asid(vaddr, asid),
                        }
                    }
                } else if is_hfence_vvma {
                    let vaddr = self.state.regs[rs1];
                    let asid =
                        (self.state.regs[rs2] & crate::csr::SATP_ASID_IMPLEMENTED_MASK) as u16;
                    let vmid = self.state.csr.hgatp_vmid();
                    match (rs1 != 0, rs2 != 0) {
                        (false, false) => self.invalidate_tlb_vmid(vmid),
                        (false, true) => self.invalidate_tlb_vmid_asid(vmid, asid),
                        (true, false) => self.invalidate_tlb_vmid_va(vmid, vaddr),
                        (true, true) => self.invalidate_tlb_vmid_va_asid(vmid, vaddr, asid),
                    }
                } else if is_hfence_gvma {
                    let gpa = self.state.regs[rs1].wrapping_shl(2);
                    let vmid = (self.state.regs[rs2] & (crate::csr::HGATP_VMID_MASK >> 44)) as u16;
                    match (rs1 != 0, rs2 != 0) {
                        (false, false) => self.invalidate_tlb_all_virtualized(),
                        (false, true) => self.invalidate_tlb_vmid(vmid),
                        (true, false) => self.invalidate_tlb_gpa(gpa),
                        (true, true) => self.invalidate_tlb_gpa_vmid(gpa, vmid),
                    }
                }
            }
        }

        self.emit_verbose_step_log(plan.pc_before, next_pc, plan.instruction);

        if plan.allow_wfi_wait && plan.instruction == 0x1050_0073 && !debugging {
            let wake = self.any_top_pending();
            self.wfi_wait = !wake;
        }

        StepOutcome::InstructionRetired(InstructionRetired {
            pc: plan.pc_before,
            next_pc,
            instruction: plan.instruction,
            instruction_length: plan.instruction_length,
            privilege,
            next_privilege,
            minstret,
            explicit_minstret_write: plan.explicit_minstret_write,
        })
    }

    pub(super) fn emit_verbose_step_log(&self, pc_before: u64, next_pc: u64, instruction: u32) {
        if !self.verbose {
            return;
        }
        eprintln!(
            "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
            pc_before, next_pc, self.state.branch_taken, instruction
        );
        eprintln!(
            "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
            self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
        );
        #[cfg(test)]
        VERBOSE_STEP_LOG_CAPTURE.with(|capture| {
            if let Some(lines) = capture.borrow_mut().as_mut() {
                lines.push(format!(
                    "[STEP] PC: {:#010x} -> {:#010x}, branch_taken={}, instr={:#010x}",
                    pc_before, next_pc, self.state.branch_taken, instruction
                ));
                lines.push(format!(
                    "[REGS] a0(x10)={:#x}, t0(x5)={:#x}, t1(x6)={:#x}, t2(x7)={:#x}",
                    self.state.regs[10], self.state.regs[5], self.state.regs[6], self.state.regs[7]
                ));
            }
        });
    }

    pub(super) fn commit_retire(
        &mut self,
        ctx: RetireContext<'_>,
        transition: ExecutedTransition,
        staged: Option<CoreState>,
    ) -> StepOutcome {
        self.finish_hart_store_tlb_tracking(
            ctx.pre_store_gen,
            ctx.translated_data_pa,
            ctx.data_access,
            transition.committed_port_store,
        );

        if ctx.decoded.opcode == Opcode::Amo && self.data_access.is_none() {
            if let Some(journal) = &self.memory_journal {
                observation::typed_atomic(ctx.decoded, &self.state, journal);
            }
        }

        let explicit_minstret_write = transition
            .csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MINSTRET && access.wrote);
        let explicit_mcycle_write = transition
            .csr_access
            .as_ref()
            .is_some_and(|access| access.addr == machine::MCYCLE && access.wrote);
        let is_fence_i = ctx.decoded.opcode == Opcode::MiscMem
            && ctx.decoded.funct3 == Some(crate::decode::Funct3::Sll);
        let is_sinval_or_hinval = self.svinval
            && (Self::is_sinval_vma(ctx.instruction)
                || (self.state.csr.hypervisor()
                    && (Self::is_hinval_vvma(ctx.instruction)
                        || Self::is_hinval_gvma(ctx.instruction))));

        self.finalize_single_step_retirement(SingleStepRetirePlan {
            pc_before: ctx.pc_before,
            instruction: ctx.instruction,
            instruction_length: ctx.instruction_length,
            gpr_destinations: Self::gpr_destination_mask(transition.destination),
            explicit_minstret_write,
            explicit_mcycle_write,
            pre_mcountinhibit: ctx.pre_mcountinhibit,
            invalidate_fast_cache: is_fence_i || is_sinval_or_hinval,
            tlb_invalidation: SingleStepTlbInvalidation::Fence,
            is_lr: Self::is_load_reserved(ctx.decoded),
            allow_wfi_wait: true,
            staged,
        })
    }

    #[inline]
    pub(super) fn gpr_destination_mask(destination: Option<u8>) -> u32 {
        destination.filter(|&d| d != 0).map_or(0, |d| 1u32 << d)
    }

    pub(super) fn execute_instruction(&mut self) -> StepOutcome {
        let pc_before = self.state.pc;
        let pre_mcountinhibit = self.state.csr.mcountinhibit();
        self.state.branch_taken = false;
        self.current_instruction_length = 4;

        // The misaligned fetch check uses bit 0 under IALIGN=16 and bits
        // 1:0 under IALIGN=32 (contract D5), before any fetch transaction.
        if self.debug_word.is_none() && pc_before & (self.isa.ialign_bytes() - 1) != 0 {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::InstructionAddressMisaligned),
                pc_before,
                pc_before,
                None,
            );
        }

        // Instruction fetch. Under `rv64imac` the Hart fetches per 16-bit
        // parcel (contract D4, ADR-0002 2026-11-03); under `rv64ima` the
        // one aligned 4-byte transaction is unchanged. A fault in either
        // parcel retires nothing and leaves no partial effect.
        let (instruction, instruction_length) = if let Some(word) = self.debug_word {
            // Contract D8: under IALIGN=16 a program-buffer grant is the
            // 16-bit parcel the DM sliced from the buffer stream whenever
            // its low two bits are not `0b11`; otherwise it is a whole
            // word. IALIGN=32 grants stay whole words.
            if self.isa.allows_compressed() && word & 0b11 != 0b11 {
                (word & 0xffff, 2u8)
            } else {
                (word, 4u8)
            }
        } else {
            match self.fetch_parcels(pc_before) {
                Ok(fetched) => {
                    // The fetch has completed and the instruction has not
                    // retired. `haltreq` is not sampled again until the
                    // next Hart boundary.
                    #[cfg(test)]
                    if self.inject_haltreq_after_fetch {
                        self.debug.haltreq = true;
                    }
                    fetched
                }
                Err(outcome) => return outcome,
            }
        };
        self.current_instruction_length = instruction_length;

        let decoded = match self.decode_instruction_or_extension(
            pc_before,
            instruction,
            instruction_length,
        ) {
            Ok(decoded) => decoded,
            Err(outcome) => return outcome,
        };

        if self.is_illegal_encoding(&decoded) {
            // If the raw bits are NOT an enabled base-profile instruction (e.g., an unclaimed
            // sub-encoding inside a shared standard major opcode like OP or LOAD-FP), consult
            // the registered extension decode overlay (ADR-0005 §2.2.1). Enabled base FP
            // instructions trapping solely because `mstatus.FS == Off` remain base-owned.
            if !self.is_base_profile_fp_encoding(&decoded) {
                if let Some(matched) = self
                    .extensions
                    .as_ref()
                    .and_then(|reg| reg.lookup_instruction(instruction, instruction_length))
                {
                    return self.execute_extension_instruction(
                        matched,
                        pc_before,
                        instruction,
                        instruction_length,
                    );
                }
            }
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        if self
            .debug_word
            .is_some_and(|_| Self::debug_forbidden(&decoded))
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                self.illegal_word_tval(instruction),
                Some(instruction),
            );
        }

        // Architectural alignment is a Hart check on the virtual effective
        // address.  It runs before translation and before the memory adapter
        // is called (D6), so a misaligned load/store/AMO produces no physical
        // transaction, no walk, and no leaked destination or store side
        // effect.  Under `Rva23Scalar` (`Zicclsm`), ordinary scalar integer
        // and FP loads/stores decompose across regular RAM (never atomics or
        // MMIO); all other profiles keep the architectural misaligned trap.
        let data_access = Self::data_access(&decoded, &self.state);
        if let Some((is_store, address, width)) = data_access {
            if address % width != 0 {
                let allow_misaligned = self.isa.has_rva23_scalar()
                    && matches!(
                        decoded.opcode,
                        Opcode::Load | Opcode::Store | Opcode::LoadFp | Opcode::StoreFp
                    );
                if allow_misaligned {
                    return self.execute_misaligned_scalar(
                        &decoded,
                        is_store,
                        address,
                        width as usize,
                        pc_before,
                        instruction,
                        instruction_length,
                    );
                }
                return self.enter_trap(
                    Trap::Exception(if is_store {
                        ExceptionCause::StoreAddressMisaligned
                    } else {
                        ExceptionCause::LoadAddressMisaligned
                    }),
                    pc_before,
                    address,
                    Some(instruction),
                );
            }
        }

        let (translation_delta, translated_data_pa) =
            match self.translate_data_access(&decoded, data_access, pc_before, instruction) {
                Ok(translated) => translated,
                Err(outcome) => return outcome,
            };

        // Taken control-flow targets are checked before the executor can
        // write a link register or mutate PC. JALR clears only bit 0; the
        // profile's IALIGN mask decides which remaining bits must be zero
        // (contract D5).
        if let Some(target) = Self::control_target(&decoded, &self.state) {
            if target & (self.isa.ialign_bytes() - 1) != 0 {
                return self.enter_trap(
                    Trap::Exception(ExceptionCause::InstructionAddressMisaligned),
                    pc_before,
                    target,
                    Some(instruction),
                );
            }
        }

        if decoded.opcode == Opcode::System {
            let funct3 = ((decoded.raw >> 12) & 0b111) as u8;
            if funct3 == 0b100 && self.state.csr.hypervisor() {
                return self.execute_hypervisor_mem(pc_before, instruction, instruction_length);
            }
            if matches!(funct3, 0b001..=0b011 | 0b101..=0b111) {
                if let Some(imm) = decoded.imm {
                    let csr_addr = (imm & 0xFFF) as u16;
                    if !(self.state.csr.has_fp() && crate::csr::is_fp_csr(csr_addr))
                        && self
                            .extensions
                            .as_ref()
                            .and_then(|reg| reg.lookup_csr_owner(csr_addr))
                            .is_some()
                    {
                        return self.execute_extension_csr_instruction(
                            &decoded,
                            pc_before,
                            instruction,
                            instruction_length,
                        );
                    }
                }
            }
        }

        // Execute in-place when observation is off and the opcode cannot
        // mutate `CoreState` before failing; otherwise clone into `staged` so
        // traps discard partial state. The memory backend is never cloned:
        // successful MMIO is a committed physical transaction, while faulting
        // data operations return before any architectural effect.
        let in_place_safe = !self.observation_demand
            && self.debug_word.is_none()
            && Self::can_execute_in_place(&decoded);
        let pre_store_gen = self.begin_hart_store_tlb_tracking(data_access);
        let prev_len = self.state.instruction_length;
        let mut staged = if in_place_safe {
            self.state.instruction_length = instruction_length;
            None
        } else {
            let mut s = self.state.clone();
            s.instruction_length = instruction_length;
            if self.observation_demand {
                s.csr.begin_observation(true);
                s.csr.begin_fp_csr_observation(true);
                s.fpr.begin_observation(true);
            }
            Some(s)
        };

        let result = {
            let target_state = staged.as_mut().unwrap_or(&mut self.state);
            let dispatch_cfg = DispatchMemoryConfig {
                data_access_port: self.data_access.as_ref(),
                data_mem: &self.data_mem,
                base_addr: self.base_addr,
                physical_storage_alignment: self.physical_storage_alignment,
                memory_journal: self.memory_journal.as_ref(),
                data_access,
                translation_delta,
            };
            Self::dispatch_execute_with_memory(
                &mut self.executor,
                &dispatch_cfg,
                target_state,
                &decoded,
            )
        };

        let transition = match result {
            Ok(transition) => transition,
            Err(error) => {
                if staged.is_none() {
                    self.state.instruction_length = prev_len;
                }
                return self.settle_execute_error(error, &decoded, pc_before, instruction);
            }
        };

        let retire_ctx = RetireContext {
            decoded: &decoded,
            pc_before,
            instruction,
            instruction_length,
            pre_store_gen,
            translated_data_pa,
            data_access,
            pre_mcountinhibit,
        };
        self.commit_retire(retire_ctx, transition, staged)
    }

    pub(super) fn execute_extension_csr_instruction(
        &mut self,
        decoded: &DecodedInstruction,
        pc_before: u64,
        instruction: u32,
        instruction_length: u8,
    ) -> StepOutcome {
        let Some(imm) = decoded.imm else {
            return self.simulator_failure(
                pc_before,
                SimulatorFailureKind::Invariant,
                "CSR instruction missing immediate",
            );
        };
        let (Some(rs1_raw), Some(rd_raw)) = (decoded.rs1, decoded.rd) else {
            return self.simulator_failure(
                pc_before,
                SimulatorFailureKind::Invariant,
                "CSR instruction missing rs1 or rd",
            );
        };
        let funct3 = ((decoded.raw >> 12) & 0b111) as u8;
        let csr_addr = (imm & 0xFFF) as u16;
        let rs1 = rs1_raw as usize;
        let rd = rd_raw as usize;
        let source = if funct3 >= 0b101 {
            rs1 as u64
        } else {
            self.state.regs[rs1]
        };
        let (perform_read, perform_write) = match funct3 {
            0b001 | 0b101 => (rd != 0, true),
            0b010 | 0b110 | 0b011 | 0b111 => (true, rs1 != 0),
            _ => {
                return self.simulator_failure(
                    pc_before,
                    SimulatorFailureKind::Invariant,
                    "non-CSR funct3 routed to extension CSR handler",
                );
            }
        };

        let Some(registry) = self.extensions.as_ref().cloned() else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        };
        let Some(owner) = registry.lookup_csr_owner(csr_addr) else {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        };
        let owner_desc = registry.extensions()[owner].descriptor();
        let is_custom = self.debug_word.is_none()
            && matches!(owner_desc.class, crate::ext::ExtensionClass::Custom);
        if let Err(err) = Self::check_ext_csr_access(
            &self.state.csr,
            self.state.privilege,
            self.state.virtualized,
            csr_addr,
            perform_write,
            is_custom,
        ) {
            let cause = match err {
                crate::csr::CsrError::VirtualInstruction(_) => ExceptionCause::VirtualInstruction,
                _ => ExceptionCause::IllegalInstruction,
            };
            return self.enter_trap(
                Trap::Exception(cause),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }
        if perform_write
            && crate::csr::CsrPermission::from_address(csr_addr)
                == crate::csr::CsrPermission::ReadOnly
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }
        if (self.debug_word.is_some() && !owner_desc.program_buffer_eligible)
            || (owner_desc.tracks_vs() && !self.state.csr.vector_state_enabled())
        {
            return self.enter_trap(
                Trap::Exception(ExceptionCause::IllegalInstruction),
                pc_before,
                u64::from(instruction),
                Some(instruction),
            );
        }

        let ctx = self.csr_access_context(false);
        if self.observation_demand {
            self.observed_before_ext = Some((owner, self.ext_states[owner].clone_box()));
        }
        let (in_place_undo, snap) = self.begin_ext_state_tx(owner);

        let old_val = if perform_read {
            match registry.extensions()[owner].read_csr(
                self.ext_states[owner].as_mut(),
                csr_addr,
                ctx,
            ) {
                Ok(val) => Some(val),
                Err(_) => {
                    self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                    self.observed_before_ext = None;
                    self.observed_ext_vrf = None;
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    );
                }
            }
        } else {
            None
        };

        let mut read_phase_csrs = Vec::new();
        let mut read_phase_vrf = Vec::new();
        if self.observation_demand && perform_read && perform_write {
            if let Some((_, ref before_state)) = self.observed_before_ext {
                self.ext_states[owner].observe_delta(
                    before_state.as_ref(),
                    &mut read_phase_csrs,
                    &mut read_phase_vrf,
                );
                self.observed_before_ext = Some((owner, self.ext_states[owner].clone_box()));
            }
        }

        let outcome = if perform_write {
            let candidate = match funct3 {
                0b001 | 0b101 => source,
                0b010 | 0b110 => old_val.unwrap() | source,
                0b011 | 0b111 => old_val.unwrap() & !source,
                _ => unreachable!(),
            };
            match registry.extensions()[owner].write_csr(
                self.ext_states[owner].as_mut(),
                csr_addr,
                candidate,
                ctx,
            ) {
                Ok(outcome) => Some(outcome),
                Err(_) => {
                    self.finish_ext_state_tx(owner, in_place_undo, snap, false);
                    self.observed_before_ext = None;
                    self.observed_ext_vrf = None;
                    return self.enter_trap(
                        Trap::Exception(ExceptionCause::IllegalInstruction),
                        pc_before,
                        u64::from(instruction),
                        Some(instruction),
                    );
                }
            }
        } else {
            None
        };

        self.finish_ext_state_tx(owner, in_place_undo, snap, true);

        if self.observation_demand {
            self.state.csr.begin_observation(true);
            self.state.csr.begin_fp_csr_observation(true);
            self.state.fpr.begin_observation(true);
        }

        if let Some(old) = old_val {
            if rd != 0 {
                self.state.regs[rd] = old;
            }
        }
        if let Some(outcome) = outcome {
            if self.observation_demand {
                for access in read_phase_csrs {
                    self.state.csr.record_observed_write(access);
                }
                self.state.csr.record_observed_write(crate::csr::CsrAccess {
                    addr: csr_addr,
                    old_value: old_val,
                    new_value: outcome.new_value,
                    wrote: true,
                });
                self.record_observed_ext_csr_deltas_skipping(Some(csr_addr));
                if !read_phase_vrf.is_empty() {
                    let mut combined = read_phase_vrf;
                    if let Some(write_vrf) = self.observed_ext_vrf.take() {
                        combined.extend(write_vrf);
                    }
                    self.observed_ext_vrf = Some(combined);
                }
            }
            if owner_desc.tracks_vs() {
                self.state.csr.mark_vs_dirty();
            }
            self.state.csr.apply_side_effects_for(
                outcome.side_effects,
                owner_desc.tracks_xs(),
                owner_desc.tracks_vs(),
            );
        } else if self.observation_demand {
            self.record_observed_ext_csr_deltas();
        }
        if owner_desc.tracks_xs() {
            self.sync_extension_xs();
        }

        self.finalize_single_step_retirement(SingleStepRetirePlan {
            pc_before,
            instruction,
            instruction_length,
            gpr_destinations: if perform_read {
                Self::gpr_destination_mask(Some(rd as u8))
            } else {
                0
            },
            explicit_minstret_write: false,
            explicit_mcycle_write: false,
            pre_mcountinhibit: self.state.csr.mcountinhibit(),
            invalidate_fast_cache: false,
            tlb_invalidation: SingleStepTlbInvalidation::None,
            is_lr: false,
            allow_wfi_wait: false,
            staged: None,
        })
    }

    /// Compatibility wrapper retained for existing callers.  Trap entry is a
    /// successful Hart transition; only a typed simulator failure is surfaced
    /// through the legacy `anyhow::Result` API.
    pub fn step(&mut self) -> Result<()> {
        match self.step_outcome() {
            StepOutcome::InstructionRetired(_)
            | StepOutcome::InstructionInProgress(_)
            | StepOutcome::TrapEntered(_)
            | StepOutcome::Waiting
            | StepOutcome::DebugHalted { .. } => Ok(()),
            StepOutcome::SimulatorFailure(failure) => {
                Err(anyhow::anyhow!("{:?}: {}", failure.kind, failure.message))
            }
        }
    }

    /// Run until the core budget is exhausted.  This compatibility method
    /// counts completed Hart turns; the public executor applies platform stop
    /// and host-slot policy around [`Self::step_outcome`].
    pub fn run(&mut self, max_cycles: u64) -> Result<u64> {
        let mut cycles = 0;
        while cycles < max_cycles {
            match self.step_outcome() {
                StepOutcome::InstructionRetired(_)
                | StepOutcome::InstructionInProgress(_)
                | StepOutcome::TrapEntered(_) => {
                    cycles += 1;
                }
                StepOutcome::Waiting => return Ok(cycles),
                StepOutcome::DebugHalted { completed_turn, .. } => {
                    if completed_turn {
                        cycles += 1;
                    }
                    return Ok(cycles);
                }
                StepOutcome::SimulatorFailure(failure) => {
                    return Err(anyhow::anyhow!("{:?}: {}", failure.kind, failure.message));
                }
            }
        }
        Ok(cycles)
    }
}
