#ifndef _RVV_DIFF_MACROS_H
#define _RVV_DIFF_MACROS_H

/* Shared bare-metal harness macros for RVV 1.0 Sail 0.17.1 differential tests.
 * Linked with scripts/act4/link.ld; compatible with both VLEN=128 and VLEN=256.
 *
 * Register convention used by guests:
 *   s0 = current write pointer inside [begin_signature, end_signature)
 *   s1 = cumulative trap count recorded by rvv_diff_trap_handler
 *   s2 = last trap mcause
 *   s3 = last trap mtval
 *   s4 = last trap (mepc - rvtest_entry_point)
 */

.macro RVV_DIFF_INIT_NO_VS
    la      t0, rvv_diff_trap_handler
    csrw    mtvec, t0
    la      s0, begin_signature
    li      s1, 0
    li      s2, 0
    li      s3, 0
    li      s4, 0
.endm

.macro RVV_DIFF_ENABLE_VS_FS
    li      t0, (3 << 9) | (3 << 13)
    csrc    mstatus, t0
    li      t0, (1 << 9) | (1 << 13)
    csrs    mstatus, t0
.endm

.macro RVV_DIFF_INIT
    RVV_DIFF_INIT_NO_VS
    RVV_DIFF_ENABLE_VS_FS
.endm

/* Append a 64-bit GPR to the signature buffer (advances s0 by 8). */
.macro SIG_U64 reg
    sd      \reg, 0(s0)
    addi    s0, s0, 8
.endm

/* Append a CSR value (via t6) to the signature buffer (advances s0 by 8). */
.macro SIG_CSR csr_name
    csrr    t6, \csr_name
    SIG_U64 t6
.endm

/* Append full architectural vreg via vs1r.v into a 32-byte slot (VLEN<=256). */
.macro SIG_VREG_SLOT vreg
    vs1r.v  \vreg, (s0)
    addi    s0, s0, 32
.endm

/* Append active elements via vse{8,16,32,64}.v into a fixed 32-byte slot. */
.macro SIG_VREG_E8_SLOT vreg
    vse8.v  \vreg, (s0)
    addi    s0, s0, 32
.endm

.macro SIG_VREG_E16_SLOT vreg
    vse16.v \vreg, (s0)
    addi    s0, s0, 32
.endm

.macro SIG_VREG_E32_SLOT vreg
    vse32.v \vreg, (s0)
    addi    s0, s0, 32
.endm

.macro SIG_VREG_E64_SLOT vreg
    vse64.v \vreg, (s0)
    addi    s0, s0, 32
.endm

/* Append trap summary (count, mcause, mtval, mepc_rel) -> 32 bytes. */
.macro SIG_TRAP_INFO
    SIG_U64 s1
    SIG_U64 s2
    SIG_U64 s3
    SIG_U64 s4
.endm

.macro RVV_DIFF_HALT_PASS
    /* Sanity-check that we did not overflow end_signature (s0 <= end_signature). */
    la      t0, end_signature
    bgtu    s0, t0, 2f
    li      x1, 1
    la      t0, tohost
1:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       1b
2:
    li      x1, 3
    la      t0, tohost
3:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       3b
.endm

.macro RVV_DIFF_TRAP_AND_DATA
    .balign 4
rvv_diff_trap_handler:
    addi    s1, s1, 1
    csrr    s2, mcause
    csrr    s3, mtval
    csrr    t5, mepc
    la      t4, rvtest_entry_point
    sub     s4, t5, t4
    /* Advance past 16-bit compressed or 32-bit instruction. */
    lhu     t4, 0(t5)
    andi    t4, t4, 3
    li      t6, 3
    beq     t4, t6, 1f
    addi    t5, t5, 2
    j       2f
1:
    addi    t5, t5, 4
2:
    csrw    mepc, t5
    mret

    /* Guard gap in .data (placed before .tohost in link.ld) so an accidental
     * overrun past end_signature cannot hit tohost before RVV_DIFF_HALT_PASS checks s0. */
    .pushsection .data,"aw",@progbits
    .space 256
    .popsection

    .pushsection .tohost,"aw",@progbits
    .balign 8
    .globl tohost
tohost:
    .dword 0
    .balign 8
    .globl fromhost
fromhost:
    .dword 0
    .popsection
.endm

#endif
