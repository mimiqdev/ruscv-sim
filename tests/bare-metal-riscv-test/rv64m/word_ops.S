# Project-authored RV64M guest: word-width multiply, divide, and remainder.
# Covers MULW, DIVW, DIVUW, REMW, and REMUW including upper-32-bit input
# ignoring, 32-to-64 sign extension, divide-by-zero, and INT32_MIN/-1 overflow.

.section .text
.globl _start

_start:
    # MULW: upper 32 bits of inputs ignored, bit 31 of result sign-extended.
    li      t0, 0x1234567880000001
    li      t1, 0x9abcdef000000001
    mulw    t2, t0, t1
    li      t3, 0xffffffff80000001
    bne     t2, t3, fail

    # MULW: 0x40000000 * 2 = 0x80000000 -> sign-extended 0xffffffff80000000.
    li      t0, 0x40000000
    li      t1, 2
    mulw    t2, t0, t1
    li      t3, 0xffffffff80000000
    bne     t2, t3, fail

    # DIVW: signed division with upper-32-bit garbage ignored.
    li      t0, 0xdeadbeefffffffec      # low 32 bits = -20
    li      t1, 0x1111111100000003      # low 32 bits = 3
    divw    t2, t0, t1
    li      t3, -6
    bne     t2, t3, fail

    # DIVW: divide by zero returns -1.
    li      t0, 42
    divw    t2, t0, zero
    li      t3, -1
    bne     t2, t3, fail

    # DIVW: INT32_MIN / -1 overflows to sign-extended INT32_MIN.
    li      t0, 0x80000000
    li      t1, -1
    divw    t2, t0, t1
    li      t3, 0xffffffff80000000
    bne     t2, t3, fail

    # REMW: INT32_MIN % -1 returns 0.
    remw    t2, t0, t1
    bnez    t2, fail

    # REMW: divide by zero returns sign-extended low 32 bits of dividend.
    li      t0, 0x0000000080000007
    remw    t2, t0, zero
    li      t3, 0xffffffff80000007
    bne     t2, t3, fail

    # DIVUW: 0x80000000 / 1 = 0x80000000 -> sign-extended 0xffffffff80000000.
    li      t0, 0x0000000080000000
    li      t1, 1
    divuw   t2, t0, t1
    li      t3, 0xffffffff80000000
    bne     t2, t3, fail

    # DIVUW: 0x80000000 / 2 = 0x40000000 (unsigned).
    li      t1, 2
    divuw   t2, t0, t1
    li      t3, 0x40000000
    bne     t2, t3, fail

    # DIVUW: divide by zero returns -1 (all ones).
    divuw   t2, t0, zero
    li      t3, -1
    bne     t2, t3, fail

    # REMUW: 0x80000005 % 0x80000000 = 5; divide by zero sign-extends bit 31.
    li      t0, 0x0000000080000005
    li      t1, 0x0000000080000000
    remuw   t2, t0, t1
    li      t3, 5
    bne     t2, t3, fail

    remuw   t2, t0, zero
    li      t3, 0xffffffff80000005
    bne     t2, t3, fail

    li      a0, 0
    j       write_exit

fail:
    li      a0, 1

write_exit:
    la      t0, tohost
    li      t1, 1
    slli    t1, t1, 63
    or      a0, a0, t1
    sd      a0, 0(t0)

1:
    j       1b

.section .tohost
.align 3
tohost:
    .dword  0
