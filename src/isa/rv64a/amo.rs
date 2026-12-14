//! RV64A Atomic Memory Operation (AMO) instructions — typed route helpers.
//!
//! These functions implement the `MemoryInterface` read-modify-write pair for
//! the old `RiscvCore::new` typed constructor: a labeled, non-conforming
//! compatibility adapter (dev-plan §7.1, C24).  The typed pair is not
//! indivisible; standard facades issue the atomic envelope instead.  Both
//! routes share the Hart-owned arithmetic: every operation here computes its
//! result through [`crate::hart_amods`], the single Hart-owned AMO
//! implementation (dev-plan §5.1/§5.2 M1), so no ISA arithmetic lives in a
//! backend or is duplicated here.
//!
//! The generic `exec_amo_rmw` performs the W/D-width typed pair
//! (sign-extended old value for W, full-width for D); the named `exec_*`
//! helpers retain their historical signatures as the public adapter surface.
//!
//! # References
//!
//! - RISC-V ISA Volume I: Unprivileged Spec ("A" extension, Zamo)

use crate::core::CoreState;
use crate::decode::DecodedInstruction;
use crate::execute::ExecuteError;
use crate::hart_amods::{self, AmoOperation};
use crate::memory::MemoryInterface;
use crate::physical::AmoWidth;

/// The typed-route AMO read-modify-write for one operation and width.
///
/// Reads the old span bytes, applies the one Hart-owned transform from
/// [`crate::hart_amods`], writes the result, and retires the sign-extended
/// (W) or full-width (D) old value into `rd`.  `rd = x0` suppresses only the
/// register write; the memory operation still occurs.
pub(crate) fn exec_amo_rmw(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    mem: &mut dyn MemoryInterface,
    operation: AmoOperation,
    width: AmoWidth,
) -> Result<(), ExecuteError> {
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rs2 = instr.rs2.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;

    let addr = state.mask_data_address(state.regs[rs1]);
    let operand = state.regs[rs2].to_le_bytes();

    let (old, new) = match width {
        AmoWidth::Word => {
            let old = mem.read_word(addr).map_err(ExecuteError::MemoryError)?;
            let new = hart_amods::apply(operation, width, &old.to_le_bytes(), &operand[..4])
                .map_err(|_| ExecuteError::InvalidOperation)?;
            let new = u32::from_le_bytes(
                new[..4]
                    .try_into()
                    .expect("a W transform returns four bytes"),
            );
            (old as u64, new as u64)
        }
        AmoWidth::Doubleword => {
            let old = mem.read_dword(addr).map_err(ExecuteError::MemoryError)?;
            let new = hart_amods::apply(operation, width, &old.to_le_bytes(), &operand)
                .map_err(|_| ExecuteError::InvalidOperation)?;
            (old, u64::from_le_bytes(new))
        }
    };

    match width {
        AmoWidth::Word => mem
            .write_word(addr, new as u32)
            .map_err(ExecuteError::MemoryError)?,
        AmoWidth::Doubleword => mem
            .write_dword(addr, new)
            .map_err(ExecuteError::MemoryError)?,
    }

    if rd != 0 {
        state.regs[rd] = match width {
            AmoWidth::Word => (old as u32 as i32) as i64 as u64,
            AmoWidth::Doubleword => old,
        };
    }
    Ok(())
}

macro_rules! def_amo_w {
    ($(#[doc = $doc:expr] $name:ident => $op:ident),+ $(,)?) => {
        $(
            #[doc = $doc]
            #[inline]
            pub fn $name(
                instr: &DecodedInstruction,
                state: &mut CoreState,
                mem: &mut dyn MemoryInterface,
            ) -> Result<(), ExecuteError> {
                exec_amo_rmw(instr, state, mem, AmoOperation::$op, AmoWidth::Word)
            }
        )+
    };
}

def_amo_w! {
    /// AMOSWAP.W - Atomic Swap (32-bit, typed compatibility route)
    exec_amoswap => Swap,
    /// AMOADD.W - Atomic Add (32-bit, typed compatibility route)
    exec_amoadd => Add,
    /// AMOAND.W - Atomic And (32-bit, typed compatibility route)
    exec_amoand => BitAnd,
    /// AMOOR.W - Atomic Or (32-bit, typed compatibility route)
    exec_amoor => BitOr,
    /// AMOXOR.W - Atomic Xor (32-bit, typed compatibility route)
    exec_amoxor => BitXor,
    /// AMOMAX.W - Atomic Max Signed (32-bit, typed compatibility route)
    exec_amomax => Max,
    /// AMOMIN.W - Atomic Min Signed (32-bit, typed compatibility route)
    exec_amomin => Min,
    /// AMOMAXU.W - Atomic Max Unsigned (32-bit, typed compatibility route)
    exec_amomaxu => Maxu,
    /// AMOMINU.W - Atomic Min Unsigned (32-bit, typed compatibility route)
    exec_amominu => Minu,
}

#[cfg(test)]
#[path = "amo_tests.rs"]
mod tests;
