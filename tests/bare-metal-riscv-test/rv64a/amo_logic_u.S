# Project-authored RV64A guest: logical and unsigned MIN/MAX AMOs (.w and .d).
# Covers AMOAND/AMOOR/AMOXOR/AMOMINU/AMOMAXU at word and doubleword width,
# checking 32-bit sign-extension of returned old values and unsigned ordering.

.section .text
.globl _start

_start:
    # ---- Word-width (.w) logical and unsigned AMOs ----
    la      t0, word_slot

    # Initial word is 0x80000005; AMOOR with 0x0000000b shares bit 0 so an
    # erroneous XOR would produce 0x8000000e instead of 0x8000000f.
    li      t1, 0x0000000b
    amoor.w t2, t1, (t0)
    li      t3, 0xffffffff80000005
    bne     t2, t3, fail

    # Memory is now 0x8000000f; AMOAND clears bit 0.
    li      t1, 0x8000000e
    amoand.w t2, t1, (t0)
    li      t3, 0xffffffff8000000f
    bne     t2, t3, fail

    # Memory is now 0x8000000e; AMOXOR flips bits 3:0 -> 0x80000001.
    li      t1, 0x0000000f
    amoxor.w t2, t1, (t0)
    li      t3, 0xffffffff8000000e
    bne     t2, t3, fail

    # Unsigned MIN: min_u(0x80000001, 0x7fffffff) = 0x7fffffff.
    li      t1, 0x7fffffff
    amominu.w t2, t1, (t0)
    li      t3, 0xffffffff80000001
    bne     t2, t3, fail

    # Unsigned MAX: max_u(0x7fffffff, 0x80000002) = 0x80000002.
    li      t1, 0x80000002
    amomaxu.w t2, t1, (t0)
    li      t3, 0x7fffffff
    bne     t2, t3, fail

    lw      t4, (t0)
    li      t3, 0xffffffff80000002
    bne     t4, t3, fail

    # Adjacent upper word of the same 64-bit slot must remain untouched.
    lw      t4, 4(t0)
    li      t3, 0x13572468
    bne     t4, t3, fail

    # ---- Doubleword-width (.d) logical and unsigned AMOs ----
    la      t0, dword_slot

    # Initial dword is 0x8000000000000005; AMOOR with 0x...0b shares bit 0 so
    # an erroneous XOR would produce 0x...0e instead of 0x...0f.
    li      t1, 0x000000000000000b
    amoor.d t2, t1, (t0)
    li      t3, 0x8000000000000005
    bne     t2, t3, fail

    li      t1, 0x800000000000000e
    amoand.d t2, t1, (t0)
    li      t3, 0x800000000000000f
    bne     t2, t3, fail

    li      t1, 0x000000000000000f
    amoxor.d t2, t1, (t0)
    li      t3, 0x800000000000000e
    bne     t2, t3, fail

    li      t1, 0x7fffffffffffffff
    amominu.d t2, t1, (t0)
    li      t3, 0x8000000000000001
    bne     t2, t3, fail

    li      t1, 0x8000000000000002
    amomaxu.d t2, t1, (t0)
    li      t3, 0x7fffffffffffffff
    bne     t2, t3, fail

    ld      t4, (t0)
    li      t3, 0x8000000000000002
    bne     t4, t3, fail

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
word_slot:
    .word   0x80000005
    .word   0x13572468
dword_slot:
    .dword  0x8000000000000005

.section .tohost
.align 3
tohost:
    .dword  0
