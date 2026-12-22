//! Canonical snapshot encoding and classification for `RiscvCore` and `CoreState`.
//!
//! Snapshot types are plain data separate from the live core.  The
//! classification test at the bottom destructures `RiscvCore` and `CoreState`
//! exhaustively without `..` so a new field cannot silently escape review.

use super::{CoreState, PrivilegeMode, RiscvCore};
use crate::csr::CsrFile;
use crate::isa::rv64a::lr_sc::ReservationSet;
use crate::physical::{CommittedWriteSnapshot, PhysicalWidth};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotSection, SnapshotWriter};

/// Schema version for the core section payload.
pub(crate) const CORE_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// One extension's per-Hart state section paired with its stable identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtensionStateSnapshot {
    pub name: String,
    pub version: String,
    pub section: SnapshotSection,
}

/// Complete capture of one Hart core and its installed extension states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoreSnapshotBundle {
    pub core: SnapshotSection,
    pub extensions: Vec<ExtensionStateSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReservationSnapshot {
    paddr: u64,
    width: PhysicalWidth,
    snapshot: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoreStateSnapshot {
    pc: u64,
    regs: [u64; 32],
    privilege: PrivilegeMode,
    virtualized: bool,
    csr_bytes: Vec<u8>,
    fpr: [u64; 32],
    fcsr: u8,
    reservation: Option<ReservationSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CoreSnapshot {
    hart_id: u32,
    state: CoreStateSnapshot,
    wfi_wait: bool,
}

fn encode_privilege(w: &mut SnapshotWriter, privilege: PrivilegeMode) {
    w.write_u8(match privilege {
        PrivilegeMode::User => 0,
        PrivilegeMode::Supervisor => 1,
        PrivilegeMode::Machine => 3,
    });
}

fn decode_privilege(r: &mut SnapshotReader<'_>) -> Result<PrivilegeMode, SnapshotError> {
    match r.read_u8()? {
        0 => Ok(PrivilegeMode::User),
        1 => Ok(PrivilegeMode::Supervisor),
        3 => Ok(PrivilegeMode::Machine),
        raw => Err(SnapshotError::malformed(format!(
            "invalid privilege encoding {raw}"
        ))),
    }
}

fn encode_width(w: &mut SnapshotWriter, width: PhysicalWidth) {
    w.write_u8(match width {
        PhysicalWidth::Byte => 1,
        PhysicalWidth::Halfword => 2,
        PhysicalWidth::Word => 4,
        PhysicalWidth::Doubleword => 8,
    });
}

fn decode_width(r: &mut SnapshotReader<'_>) -> Result<PhysicalWidth, SnapshotError> {
    match r.read_u8()? {
        1 => Ok(PhysicalWidth::Byte),
        2 => Ok(PhysicalWidth::Halfword),
        4 => Ok(PhysicalWidth::Word),
        8 => Ok(PhysicalWidth::Doubleword),
        raw => Err(SnapshotError::malformed(format!(
            "invalid reservation width {raw}"
        ))),
    }
}

fn encode_u64s<const N: usize>(w: &mut SnapshotWriter, values: &[u64; N]) {
    for &value in values {
        w.write_u64(value);
    }
}

fn decode_u64s<const N: usize>(r: &mut SnapshotReader<'_>) -> Result<[u64; N], SnapshotError> {
    let mut out = [0u64; N];
    for slot in &mut out {
        *slot = r.read_u64()?;
    }
    Ok(out)
}

impl CoreSnapshot {
    fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(CORE_SNAPSHOT_SCHEMA_VERSION);
        w.write_u32(self.hart_id);
        let s = &self.state;
        w.write_u64(s.pc);
        encode_u64s(&mut w, &s.regs);
        encode_privilege(&mut w, s.privilege);
        w.write_bool(s.virtualized);
        w.write_len_prefixed(&s.csr_bytes);
        encode_u64s(&mut w, &s.fpr);
        w.write_u8(s.fcsr);
        match &s.reservation {
            Some(reservation) => {
                w.write_u8(1);
                w.write_u64(reservation.paddr);
                encode_width(&mut w, reservation.width);
                match &reservation.snapshot {
                    Some(bytes) => {
                        w.write_u8(1);
                        w.write_len_prefixed(bytes);
                    }
                    None => w.write_u8(0),
                }
            }
            None => w.write_u8(0),
        }
        w.write_bool(self.wfi_wait);
        w.into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != CORE_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CORE_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let hart_id = r.read_u32()?;
        let pc = r.read_u64()?;
        let regs = decode_u64s(&mut r)?;
        if regs[0] != 0 {
            return Err(SnapshotError::malformed("captured x0 is not zero"));
        }
        let privilege = decode_privilege(&mut r)?;
        let virtualized = r.read_bool()?;
        let csr_bytes = r.read_len_prefixed()?.to_vec();
        let fpr = decode_u64s(&mut r)?;
        let fcsr = r.read_u8()?;
        let reservation = match r.read_u8()? {
            0 => None,
            1 => {
                let paddr = r.read_u64()?;
                let width = decode_width(&mut r)?;
                let snapshot = match r.read_u8()? {
                    0 => None,
                    1 => Some(r.read_len_prefixed()?.to_vec()),
                    other => {
                        return Err(SnapshotError::malformed(format!(
                            "invalid reservation snapshot tag {other}"
                        )))
                    }
                };
                Some(ReservationSnapshot {
                    paddr,
                    width,
                    snapshot,
                })
            }
            other => {
                return Err(SnapshotError::malformed(format!(
                    "invalid reservation tag {other}"
                )))
            }
        };
        let wfi_wait = r.read_bool()?;
        r.finish()?;
        Ok(Self {
            hart_id,
            state: CoreStateSnapshot {
                pc,
                regs,
                privilege,
                virtualized,
                csr_bytes,
                fpr,
                fcsr,
                reservation,
            },
            wfi_wait,
        })
    }
}

impl CoreStateSnapshot {
    fn capture(state: &CoreState) -> Result<Self, SnapshotError> {
        // Exhaustive destructuring of every CoreState field without `..`.
        let CoreState {
            pc,
            regs,
            privilege,
            virtualized,
            csr,
            fpr,
            fcsr,
            branch_taken,
            instruction_length,
            reservation,
        } = state;
        if regs[0] != 0 {
            return Err(SnapshotError::malformed(
                "live x0 is non-zero at checkpoint boundary",
            ));
        }
        // `branch_taken` and `instruction_length` are step-transient and are
        // asserted to hold legal between-step values rather than captured.
        let _ = branch_taken;
        if !matches!(instruction_length, 2 | 4) {
            return Err(SnapshotError::malformed(format!(
                "illegal between-step instruction length {instruction_length}"
            )));
        }
        if fpr.observation_active() {
            return Err(SnapshotError::malformed(
                "FPR observation write journal is active at checkpoint boundary",
            ));
        }
        let reservation = match reservation {
            Some(reservation) => {
                let snapshot = reservation
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.as_bytes().to_vec());
                Some(ReservationSnapshot {
                    paddr: reservation.reserved.paddr,
                    width: reservation.reserved.width,
                    snapshot,
                })
            }
            None => None,
        };
        Ok(Self {
            pc: *pc,
            regs: *regs,
            privilege: *privilege,
            virtualized: *virtualized,
            csr_bytes: csr.snapshot_bytes()?,
            fpr: fpr.snapshot_regs(),
            fcsr: fcsr.read() as u8,
            reservation,
        })
    }

    fn restore_into(self, state: &mut CoreState) -> Result<(), SnapshotError> {
        if self.regs[0] != 0 {
            return Err(SnapshotError::malformed("captured x0 is not zero"));
        }
        let CoreState {
            pc,
            regs,
            privilege,
            virtualized,
            csr: _,
            fpr,
            fcsr,
            branch_taken,
            instruction_length,
            reservation,
        } = state;
        // Rule at restore: step-transient fields return to between-step values.
        *branch_taken = false;
        *instruction_length = 4;
        *pc = self.pc;
        *regs = self.regs;
        *privilege = self.privilege;
        *virtualized = self.virtualized;
        fpr.restore_regs(self.fpr);
        fcsr.write(u32::from(self.fcsr));
        let restored_reservation = match self.reservation {
            Some(reservation) => {
                let snapshot = match reservation.snapshot {
                    Some(bytes) => {
                        Some(CommittedWriteSnapshot::from_bytes(&bytes).map_err(|error| {
                            SnapshotError::malformed(format!(
                                "invalid reservation snapshot: {error}"
                            ))
                        })?)
                    }
                    None => None,
                };
                Some(ReservationSet::new(
                    reservation.paddr,
                    reservation.width,
                    snapshot,
                ))
            }
            None => None,
        };
        *reservation = restored_reservation;
        Ok(())
    }
}

fn debug_is_idle(core: &RiscvCore) -> bool {
    let super::debug_mode::HartDebug {
        halted,
        haltreq,
        ebreakvs,
        ebreakvu,
        ebreakm,
        ebreaks,
        ebreaku,
        step,
        cause,
        prv,
        v,
        dpc,
        dscratch0,
        dscratch1,
        compressed,
        hypervisor,
    } = &core.debug;
    !*halted
        && !*haltreq
        && !*ebreakvs
        && !*ebreakvu
        && !*ebreakm
        && !*ebreaks
        && !*ebreaku
        && !*step
        && cause.is_none()
        && *prv == PrivilegeMode::Machine
        && !*v
        && *dpc == 0
        && *dscratch0 == 0
        && *dscratch1 == 0
        && *compressed == core.isa.allows_compressed()
        && *hypervisor == core.hypervisor
}

/// Validates a core section against construction identity before guest RAM is
/// allocated on restore.
pub(crate) fn validate_core_snapshot_bytes(
    schema_version: u32,
    bytes: &[u8],
    expected_hart_id: u32,
) -> Result<(), SnapshotError> {
    if schema_version != CORE_SNAPSHOT_SCHEMA_VERSION {
        return Err(SnapshotError::UnsupportedVersion {
            expected: CORE_SNAPSHOT_SCHEMA_VERSION,
            found: schema_version,
        });
    }
    let snapshot = CoreSnapshot::decode(bytes)?;
    if snapshot.hart_id != expected_hart_id {
        return Err(SnapshotError::malformed(format!(
            "core section hart ID {} does not match expected hart {expected_hart_id}",
            snapshot.hart_id
        )));
    }
    if snapshot.state.regs[0] != 0 {
        return Err(SnapshotError::malformed("captured x0 is not zero"));
    }
    let mut csr = CsrFile::new(u64::from(expected_hart_id));
    csr.restore_snapshot_bytes(&snapshot.state.csr_bytes)?;
    if csr.get_privilege() != snapshot.state.privilege
        || csr.virtualized() != snapshot.state.virtualized
    {
        return Err(SnapshotError::malformed(
            "CSR privilege/virtualization mirrors disagree with captured core state",
        ));
    }
    if let Some(reservation) = &snapshot.state.reservation {
        if let Some(bytes) = &reservation.snapshot {
            CommittedWriteSnapshot::from_bytes(bytes).map_err(|error| {
                SnapshotError::malformed(format!("invalid reservation snapshot: {error}"))
            })?;
        }
    }
    Ok(())
}

impl RiscvCore {
    /// Captures this Hart's optional AIA section (ADR-0008 §8).
    pub(crate) fn snapshot_aia_section(&self) -> Result<Option<SnapshotSection>, SnapshotError> {
        Ok(self
            .state
            .csr
            .snapshot_aia_bytes()?
            .map(|bytes| SnapshotSection::new(crate::csr::AIA_SNAPSHOT_SCHEMA_VERSION, bytes)))
    }

    /// Installs a captured AIA section into this freshly constructed Hart.
    pub(crate) fn restore_aia_section(
        &mut self,
        schema_version: u32,
        bytes: &[u8],
    ) -> Result<(), SnapshotError> {
        self.state
            .csr
            .restore_aia_snapshot_bytes(schema_version, bytes)
    }

    /// Validates an AIA section before guest RAM is allocated on restore.
    pub(crate) fn validate_aia_section_bytes(
        schema_version: u32,
        bytes: &[u8],
        mode: crate::csr::AiaMode,
        geilen: u8,
    ) -> Result<(), SnapshotError> {
        CsrFile::validate_aia_snapshot_bytes(schema_version, bytes, mode, geilen)
    }

    /// Captures this core and each installed extension's per-Hart section.
    pub(crate) fn snapshot_core(&self) -> Result<CoreSnapshotBundle, SnapshotError> {
        // Classification checks for RiscvCore fields outside CoreState.
        if self.unresolved_physical_access.is_some() {
            return Err(SnapshotError::malformed(
                "hart has an unresolved physical access",
            ));
        }
        if self.memory_journal.is_some() || self.gpr_destinations != 0 || self.debug_word.is_some()
        {
            return Err(SnapshotError::malformed(
                "hart has active step-transient state at checkpoint boundary",
            ));
        }
        if self.observation_demand
            || self.observed_before_ext.is_some()
            || self.observed_ext_vrf.is_some()
        {
            return Err(SnapshotError::malformed(
                "hart has active observation buffers at checkpoint boundary",
            ));
        }
        if !matches!(self.current_instruction_length, 2 | 4) {
            return Err(SnapshotError::malformed(
                "invalid step-transient instruction length",
            ));
        }
        if !debug_is_idle(self) {
            return Err(SnapshotError::malformed(
                "hart is in Debug Mode or has pending debug request",
            ));
        }
        let state = CoreStateSnapshot::capture(&self.state)?;
        let snapshot = CoreSnapshot {
            hart_id: self.hart_id,
            state,
            wfi_wait: self.wfi_wait,
        };
        let extension_count = self
            .extensions
            .as_ref()
            .map_or(0, |registry| registry.extensions().len());
        if self.ext_states.len() != extension_count {
            return Err(SnapshotError::malformed(
                "Hart extension state count does not match its registry",
            ));
        }
        let mut extensions = Vec::with_capacity(extension_count);
        for (index, ext_state) in self.ext_states.iter().enumerate() {
            let id = self
                .extensions
                .as_ref()
                .and_then(|registry| registry.extensions().get(index))
                .map(|extension| extension.descriptor().id.clone())
                .ok_or_else(|| {
                    SnapshotError::malformed("extension state has no matching registry entry")
                })?;
            let section = ext_state.snapshot_state().map_err(|error| {
                SnapshotError::malformed(format!(
                    "extension `{id}` state is not checkpointable: {error}"
                ))
            })?;
            extensions.push(ExtensionStateSnapshot {
                name: id.name,
                version: id.version,
                section,
            });
        }
        Ok(CoreSnapshotBundle {
            core: SnapshotSection::new(CORE_SNAPSHOT_SCHEMA_VERSION, snapshot.encode()),
            extensions,
        })
    }

    /// Installs a captured core section and its extension sections into this
    /// freshly constructed core.
    pub(crate) fn restore_core(
        &mut self,
        schema_version: u32,
        bytes: &[u8],
        extensions: &[(String, String, SnapshotSection)],
    ) -> Result<(), SnapshotError> {
        if schema_version != CORE_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: CORE_SNAPSHOT_SCHEMA_VERSION,
                found: schema_version,
            });
        }
        let snapshot = CoreSnapshot::decode(bytes)?;
        if snapshot.hart_id != self.hart_id {
            return Err(SnapshotError::malformed(format!(
                "checkpoint hart ID {} does not match construction identity {}",
                snapshot.hart_id, self.hart_id
            )));
        }
        if !debug_is_idle(self) {
            return Err(SnapshotError::malformed(
                "fresh core is not in idle debug state",
            ));
        }
        let expected_extensions: Vec<(String, String)> = self
            .extensions
            .as_ref()
            .map(|registry| {
                registry
                    .extensions()
                    .iter()
                    .map(|extension| {
                        let id = &extension.descriptor().id;
                        (id.name.clone(), id.version.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        if extensions.len() != expected_extensions.len()
            || extensions.len() != self.ext_states.len()
        {
            return Err(SnapshotError::malformed(format!(
                "extension section count {} does not match installed extension count {}",
                extensions.len(),
                expected_extensions.len()
            )));
        }
        for (index, ((name, version, section), expected)) in extensions
            .iter()
            .zip(expected_extensions.iter())
            .enumerate()
        {
            if name != &expected.0 || version != &expected.1 {
                return Err(SnapshotError::malformed(format!(
                    "extension section {name}@{version} does not match installed extension {}@{}",
                    expected.0, expected.1
                )));
            }
            self.ext_states[index]
                .restore_state(section.schema_version, &section.bytes)
                .map_err(|error| {
                    SnapshotError::malformed(format!(
                        "extension `{name}@{version}` restore failed: {error}"
                    ))
                })?;
        }
        // CSR state must be installed before validating the privilege mirror.
        self.state
            .csr
            .restore_snapshot_bytes(&snapshot.state.csr_bytes)?;
        if self.state.csr.get_privilege() != snapshot.state.privilege
            || self.state.csr.virtualized() != snapshot.state.virtualized
        {
            return Err(SnapshotError::malformed(
                "CSR privilege/virtualization mirrors disagree with captured core state",
            ));
        }
        snapshot.state.restore_into(&mut self.state)?;
        self.wfi_wait = snapshot.wfi_wait;
        // Derived caches are rebuilt cold; step-transient fields return to
        // their between-step defaults.
        self.fast_cache = None;
        self.fast_stats = None;
        self.software_tlb = None;
        self.native_ram_tlb = None;
        self.unresolved_physical_access = None;
        self.observation_demand = false;
        self.memory_journal = None;
        self.gpr_destinations = 0;
        self.observed_before_ext = None;
        self.observed_ext_vrf = None;
        self.debug_word = None;
        self.current_instruction_length = 4;
        self.debug = super::debug_mode::HartDebug {
            compressed: self.isa.allows_compressed(),
            hypervisor: self.hypervisor,
            ..super::debug_mode::HartDebug::default()
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_snapshot_round_trips_state_and_extension_state() {
        use crate::core::RiscvCore;
        use crate::memory::SimpleMemory;
        use std::sync::{Arc, Mutex};

        let mem = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let mut core = RiscvCore::new(mem.clone(), mem);
        core.reset(0x100, 0);
        core.state_mut().pc = 0x200;
        core.state_mut().regs[5] = 0x1234;
        core.state_mut().reservation =
            Some(ReservationSet::new(0x100, PhysicalWidth::Doubleword, None));
        core.state_mut()
            .fpr
            .write(3, crate::fpu::Fpr::from_bits(0x3ff0_0000_0000_0000));
        core.state_mut().fcsr.write(0b1010_0111);
        core.wfi_wait = true;
        let bundle = core.snapshot_core().unwrap();
        assert_eq!(bundle.core.schema_version, 1);
        assert!(bundle.extensions.is_empty());

        let mem2 = Arc::new(Mutex::new(SimpleMemory::new(0x1000)));
        let mut fresh = RiscvCore::new(mem2.clone(), mem2);
        fresh.reset(0x100, 0);
        fresh
            .restore_core(bundle.core.schema_version, &bundle.core.bytes, &[])
            .unwrap();
        assert_eq!(fresh.state().pc, 0x200);
        assert_eq!(fresh.state().regs[5], 0x1234);
        assert_eq!(fresh.state().fpr.read(3).bits(), 0x3ff0_0000_0000_0000);
        assert_eq!(fresh.state().fcsr.read(), 0b1010_0111);
        assert!(fresh.wfi_wait);
        assert_eq!(fresh.state().reservation, core.state().reservation);
        let again = fresh.snapshot_core().unwrap();
        assert_eq!(again, bundle);
    }

    /// Exhaustive classification destructuring.  Adding a field to either
    /// struct without updating this table is a compile error.
    #[test]
    fn core_classification_is_exhaustive() {
        use crate::core::RiscvCore;
        let mem = std::sync::Arc::new(std::sync::Mutex::new(crate::memory::SimpleMemory::new(
            0x1000,
        )));
        let core = RiscvCore::new(mem.clone(), mem);

        let RiscvCore {
            hart_id,
            smp_mode,
            state,
            instruction_mem,
            data_mem,
            decoder,
            executor,
            instruction_access,
            data_access,
            physical_storage_alignment,
            ram_window,
            ram_tohost_window,
            unresolved_physical_access,
            observation_demand,
            memory_journal,
            gpr_destinations,
            trap_handler,
            base_addr,
            verbose,
            wfi_wait,
            debug,
            debug_word,
            #[cfg(test)]
            inject_haltreq_after_fetch,
            isa,
            current_instruction_length,
            fast_cache,
            fast_stats,
            native_ram_tlb,
            native_ram_handle,
            software_tlb,
            physical_permission_checker,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            aia_mode,
            aia_geilen,
            capability_overrides,
            ext_states,
            observed_before_ext,
            observed_ext_vrf,
            extensions,
        } = &core;
        // Construction identity
        let _ = hart_id;
        // Captured
        let _ = (state, wfi_wait, ext_states);
        // Reject
        let _ = unresolved_physical_access;
        // Step-transient
        let _ = (
            memory_journal,
            gpr_destinations,
            current_instruction_length,
            debug_word,
        );
        // Host observation binding (buffers must be absent at a boundary)
        let _ = (observation_demand, observed_before_ext, observed_ext_vrf);
        // Reject unless idle
        let _ = debug;
        // Derived
        let _ = (fast_cache, fast_stats, software_tlb, native_ram_tlb);
        // Construction
        let _ = (
            isa,
            max_paging_mode,
            pmp_entries,
            pointer_masking,
            svinval,
            svnapot,
            svade,
            svadu,
            ssstateen,
            sscofpmf,
            hypervisor,
            aia_mode,
            aia_geilen,
            capability_overrides,
            extensions,
            smp_mode,
            base_addr,
            verbose,
            trap_handler,
            decoder,
            executor,
        );
        // Construction port wiring
        let _ = (
            instruction_mem,
            data_mem,
            instruction_access,
            data_access,
            physical_storage_alignment,
            ram_window,
            ram_tohost_window,
            native_ram_handle,
            physical_permission_checker,
        );
        #[cfg(test)]
        {
            let _ = inject_haltreq_after_fetch;
        }

        let CoreState {
            pc,
            regs,
            privilege,
            virtualized,
            csr,
            fpr,
            fcsr,
            branch_taken,
            instruction_length,
            reservation,
        } = &core.state;
        let _ = (
            pc,
            regs,
            privilege,
            virtualized,
            csr,
            fpr,
            fcsr,
            branch_taken,
            instruction_length,
            reservation,
        );
    }
}
