//! Abstract commands.
//!
//! Debug Spec 1.0 §3.7. Only Access Register (`cmdtype` 0) and Access Memory
//! (`cmdtype` 2) run. The first failing check wins, and an unsupported
//! option is reported before a not-halted hart (§3.7.1.1, §3.7.1.3).

use super::regs::EBREAK;
use super::DebugModule;
use crate::core::{DebugExecOutcome, DebugMemFault, RiscvCore};

const CMDERR_NOT_SUPPORTED: u8 = 2;
const CMDERR_EXCEPTION: u8 = 3;
pub(super) const CMDERR_HALT_RESUME: u8 = 4;
/// Debug Spec 1.0 §3.14: a simulator fault, not an M-mode exception.
const CMDERR_OTHER: u8 = 7;

/// Halfwords in the two buffer words plus the implicit EBREAK stream.
const STREAM_HALFWORDS: u8 = (super::regs::PROGBUF_WORDS as u8) * 2;
/// Cursor value naming the implicit EBREAK after the buffer words.
const IMPLICIT_EBREAK_CURSOR: u8 = STREAM_HALFWORDS;

/// §3.7.1.3 cmderr 3 is an M-mode exception. §3.14 cmderr 7 is other.
fn memory_cmderr(fault: DebugMemFault) -> u8 {
    match fault {
        DebugMemFault::Misaligned | DebugMemFault::AccessFault => CMDERR_EXCEPTION,
        DebugMemFault::Other => CMDERR_OTHER,
    }
}

impl DebugModule {
    pub(super) fn write_command_refs(
        &mut self,
        harts: &mut [&mut RiscvCore],
        parked_mask: u32,
        command: u32,
    ) {
        // §3.14 `command` and `cmderr` 1: a write while busy is an error and
        // does not replace the running command. A nonzero `cmderr` also
        // ignores the write.
        if self.busy_error() || self.cmderr != 0 {
            return;
        }
        self.last_command = Some(command);
        self.run_command_refs(harts, parked_mask, command);
    }

    /// Validate and start one command against `self.hartsel` (ignoring
    /// `hasel`/`hawindow` per Debug Spec 1.0 §3.14).
    pub(super) fn run_command_refs(
        &mut self,
        harts: &mut [&mut RiscvCore],
        parked_mask: u32,
        command: u32,
    ) {
        if unsupported(command) {
            self.cmderr = CMDERR_NOT_SUPPORTED;
            return;
        }
        // §3.14 cmderr 4: nonexistent, unavailable (`ndmreset` or `Parked`), or running.
        if self.ndmreset
            || self.hartsel >= self.num_harts
            || Self::is_parked(parked_mask, self.hartsel)
        {
            self.cmderr = CMDERR_HALT_RESUME;
            return;
        }
        let Some(hart) = harts.get_mut(self.hartsel as usize) else {
            self.cmderr = CMDERR_HALT_RESUME;
            return;
        };
        if !hart.in_debug_mode() {
            self.cmderr = CMDERR_HALT_RESUME;
            return;
        }
        if command >> 24 == 0 {
            self.access_register(hart, command);
        } else {
            self.access_memory(hart, command);
        }
    }

    fn access_register(&mut self, hart: &mut RiscvCore, command: u32) {
        let size64 = ((command >> 20) & 0b111) == 3;
        let transfer = command & (1 << 17) != 0;
        let write = command & (1 << 16) != 0;
        let postexec = command & (1 << 18) != 0;
        let regno = command & 0xffff;
        // §3.7.1.1: transfer 0 skips the read or write and does not check
        // regno. `transfer` completes before `postexec`, and an error in it
        // skips the program buffer.
        if transfer {
            if let Err(code) = self.transfer_reg(hart, regno, write, size64) {
                self.cmderr = code;
                return;
            }
        }
        if postexec {
            self.exec = Some(0);
            self.exec_hart = Some(self.hartsel);
        }
    }

    /// Select the opcode for the next grant without running it.
    ///
    /// Under IALIGN=16 the cursor walks the two buffer words as one
    /// contiguous 8-byte parcel stream followed by the implicit EBREAK
    /// (contract D8): a compressed parcel grant is that halfword, a 32-bit
    /// grant is the word its two stream parcels compose — including one
    /// starting in the high half of `progbuf0`, whose second parcel is the
    /// low half of `progbuf1`. A 32-bit instruction whose second parcel
    /// would extend past `progbuf1` is `cmderr` 3 with no effect. Under
    /// IALIGN=32 the cursor only ever sits on a word boundary, so grants
    /// stay whole words — slot 0, slot 1, then the implicit EBREAK,
    /// exactly as before.
    ///
    /// A hart that left Debug Mode or is held in `ndmreset` aborts the
    /// command with `cmderr` 4. Callers that own a lock on this module
    /// release it before executing the word and pass the result to
    /// [`Self::complete_grant`]: contract §3 keeps no DM lock while the
    /// Hart executes or reaches a physical target.
    pub fn next_word(&mut self, hart: &RiscvCore) -> Option<u32> {
        let cursor = self.exec?;
        if self.ndmreset || !hart.in_debug_mode() {
            self.finish(CMDERR_HALT_RESUME);
            return None;
        }
        if cursor >= IMPLICIT_EBREAK_CURSOR {
            self.grant_halves = 2;
            return Some(EBREAK);
        }
        if !hart.allows_compressed() {
            // IALIGN=32: one whole buffer word per grant (contract D8;
            // unchanged behavior).
            self.grant_halves = 2;
            return Some(
                self.progbuf
                    .get(usize::from(cursor / 2))
                    .copied()
                    .unwrap_or(EBREAK),
            );
        }
        let Some(first) = self.parcel_at(cursor) else {
            // A cursor below the implicit EBREAK always names a parcel;
            // treat an impossible miss as a command error, not a panic.
            self.finish(CMDERR_EXCEPTION);
            return None;
        };
        if first & 0b11 != 0b11 {
            // A compressed instruction occupies only its first parcel.
            self.grant_halves = 1;
            return Some(first);
        }
        // A 32-bit instruction takes the next stream halfword; one that
        // would reach past `progbuf1` fails the command with no effect.
        let Some(second) = self.parcel_at(cursor + 1) else {
            self.finish(CMDERR_EXCEPTION);
            return None;
        };
        self.grant_halves = 2;
        Some((second << 16) | first)
    }

    /// One 16-bit parcel of the contiguous buffer stream (contract D8).
    /// The stream is `progbuf0` low half, high half, then `progbuf1`; a
    /// cursor past it is `None`.
    fn parcel_at(&self, cursor: u8) -> Option<u32> {
        let word = self.progbuf.get(usize::from(cursor / 2)).copied()?;
        Some(if cursor.is_multiple_of(2) {
            word & 0xffff
        } else {
            word >> 16
        })
    }

    /// Record the result of the word selected by [`Self::next_word`] and
    /// return whether the command is still busy. An exception is `cmderr` 3.
    /// A host or backend failure is `cmderr` 7; the Machine reads unknown
    /// completion from the Hart.
    pub fn complete_grant(&mut self, outcome: DebugExecOutcome) -> bool {
        let Some(cursor) = self.exec else {
            return false;
        };
        let advance = self.grant_halves;
        self.grant_halves = 2;
        match outcome {
            DebugExecOutcome::Completed => {
                self.exec = Some(cursor + advance);
                true
            }
            DebugExecOutcome::Ebreak => {
                self.exec = None;
                self.exec_hart = None;
                false
            }
            DebugExecOutcome::Exception => {
                self.finish(CMDERR_EXCEPTION);
                false
            }
            DebugExecOutcome::Failure(_) => {
                self.finish(CMDERR_OTHER);
                false
            }
        }
    }

    /// End an active command because the Machine refused further grants: a
    /// non-DM reset, a quiesce, or a Machine that can no longer admit a turn.
    /// Returns whether a command was active.
    pub(crate) fn abort_command(&mut self) -> bool {
        let active = self.exec.is_some();
        self.finish(CMDERR_HALT_RESUME);
        active
    }

    /// One complete grant for a caller that owns no external lock on this
    /// module: select, run through the Hart, record.
    pub fn advance(&mut self, hart: &mut RiscvCore) -> bool {
        let Some(word) = self.next_word(hart) else {
            return false;
        };
        let outcome = hart.debug_execute(word);
        self.complete_grant(outcome)
    }

    /// Selects the opcode for the next grant using the latched `exec_hart`
    /// so mid-command `hartsel` changes never redirect remaining parcels.
    pub fn next_word_harts(&mut self, harts: &[RiscvCore], parked_mask: u32) -> Option<u32> {
        let _ = self.exec?;
        let target = self.exec_hart.unwrap_or(self.hartsel);
        if self.ndmreset || target >= self.num_harts || Self::is_parked(parked_mask, target) {
            self.finish(CMDERR_HALT_RESUME);
            return None;
        }
        let Some(hart) = harts.get(target as usize) else {
            self.finish(CMDERR_HALT_RESUME);
            return None;
        };
        self.next_word(hart)
    }

    /// One complete grant against a slice of harts, running on `exec_hart`.
    pub fn advance_harts(&mut self, harts: &mut [RiscvCore], parked_mask: u32) -> bool {
        let target = self.exec_hart.unwrap_or(self.hartsel);
        let Some(word) = self.next_word_harts(harts, parked_mask) else {
            return false;
        };
        let outcome = harts[target as usize].debug_execute(word);
        self.complete_grant(outcome)
    }

    /// End the active command with an error that is only recorded when
    /// `cmderr` is 0.
    fn finish(&mut self, code: u8) {
        self.exec = None;
        self.exec_hart = None;
        if self.cmderr == 0 {
            self.cmderr = code;
        }
    }

    fn transfer_reg(
        &mut self,
        hart: &mut RiscvCore,
        regno: u32,
        write: bool,
        size64: bool,
    ) -> Result<(), u8> {
        match regno {
            0x1000 => {
                if !write {
                    self.set_arg0(0, size64);
                }
                Ok(())
            }
            0x1001..=0x101f => {
                let index = (regno - 0x1000) as u8;
                if write {
                    let previous = read_gpr(hart, index);
                    let value = self.written_low(size64, previous);
                    write_gpr(hart, index, value);
                } else {
                    self.set_arg0(read_gpr(hart, index), size64);
                }
                Ok(())
            }
            // §3.7.1.1: f0–f31 exist only under an FP profile. Under
            // `rv64ima`/`rv64imac` they do not exist, so the access stays
            // `cmderr` 3 (contract D10). A 32-bit write is NaN-boxed and a
            // 32-bit read returns the raw low 32 bits (contract D5/D10).
            0x1020..=0x103f => {
                let index = (regno - 0x1020) as u8;
                if write {
                    let exists = if size64 {
                        hart.debug_write_fpr64(index, self.arg0())
                    } else {
                        hart.debug_write_fpr32(index, self.data[0])
                    };
                    if !exists {
                        return Err(CMDERR_EXCEPTION);
                    }
                } else {
                    let value = if size64 {
                        hart.debug_read_fpr64(index)
                    } else {
                        hart.debug_read_fpr32(index).map(u64::from)
                    };
                    let Some(value) = value else {
                        return Err(CMDERR_EXCEPTION);
                    };
                    self.set_arg0(value, size64);
                }
                Ok(())
            }
            0x7b0 => self.transfer_dcsr(hart, write, size64),
            0x7b1 => self.transfer_dpc(hart, write, size64),
            0x7b2 => self.transfer_dscratch(hart, 0, write, size64),
            0x7b3 => self.transfer_dscratch(hart, 1, write, size64),
            0x0000..=0x0fff => self.transfer_csr(hart, regno as u16, write, size64),
            _ => Err(CMDERR_EXCEPTION),
        }
    }

    fn transfer_dcsr(&mut self, hart: &mut RiscvCore, write: bool, size64: bool) -> Result<(), u8> {
        if write {
            let value = self.written_low(size64, hart.dcsr());
            hart.write_dcsr(value);
        } else {
            self.set_arg0(hart.dcsr(), size64);
        }
        Ok(())
    }

    fn transfer_dpc(&mut self, hart: &mut RiscvCore, write: bool, size64: bool) -> Result<(), u8> {
        if write {
            let value = self.written_low(size64, hart.dpc());
            hart.write_dpc(value);
        } else {
            self.set_arg0(hart.dpc(), size64);
        }
        Ok(())
    }

    fn transfer_dscratch(
        &mut self,
        hart: &mut RiscvCore,
        which: u8,
        write: bool,
        size64: bool,
    ) -> Result<(), u8> {
        let current = if which == 0 {
            hart.dscratch0()
        } else {
            hart.dscratch1()
        };
        if write {
            let value = self.written_low(size64, current);
            if which == 0 {
                hart.write_dscratch0(value);
            } else {
                hart.write_dscratch1(value);
            }
        } else {
            self.set_arg0(current, size64);
        }
        Ok(())
    }

    fn transfer_csr(
        &mut self,
        hart: &mut RiscvCore,
        addr: u16,
        write: bool,
        size64: bool,
    ) -> Result<(), u8> {
        if write {
            let previous = hart.debug_read_csr(addr).map_err(|_| CMDERR_EXCEPTION)?;
            let value = self.written_low(size64, previous);
            hart.debug_write_csr(addr, value)
                .map_err(|_| CMDERR_EXCEPTION)
        } else {
            let value = hart.debug_read_csr(addr).map_err(|_| CMDERR_EXCEPTION)?;
            self.set_arg0(value, size64);
            Ok(())
        }
    }

    fn access_memory(&mut self, hart: &mut RiscvCore, command: u32) {
        let aamsize = (command >> 20) & 0b111;
        let size = 1u32 << aamsize;
        let write = command & (1 << 16) != 0;
        let postincrement = command & (1 << 19) != 0;
        // §3.7 introduction, 1.0 bugfix: aamsize does not change argument
        // width. The address is always data2 and data3.
        let addr = self.arg1();
        if write {
            let value = self.arg0();
            if let Err(fault) = hart.debug_physical_store(addr, size, value) {
                // Misaligned and access fault are cmderr 3 (contract D15,
                // §3.7.1.3). A simulator fault is cmderr 7 (§3.14).
                self.cmderr = memory_cmderr(fault);
                return;
            }
        } else {
            match hart.debug_physical_load(addr, size) {
                Ok(value) => {
                    // Unused high bits of a short read are UNSPECIFIED.
                    // This module writes one zero-extended result.
                    self.set_arg0(value, true);
                }
                Err(fault) => {
                    self.cmderr = memory_cmderr(fault);
                    return;
                }
            }
        }
        if postincrement {
            self.set_arg1(addr.wrapping_add(u64::from(size)));
        }
    }

    fn arg0(&self) -> u64 {
        u64::from(self.data[0]) | (u64::from(self.data[1]) << 32)
    }

    fn arg1(&self) -> u64 {
        u64::from(self.data[2]) | (u64::from(self.data[3]) << 32)
    }

    /// `aarsize` 2 keeps bits 63:32. That half is UNSPECIFIED in §3.7.1.1.
    fn written_low(&self, size64: bool, previous: u64) -> u64 {
        if size64 {
            self.arg0()
        } else {
            (previous & 0xffff_ffff_0000_0000) | u64::from(self.data[0])
        }
    }

    fn set_arg0(&mut self, value: u64, size64: bool) {
        self.data[0] = value as u32;
        if size64 {
            self.data[1] = (value >> 32) as u32;
        }
    }

    fn set_arg1(&mut self, value: u64) {
        self.data[2] = value as u32;
        self.data[3] = (value >> 32) as u32;
    }
}

fn read_gpr(hart: &RiscvCore, index: u8) -> u64 {
    if index == 0 {
        0
    } else {
        hart.state().regs[usize::from(index)]
    }
}

fn write_gpr(hart: &mut RiscvCore, index: u8, value: u64) {
    if index != 0 {
        hart.state_mut().regs[usize::from(index)] = value;
    }
}

/// Unsupported `cmdtype`, a bit defined as 0, or an option this module does
/// not implement. This does not look at halt state.
fn unsupported(command: u32) -> bool {
    match command >> 24 {
        0 => {
            let aarsize = (command >> 20) & 0b111;
            command & (1 << 23) != 0 || !matches!(aarsize, 2 | 3) || command & (1 << 19) != 0
        }
        2 => {
            let aamsize = (command >> 20) & 0b111;
            // `aamvirtual`, `aamsize` above 3, and bits defined as 0
            // (18:17 and 13:0). Bits 15:14 are reserved for target-specific
            // uses and this target defines none, so a 1 is an unsupported
            // option. Debug Spec 1.0 §3.7: unsupported options and defined-0
            // bits set `cmderr` to 2. Bit 16 is `write`. Bit 19 is
            // `aampostincrement`, which is implemented.
            command & (1 << 23) != 0
                || aamsize > 3
                || command & (0b11 << 17) != 0
                || command & 0xffff != 0
        }
        // Quick Access is cmdtype 1. Every other cmdtype is also unsupported.
        _ => true,
    }
}
