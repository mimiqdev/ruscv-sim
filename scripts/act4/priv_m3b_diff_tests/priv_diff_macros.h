#ifndef _PRIV_DIFF_MACROS_H
#define _PRIV_DIFF_MACROS_H

/* Shared bare-metal harness macros for M3-B (Smstateen/Ssstateen + Sscofpmf)
 * Sail 0.17.1 golden differential verification. Linked with scripts/act4/link.ld.
 *
 * Register convention:
 *   s0 = current write pointer inside [begin_signature, end_signature)
 *   s1 = cumulative exception trap count (non-ECALL)
 *   s2 = last exception mcause
 *   s3 = last exception mepc - rvtest_entry_point
 *   s4 = cumulative M-mode interrupt count
 *   s5 = last M-mode interrupt mcause
 *   s6 = cumulative S-mode interrupt count
 *   s7 = last S-mode interrupt scause
 */

#define CSR_MSTATEEN0    0x30C
#define CSR_MSTATEEN1    0x30D
#define CSR_MSTATEEN2    0x30E
#define CSR_MSTATEEN3    0x30F
#define CSR_SSTATEEN0    0x10C
#define CSR_SSTATEEN1    0x10D
#define CSR_SSTATEEN2    0x10E
#define CSR_SSTATEEN3    0x10F
#define CSR_SCOUNTOVF    0xDA0
#define CSR_MCOUNTINHIBIT 0x320
#define CSR_MHPMEVENT3   0x323
#define CSR_MHPMEVENT4   0x324
#define CSR_MHPMEVENT31  0x33F
#define CSR_MHPMCOUNTER3 0xB03
#define CSR_MHPMCOUNTER4 0xB04
#define CSR_HPMCOUNTER3  0xC03

#define CLINT_MTIMECMP   0x02004000

.macro PRIV_DIFF_INIT
    la      t0, priv_m_trap_handler
    csrw    mtvec, t0
    la      t0, priv_s_trap_handler
    csrw    stvec, t0

    /* Silence CLINT MTI so reset mtimecmp=0 does not disturb tests. */
    li      t0, CLINT_MTIMECMP
    li      t1, -1
    sd      t1, 0(t0)

    /* Open PMP entry 0 across all physical addresses (RWX) for S/U modes. */
    li      t0, -1
    csrw    pmpaddr0, t0
    li      t0, 0x1F
    csrw    pmpcfg0, t0

    la      s0, begin_signature
    li      s1, 0
    li      s2, 0
    li      s3, 0
    li      s4, 0
    li      s5, 0
    li      s6, 0
    li      s7, 0
.endm

.macro SIG_U64 reg
    sd      \reg, 0(s0)
    addi    s0, s0, 8
.endm

.macro SIG_CSR csr_addr
    csrr    t6, \csr_addr
    SIG_U64 t6
.endm

.macro ENTER_SMODE target_label
    li      t0, (3 << 11)
    csrc    mstatus, t0
    li      t0, (1 << 11)
    csrs    mstatus, t0
    la      t0, \target_label
    csrw    mepc, t0
    mret
.endm

.macro ENTER_UMODE_FROM_M target_label
    li      t0, (3 << 11)
    csrc    mstatus, t0
    la      t0, \target_label
    csrw    mepc, t0
    mret
.endm

.macro PRIV_DIFF_HALT_PASS
    la      t0, end_signature
    bne     s0, t0, 2f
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

.macro PRIV_DIFF_HANDLERS_AND_DATA sig_words=64
    .balign 4
priv_m_trap_handler:
    csrr    t5, mcause
    bltz    t5, 10f             /* MSB=1 -> M-mode interrupt */
    li      t4, 8
    beq     t5, t4, 20f         /* ECALL from U-mode -> elevate to M-mode */
    li      t4, 9
    beq     t5, t4, 20f         /* ECALL from S-mode -> elevate to M-mode */

    /* Synchronous non-ECALL trap: record count/cause/mepc_rel and skip 4B instr. */
    addi    s1, s1, 1
    mv      s2, t5
    csrr    t5, mepc
    la      t4, rvtest_entry_point
    sub     s3, t5, t4
    addi    t5, t5, 4
    csrw    mepc, t5
    mret

10: /* M-mode interrupt: record s4/s5, clear pending mip bit (or CLINT mtimecmp if MTI=7), clear MPIE. */
    addi    s4, s4, 1
    mv      s5, t5
    andi    t4, t5, 0x3F
    li      t6, 7
    beq     t4, t6, 11f
    li      t6, 1
    sll     t6, t6, t4
    csrc    mip, t6
    j       12f
11:
    li      t6, CLINT_MTIMECMP
    li      t4, -1
    sd      t4, 0(t6)
12:
    li      t6, (1 << 7)        /* mstatus.MPIE = 0 so mret returns with MIE=0 */
    csrc    mstatus, t6
    mret

20: /* ECALL from U/S -> return to M-mode (MPP=3) at mepc + 4. */
    li      t6, (3 << 11)
    csrs    mstatus, t6
    csrr    t5, mepc
    addi    t5, t5, 4
    csrw    mepc, t5
    mret

    .balign 4
priv_s_trap_handler:
    addi    s6, s6, 1
    csrr    s7, scause
    andi    t4, s7, 0x3F
    li      t6, 1
    sll     t6, t6, t4
    csrc    sip, t6
    /* If interrupt was STIP(5) or SEIP(9) which isn't clearable via sip, clear SPIE so sret masks SIE. */
    li      t6, (1 << 5)
    csrc    sstatus, t6
    sret

    .section .data
    .balign 8
    .globl begin_signature
begin_signature:
    .fill \sig_words, 8, 0
    .globl end_signature
end_signature:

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
