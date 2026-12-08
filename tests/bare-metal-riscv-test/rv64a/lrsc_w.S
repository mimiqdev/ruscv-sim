# Project-authored RV64A guest: word-width LR.W/SC.W and ADR-0002 reservation rules.
# Covers LR.W sign extension, paired SC.W preserving the adjacent upper word,
# second-SC failure, LR.W -> SC.D width-mismatch failure, and overlapping SB
# invalidation (matching the Zalrsc rules documented in scripts/a5/inventory_a.py).

.section .text
.globl _start

_start:
    la      t0, slot

    # 1. LR.W sign-extends bit 31; paired SC.W succeeds (rd == 0) and updates
    #    only the low 32 bits, leaving the upper 32 bits untouched.
    lr.w    t1, (t0)
    li      t2, 0xffffffff80000001
    bne     t1, t2, fail

    li      t1, 0x76543210
    sc.w    t3, t1, (t0)
    bnez    t3, fail

    lw      t4, 0(t0)
    bne     t4, t1, fail
    lw      t4, 4(t0)
    li      t2, 0x2468ace0
    bne     t4, t2, fail

    # 2. A second SC.W with no intervening LR.W must fail (rd != 0) without
    #    modifying memory.
    li      t5, 0x11111111
    sc.w    t3, t5, (t0)
    beqz    t3, fail
    lw      t4, 0(t0)
    bne     t4, t1, fail

    # 3. ADR-0002 width coverage: a 4-byte LR.W reservation does not cover an
    #    8-byte SC.D at the same address, so SC.D must fail without writing.
    lr.w    x0, (t0)
    li      t5, 0x0badc0de0badc0de
    sc.d    t3, t5, (t0)
    beqz    t3, fail
    lw      t4, 0(t0)
    bne     t4, t1, fail
    lw      t4, 4(t0)
    bne     t4, t2, fail

    # 4. ADR-0002 overlapping store invalidation: SB into byte 3 of the reserved
    #    word invalidates LR.W, so SC.W must fail and preserve the SB byte.
    lr.w    x0, (t0)
    li      t5, 0xaa
    sb      t5, 3(t0)
    li      t5, 0x33333333
    sc.w    t3, t5, (t0)
    beqz    t3, fail
    lw      t4, 0(t0)
    li      t2, 0xffffffffaa543210
    bne     t4, t2, fail

    li      a0, 0
    j       exit

fail:
    li      a0, 1

exit:
    la      t0, tohost
    slli    a0, a0, 1
    ori     a0, a0, 1
    sd      a0, (t0)
1:  j       1b

.section .data
.align 3
slot:
    .word   0x80000001
    .word   0x2468ace0

.section .tohost
.align 3
tohost:
    .dword  0
