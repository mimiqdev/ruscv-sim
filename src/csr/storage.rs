//! CSR permission, access record, PMP bank, backing storage, side-effect, and override types.

use super::*;

/// CSR access permission based on address encoding
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsrPermission {
    ReadWrite,
    ReadOnly,
}

impl CsrPermission {
    /// Determine permission from CSR address (bits \[11:10\])
    pub fn from_address(addr: u16) -> Self {
        if (addr >> 10) & 0b11 == 0b11 {
            Self::ReadOnly
        } else {
            Self::ReadWrite
        }
    }
}

/// Result of one CSR access.
///
/// `wrote` records the architectural write classification, not whether the
/// resulting value differs from the old value.  This distinction lets the
/// retirement layer give an explicit `minstret` write precedence even when a
/// CSR operation writes the same value back.
///
/// `old_value` is `None` when the operation performed no architectural read
/// (`CSRRW`/`CSRRWI` with `rd == x0`, ADR-0005 §2.3.3) and `Some(v)` whenever
/// an architectural read occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrAccess {
    /// CSR address accessed.
    pub addr: u16,
    /// Value observed before the operation, or `None` when unread (`CSRRW[I] rd == x0`).
    pub old_value: Option<u64>,
    /// Value observed after the operation (or the read value for a read-only access).
    pub new_value: u64,
    /// Whether this access performed an explicit architectural write.
    pub wrote: bool,
}

impl CsrAccess {
    /// Return whether the operation performed an explicit write.
    pub const fn is_write(self) -> bool {
        self.wrote
    }
}

/// Inline architectural storage for the 16-entry RV64 PMP CSRs (`pmpcfg0`/`pmpcfg2`, `pmpaddr0..15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PmpBank {
    pub(crate) cfg: [u64; 2],
    pub(crate) addr: [u64; 16],
}

impl PmpBank {
    #[inline]
    pub(crate) const fn entry_cfg(&self, index: usize) -> u8 {
        let word = index >> 3;
        let shift = (index & 7) * 8;
        ((self.cfg[word] >> shift) & 0xFF) as u8
    }

    #[inline]
    pub(crate) const fn entry_addr(&self, index: usize) -> u64 {
        self.addr[index]
    }
}

/// Inline storage for backed CSRs in this profile (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CsrStorage {
    pub(super) mhartid: u64,
    pub(super) mstatus: u64,
    pub(super) misa: u64,
    pub(super) medeleg: u64,
    pub(super) mideleg: u64,
    pub(super) mie: u64,
    pub(super) mtvec: u64,
    pub(super) mcounteren: u64,
    pub(super) menvcfg: u64,
    pub(super) mcycle: u64,
    pub(super) minstret: u64,
    pub(super) mscratch: u64,
    pub(super) mepc: u64,
    pub(super) mcause: u64,
    pub(super) mtval: u64,
    pub(super) mip: u64,
    pub(super) stvec: u64,
    pub(super) scounteren: u64,
    pub(super) senvcfg: u64,
    pub(super) sscratch: u64,
    pub(super) sepc: u64,
    pub(super) scause: u64,
    pub(super) stval: u64,
    pub(super) satp: u64,
    pub(super) stimecmp: u64,
    pub(super) mstateen: [u64; 4],
    pub(super) sstateen: [u64; 4],
    pub(super) mcountinhibit: u64,
    pub(super) mhpmcounter: [u64; 29],
    pub(super) mhpmevent: [u64; 29],
    pub(super) mtinst: u64,
    pub(super) mtval2: u64,
    pub(super) hstatus: u64,
    pub(super) hedeleg: u64,
    pub(super) hideleg: u64,
    pub(super) htimedelta: u64,
    pub(super) hcounteren: u64,
    pub(super) henvcfg: u64,
    pub(super) hstateen: [u64; 4],
    pub(super) htval: u64,
    pub(super) hvip: u64,
    pub(super) htinst: u64,
    pub(super) hgatp: u64,
    pub(super) vsstatus: u64,
    pub(super) vstvec: u64,
    pub(super) vsscratch: u64,
    pub(super) vsepc: u64,
    pub(super) vscause: u64,
    pub(super) vstval: u64,
    pub(super) vsatp: u64,
    pub(super) vstimecmp: u64,
    pub(super) pmp: PmpBank,
}

impl CsrStorage {
    pub(super) fn new(hart_id: u64, misa: u64) -> Self {
        Self {
            mhartid: hart_id,
            mstatus: mstatus::RESET,
            misa,
            medeleg: 0,
            mideleg: 0,
            mie: 0,
            mtvec: 0,
            mcounteren: 0,
            menvcfg: 0,
            mcycle: 0,
            minstret: 0,
            mscratch: 0,
            mepc: 0,
            mcause: 0,
            mtval: 0,
            mip: 0,
            stvec: 0,
            scounteren: 0,
            senvcfg: 0,
            sscratch: 0,
            sepc: 0,
            scause: 0,
            stval: 0,
            satp: 0,
            stimecmp: u64::MAX,
            mstateen: [0; 4],
            sstateen: [0; 4],
            mcountinhibit: 0,
            mhpmcounter: [0; 29],
            mhpmevent: [0; 29],
            mtinst: 0,
            mtval2: 0,
            hstatus: hstatus::RESET,
            hedeleg: 0,
            hideleg: 0,
            htimedelta: 0,
            hcounteren: 0,
            henvcfg: 0,
            hstateen: [0; 4],
            htval: 0,
            hvip: 0,
            htinst: 0,
            hgatp: 0,
            vsstatus: mstatus::UXL_2,
            vstvec: 0,
            vsscratch: 0,
            vsepc: 0,
            vscause: 0,
            vstval: 0,
            vsatp: 0,
            vstimecmp: u64::MAX,
            pmp: PmpBank::default(),
        }
    }

    #[inline]
    pub(super) fn get(&self, addr: u16) -> Option<u64> {
        Some(match addr {
            machine::MHARTID => self.mhartid,
            machine::MSTATUS => self.mstatus,
            machine::MISA => self.misa,
            machine::MEDELEG => self.medeleg,
            machine::MIDELEG => self.mideleg,
            machine::MIE => self.mie,
            machine::MTVEC => self.mtvec,
            machine::MCOUNTEREN => self.mcounteren,
            machine::MENVCFG => self.menvcfg,
            machine::MSTATEEN0..=machine::MSTATEEN3 => {
                self.mstateen[(addr - machine::MSTATEEN0) as usize]
            }
            machine::MCOUNTINHIBIT => self.mcountinhibit,
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                self.mhpmevent[(addr - machine::MHPMEVENT3) as usize]
            }
            machine::MCYCLE => self.mcycle,
            machine::MINSTRET => self.minstret,
            machine::MHPMCOUNTER3..=machine::MHPMCOUNTER31 => {
                self.mhpmcounter[(addr - machine::MHPMCOUNTER3) as usize]
            }
            machine::MSCRATCH => self.mscratch,
            machine::MEPC => self.mepc,
            machine::MCAUSE => self.mcause,
            machine::MTVAL => self.mtval,
            machine::MIP => self.mip,
            machine::MTINST => self.mtinst,
            machine::MTVAL2 => self.mtval2,
            hypervisor::HSTATUS => self.hstatus,
            hypervisor::HEDELEG => self.hedeleg,
            hypervisor::HIDELEG => self.hideleg,
            hypervisor::HTIMEDELTA => self.htimedelta,
            hypervisor::HCOUNTEREN => self.hcounteren,
            hypervisor::HENVCFG => self.henvcfg,
            hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3 => {
                self.hstateen[(addr - hypervisor::HSTATEEN0) as usize]
            }
            hypervisor::HTVAL => self.htval,
            hypervisor::HVIP => self.hvip,
            hypervisor::HTINST => self.htinst,
            hypervisor::HGATP => self.hgatp,
            virtualization::VSSTATUS => self.vsstatus,
            virtualization::VSTVEC => self.vstvec,
            virtualization::VSSCRATCH => self.vsscratch,
            virtualization::VSEPC => self.vsepc,
            virtualization::VSCAUSE => self.vscause,
            virtualization::VSTVAL => self.vstval,
            virtualization::VSATP => self.vsatp,
            virtualization::VSTIMECMP => self.vstimecmp,
            supervisor::STVEC => self.stvec,
            supervisor::SCOUNTEREN => self.scounteren,
            supervisor::SENVCFG => self.senvcfg,
            supervisor::SSTATEEN0..=supervisor::SSTATEEN3 => {
                self.sstateen[(addr - supervisor::SSTATEEN0) as usize]
            }
            supervisor::SSCRATCH => self.sscratch,
            supervisor::SEPC => self.sepc,
            supervisor::SCAUSE => self.scause,
            supervisor::STVAL => self.stval,
            supervisor::SATP => self.satp,
            supervisor::STIMECMP => self.stimecmp,
            machine::PMPCFG0 => self.pmp.cfg[0],
            machine::PMPCFG2 => self.pmp.cfg[1],
            machine::PMPADDR0..=machine::PMPADDR15 => {
                self.pmp.addr[(addr - machine::PMPADDR0) as usize]
            }
            _ => return None,
        })
    }

    #[inline]
    pub(super) fn set(&mut self, addr: u16, value: u64) {
        match addr {
            machine::MSTATUS => self.mstatus = value,
            machine::MISA => self.misa = value,
            machine::MEDELEG => self.medeleg = value,
            machine::MIDELEG => self.mideleg = value,
            machine::MIE => self.mie = value,
            machine::MTVEC => self.mtvec = value,
            machine::MCOUNTEREN => self.mcounteren = value,
            machine::MENVCFG => self.menvcfg = value,
            machine::MSTATEEN0..=machine::MSTATEEN3 => {
                self.mstateen[(addr - machine::MSTATEEN0) as usize] = value;
            }
            machine::MCOUNTINHIBIT => self.mcountinhibit = value,
            machine::MHPMEVENT3..=machine::MHPMEVENT31 => {
                self.mhpmevent[(addr - machine::MHPMEVENT3) as usize] = value;
            }
            machine::MCYCLE => self.mcycle = value,
            machine::MINSTRET => self.minstret = value,
            machine::MHPMCOUNTER3..=machine::MHPMCOUNTER31 => {
                self.mhpmcounter[(addr - machine::MHPMCOUNTER3) as usize] = value;
            }
            machine::MSCRATCH => self.mscratch = value,
            machine::MEPC => self.mepc = value,
            machine::MCAUSE => self.mcause = value,
            machine::MTVAL => self.mtval = value,
            machine::MIP => {
                self.mip = value & !VIRTUAL_SUPERVISOR_INTERRUPTS;
                self.hvip = (self.hvip & !VSSI_BIT) | (value & VSSI_BIT);
            }
            machine::MTINST => self.mtinst = value,
            machine::MTVAL2 => self.mtval2 = value,
            hypervisor::HSTATUS => self.hstatus = value,
            hypervisor::HEDELEG => self.hedeleg = value,
            hypervisor::HIDELEG => self.hideleg = value,
            hypervisor::HTIMEDELTA => self.htimedelta = value,
            hypervisor::HCOUNTEREN => self.hcounteren = value,
            hypervisor::HENVCFG => self.henvcfg = value,
            hypervisor::HSTATEEN0..=hypervisor::HSTATEEN3 => {
                self.hstateen[(addr - hypervisor::HSTATEEN0) as usize] = value;
            }
            hypervisor::HTVAL => self.htval = value,
            hypervisor::HVIP => self.hvip = value & VIRTUAL_SUPERVISOR_INTERRUPTS,
            hypervisor::HTINST => self.htinst = value,
            hypervisor::HGATP => self.hgatp = value,
            virtualization::VSSTATUS => self.vsstatus = value,
            virtualization::VSTVEC => self.vstvec = value,
            virtualization::VSSCRATCH => self.vsscratch = value,
            virtualization::VSEPC => self.vsepc = value,
            virtualization::VSCAUSE => self.vscause = value,
            virtualization::VSTVAL => self.vstval = value,
            virtualization::VSATP => self.vsatp = value,
            virtualization::VSTIMECMP => self.vstimecmp = value,
            supervisor::STVEC => self.stvec = value,
            supervisor::SCOUNTEREN => self.scounteren = value,
            supervisor::SENVCFG => self.senvcfg = value,
            supervisor::SSTATEEN0..=supervisor::SSTATEEN3 => {
                self.sstateen[(addr - supervisor::SSTATEEN0) as usize] = value;
            }
            supervisor::SSCRATCH => self.sscratch = value,
            supervisor::SEPC => self.sepc = value,
            supervisor::SCAUSE => self.scause = value,
            supervisor::STVAL => self.stval = value,
            supervisor::SATP => self.satp = value,
            supervisor::STIMECMP => self.stimecmp = value,
            machine::PMPCFG0 => self.pmp.cfg[0] = value,
            machine::PMPCFG2 => self.pmp.cfg[1] = value,
            machine::PMPADDR0..=machine::PMPADDR15 => {
                self.pmp.addr[(addr - machine::PMPADDR0) as usize] = value;
            }
            _ => {}
        }
    }
}

/// Structured side-effect flags returned by a routed CSR bank write or extension instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CsrSideEffects {
    /// Bumps the Hart's translation epoch, invalidating cached software-TLB entries.
    pub translation_epoch_changed: bool,
    /// Invalidates the Hart's fast basic-block cache.
    pub invalidate_fast_cache: bool,
    /// Signals that extension `XS` status may have changed (re-synthesizes `mstatus`/`sstatus` `XS` and `SD`).
    pub xs_status_changed: bool,
    /// Signals that vector architectural state was mutated (marks Hart-owned `mstatus.VS`/`sstatus.VS` `Dirty` and updates `SD`).
    pub vs_status_changed: bool,
}

/// Explicit capability overrides on a standalone [`CsrFile`], preserving override
/// provenance across [`CsrFile::set_isa`] profile switches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct CsrCapabilityOverrides {
    pub(super) max_paging: Option<crate::isa::MaxPagingMode>,
    pub(super) pmp_entries: Option<crate::isa::PmpEntries>,
    pub(super) pointer_masking: Option<bool>,
    pub(super) svinval: Option<bool>,
    pub(super) svnapot: Option<bool>,
    pub(super) svade: Option<bool>,
    pub(super) svadu: Option<bool>,
    pub(super) ssstateen: Option<bool>,
    pub(super) sscofpmf: Option<bool>,
    pub(super) hypervisor: Option<bool>,
}
