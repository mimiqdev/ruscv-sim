//! RV64M Integer Multiplication and Division Extension (`MUL*`, `DIV*`, `REM*`).

pub mod div;
pub mod mul;
pub mod word;

pub use div::{exec_div, exec_divu, exec_rem, exec_remu};
pub use mul::{exec_mul, exec_mulh, exec_mulhsu, exec_mulhu};
pub use word::{exec_divuw, exec_divw, exec_mulw, exec_remuw, exec_remw};

use crate::core::CoreState;
use crate::decode::DecodedInstruction;
use crate::execute::ExecuteError;

#[inline]
pub(super) fn exec_rr(
    instr: &DecodedInstruction,
    state: &mut CoreState,
    op: fn(u64, u64) -> u64,
) -> Result<(), ExecuteError> {
    let rs1 = instr.rs1.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rs2 = instr.rs2.ok_or(ExecuteError::InvalidOperation)? as usize;
    let rd = instr.rd.ok_or(ExecuteError::InvalidOperation)? as usize;
    let result = op(state.regs[rs1], state.regs[rs2]);
    if rd != 0 {
        state.regs[rd] = result;
    }
    Ok(())
}
