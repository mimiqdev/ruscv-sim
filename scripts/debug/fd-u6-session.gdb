# F/D U6, contract D12: one halted rv64imafdc session. The caller has already
# run `file` and `target remote`. Lines that start with U6 are the named
# outputs.
#
# The session writes f0-f31 and fcsr through DM abstract access while
# mstatus.FS is Off, then reads every value back and continues. The guest
# verifies that FS is still Off, sets FS, checks the written values, and
# parks on three FP instructions in turn. The session breaks on each,
# single-steps it, and reads mstatus.FS before and after.
#
# Spike --halted stops in its boot ROM at 0x1000. This profile stops at the
# ELF entry. The guest operations below run from _start on both targets.
#
# GDB names FPRs by ABI name: f0-f7 are ft0-ft7, f8-f9 are fs0-fs1, f10-f17
# are fa0-fa7, f18-f27 are fs2-fs11, and f28-f31 are ft8-ft11.

printf "U6 connect=ok\n"
printf "U6 pc="
output/x $pc
printf "\n"
printf "U6 mstatus="
output/x $mstatus
printf "\n"
printf "U6 fcsr_init="
output/x $fcsr
printf "\n"
printf "U6 f0_init="
output/x $ft0.double
printf "\n"

# f_i = i + 0.5. Every value is exact in binary64, so the guest can compare
# the raw bits against its table.
python
import gdb

fpr_abi = [
    "ft0", "ft1", "ft2", "ft3", "ft4", "ft5", "ft6", "ft7",
    "fs0", "fs1", "fa0", "fa1", "fa2", "fa3", "fa4", "fa5",
    "fa6", "fa7", "fs2", "fs3", "fs4", "fs5", "fs6", "fs7",
    "fs8", "fs9", "fs10", "fs11", "ft8", "ft9", "ft10", "ft11",
]
for i, name in enumerate(fpr_abi):
    gdb.execute("set $%s.double = %d.5" % (name, i))
end
set $fcsr = 0x7b

# Read every FPR back through the debugger before the guest runs. OpenOCD
# caches FPR values after a write, so a GDB-side flush alone would return that
# cache. `monitor halt` invalidates OpenOCD's register cache even when the
# hart is already halted; the flush then makes GDB request each value.
monitor halt
maintenance flush register-cache
python
import gdb

for i, name in enumerate(fpr_abi):
    gdb.write("U6 f%d=" % i)
    gdb.execute("output/x $%s.double" % name)
    gdb.write("\n")
end

# The GDB view after the abstract FP writes. The guest independently checks
# that FS is still Off when it runs.
printf "U6 fcsr="
output/x $fcsr
printf "\n"
printf "U6 mstatus_writes="
output/x $mstatus
printf "\n"

# Both targets run the guest from _start. The marker tells the guest that
# the debugger wrote the FP state. The three FP stops are 4-byte aligned and
# 4-byte long, so a 4-byte breakpoint and a 4-byte step are exact on both
# targets.
set {unsigned int}&fd_u6_marker = 0x55433644
set $pc = _start
set riscv use-compressed-breakpoints off
break *fd_u6_bp_load
break *fd_u6_bp_add
break *fd_u6_bp_store

continue
printf "U6 load_pc="
output/x $pc
printf "\n"
printf "U6 load_mstatus="
output/x $mstatus
printf "\n"
printf "U6 load_fcsr="
output/x $fcsr
printf "\n"

# Fresh reads of the first and last FPR at the stop, where the register
# cache is invalidated by the guest execution.
printf "U6 load_f0="
output/x $ft0.double
printf "\n"
printf "U6 load_f31="
output/x $ft11.double
printf "\n"

si
printf "U6 load_step_pc="
output/x $pc
printf "\n"
printf "U6 load_step_mstatus="
output/x $mstatus
printf "\n"
printf "U6 load_f8="
output/x $fs0.double
printf "\n"

continue
printf "U6 add_pc="
output/x $pc
printf "\n"
printf "U6 add_mstatus="
output/x $mstatus
printf "\n"
si
printf "U6 add_step_pc="
output/x $pc
printf "\n"
printf "U6 add_step_mstatus="
output/x $mstatus
printf "\n"
printf "U6 add_f10="
output/x $fa0.double
printf "\n"

continue
printf "U6 store_pc="
output/x $pc
printf "\n"
printf "U6 store_mstatus="
output/x $mstatus
printf "\n"
si
printf "U6 store_step_pc="
output/x $pc
printf "\n"
printf "U6 store_step_mstatus="
output/x $mstatus
printf "\n"
printf "U6 store_word="
output/x {unsigned int}((char *)&fd_u6_vals + 12)
printf "\n"
printf "U6 fcsr_end="
output/x $fcsr
printf "\n"

# The guest's remaining checks pass, it clears the marker and exits through
# tohost. GDB's continue does not return once the target is gone.
delete breakpoints
printf "U6 continue_sent=ok\n"
continue
printf "U6 continue_returned=unexpected\n"
