#include "rvv_diff_macros.h"

/* Helper: return to M-mode from S-mode or U-mode via ecall with a7=0x5555 */
.macro RETURN_TO_MMODE
    li      a7, 0x5555
    ecall
.endm

    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    RVV_DIFF_INIT
    la      t0, supm_trap_handler
    csrw    mtvec, t0

    /* =========================================================================
     * 1. menvcfg.PMM & senvcfg.PMM WARL (0b00, 0b10, 0b11, 0b01 retain)
     * ========================================================================= */
    li      t0, (2ULL << 32) | 0xF0   /* PMM=2 (PMLEN=7) + CBZE/CBCFE/CBIE=3 */
    csrw    menvcfg, t0
    SIG_CSR menvcfg

    li      t0, (3ULL << 32) | 0xF0   /* PMM=3 (PMLEN=16) */
    csrw    menvcfg, t0
    SIG_CSR menvcfg

    li      t0, (1ULL << 32) | 0xF0   /* PMM=1 (reserved) -> retains PMM=3 */
    csrw    menvcfg, t0
    SIG_CSR menvcfg

    li      t0, 0xF0                  /* PMM=0 */
    csrw    menvcfg, t0
    SIG_CSR menvcfg

    li      t0, (1ULL << 32) | 0xF0   /* PMM=1 (reserved) -> retains PMM=0 */
    csrw    menvcfg, t0
    SIG_CSR menvcfg

    /* senvcfg.PMM WARL */
    li      t0, (2ULL << 32) | 0xF0
    csrw    senvcfg, t0
    SIG_CSR senvcfg

    li      t0, (1ULL << 32) | 0xF0   /* retains PMM=2 */
    csrw    senvcfg, t0
    SIG_CSR senvcfg

    li      t0, (3ULL << 32) | 0xF0
    csrw    senvcfg, t0
    SIG_CSR senvcfg

    /* =========================================================================
     * 2. M-mode (MPRV=0) stays unmasked even when menvcfg.PMM=3, senvcfg.PMM=3
     * ========================================================================= */
    li      t0, (3ULL << 32) | 0xF0
    csrw    menvcfg, t0
    csrw    senvcfg, t0

    li      t1, 0xFF00000050000004
    lw      t2, 0(t1)                 /* LoadAccessFault with unmasked mtval */
    SIG_TRAP_INFO

    /* =========================================================================
     * 3. Bare mode zero-extension: MPRV=1 (MPP=S -> PMLEN=7, MPP=U -> PMLEN=16)
     * ========================================================================= */
    li      t0, (2ULL << 32) | 0xF0   /* menvcfg.PMM=2 (PMLEN=7) */
    csrw    menvcfg, t0
    li      t0, (3ULL << 32) | 0xF0   /* senvcfg.PMM=3 (PMLEN=16) */
    csrw    senvcfg, t0

    /* 3a. MPRV=1, MPP=S, Bare (PMLEN=7 -> top 7 bits zeroed, bit 56 kept) */
    la      t1, scratch_buf
    li      t2, 0xFA00000000000000    /* bit 56 is 0, top 7 bits 0x7D -> cleared */
    or      t1, t1, t2

    li      t0, (1 << 17) | (1 << 11)
    csrs    mstatus, t0               /* MPRV=1, MPP=S */
    ld      t3, 0(t1)                 /* scalar ld */
    addi    t3, t3, 0x11
    sd      t3, 8(t1)                 /* scalar sd */
    mv      a2, t1
    c.ld    a0, 0(a2)                 /* compressed c.ld */
    c.sd    a0, 16(a2)                /* compressed c.sd */
    fld     f1, 0(t1)                 /* FP fld */
    fsd     f1, 24(t1)                /* FP fsd */
    li      t4, 0x0500
    addi    t5, t1, 32
    amoadd.d a1, t4, (t5)             /* AMO amoadd.d */
    lr.d    a2, (t5)                  /* LR.D */
    addi    a2, a2, 7
    sc.d    a3, a2, (t5)              /* SC.D */
    addi    t5, t1, 64
    cbo.zero 0(t5)                    /* cbo.zero */
    li      t0, (1 << 17)
    csrc    mstatus, t0               /* clear MPRV before SIG_U64 */

    SIG_U64 t3
    SIG_U64 a1
    SIG_U64 a3
    la      t1, scratch_buf
    ld      t3, 8(t1)
    SIG_U64 t3
    ld      t3, 16(t1)
    SIG_U64 t3
    ld      t3, 24(t1)
    SIG_U64 t3
    ld      t3, 32(t1)
    SIG_U64 t3
    ld      t3, 64(t1)
    SIG_U64 t3

    /* 3b. MPRV=1, MPP=S, Bare AccessFault mtval keeps bit 56 (0xFF00 -> 0x0100) */
    li      t0, (1 << 17) | (1 << 11)
    csrs    mstatus, t0
    li      t1, 0xFF00000050000004
    lw      t2, 0(t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    /* 3b2. MXR=1 disables pointer masking (Pointer Masking Spec §17.1.2.6),
     * even in Bare mode with MPRV=1, MPP=S, PMLEN=7: tagged RAM address must
     * fault with original untagged mtval instead of loading RAM.
     */
    li      t0, (1 << 19) | (1 << 17) | (1 << 11)
    csrs    mstatus, t0
    la      t1, scratch_buf
    li      t2, 0xFA00000000000000
    or      t1, t1, t2
    lw      t2, 0(t1)
    li      t0, (1 << 19) | (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    /* 3c. MPRV=1, MPP=U, Bare (PMLEN=16 -> top 16 bits zeroed) + RVV vector loads/stores */
    vsetivli t0, 4, e32, m1, ta, ma
    la      t1, rvv_src_32
    li      t2, 0xAA55000000000000
    or      t1, t1, t2
    la      t3, scratch_buf + 128
    or      t3, t3, t2

    li      t0, (3 << 11)
    csrc    mstatus, t0               /* MPP=U */
    li      t0, (1 << 17)
    csrs    mstatus, t0               /* MPRV=1 */
    vle32.v v1, (t1)
    vadd.vi v2, v1, 3
    vse32.v v2, (t3)
    /* Indexed load with base=0 and tagged 64-bit indices */
    vsetivli t0, 2, e64, m1, ta, ma
    la      t4, rvv_idx_base
    add     t4, t4, t2                /* tag base too */
    vle64.v v3, (t4)
    li      t5, 0
    vluxei64.v v4, (t5), v3           /* base=0, tagged indices in v3 */
    /* Fault-only-first load */
    vsetivli t0, 4, e32, m1, ta, ma
    vle32ff.v v5, (t1)
    csrr    a4, vl
    /* Whole-register load */
    vl1re32.v v6, (t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0

    SIG_VREG_SLOT v2
    SIG_VREG_SLOT v4
    SIG_U64 a4
    SIG_VREG_SLOT v5
    SIG_VREG_SLOT v6
    la      t3, scratch_buf + 128
    ld      t4, 0(t3)
    SIG_U64 t4
    ld      t4, 8(t3)
    SIG_U64 t4

    /* 3d. Bare MPP=U StoreAccessFault mtval (0xFF00_0000_5000_0008 -> 0x0000_0000_5000_0008) */
    li      t0, (3 << 11)
    csrc    mstatus, t0
    li      t0, (1 << 17)
    csrs    mstatus, t0
    li      t1, 0xFF00000050000008
    sd      zero, 0(t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    /* =========================================================================
     * 4. Real S-mode & U-mode Bare execution + JALR fetch NOT masked
     * ========================================================================= */
    la      t0, smode_bare_test
    csrw    mepc, t0
    li      t0, (3 << 11)
    csrc    mstatus, t0
    li      t0, (1 << 11)
    csrs    mstatus, t0               /* MPP=S */
    mret

smode_bare_test:
    la      t1, scratch_buf + 192
    li      t2, 0xFA00000000000000    /* PMLEN=7 clears top 7 bits */
    or      t1, t1, t2
    li      t3, 0xCAFEBABE12345678
    sd      t3, 0(t1)
    ld      s5, 0(t1)

    /* JALR to tagged address MUST NOT mask PC -> InstructionAccessFault with unmasked mtval */
    la      t4, smode_after_jalr
    la      t5, trap_resume_pc
    sd      t4, 0(t5)
    li      t6, 0xFE00000000000000
    or      t4, t4, t6
    jalr    ra, 0(t4)
smode_after_jalr:
    RETURN_TO_MMODE
    SIG_U64 s5
    SIG_TRAP_INFO

    /* Real U-mode Bare execution (PMLEN=16) */
    la      t0, umode_bare_test
    csrw    mepc, t0
    li      t0, (3 << 11)
    csrc    mstatus, t0               /* MPP=U */
    mret

umode_bare_test:
    la      t1, scratch_buf + 200
    li      t2, 0xBEEF000000000000    /* PMLEN=16 clears top 16 bits */
    or      t1, t1, t2
    li      t3, 0x0123456789ABCDEF
    sd      t3, 0(t1)
    ld      s5, 0(t1)
    RETURN_TO_MMODE
    SIG_U64 s5

    /* =========================================================================
     * 5. Paged Sv39 sign-extension (PMLEN=7 bit 56 & PMLEN=16 bit 47)
     * ========================================================================= */
    /* Build Sv39 1GiB mappings in sv39_pt:
     *   entry[2]   (0x0000_0000_8000_0000) -> 0x8000_0000 (V|R|W|X|U|A|D = 0xDF)
     *   entry[510] (0xFFFF_FFFF_8000_0000) -> 0x8000_0000 (V|R|W|X|U|A|D = 0xDF)
     */
    la      t0, sv39_pt
    li      t1, (0x80000000 >> 2) | 0xDF
    sd      t1, (2 * 8)(t0)
    li      t2, 510 * 8
    add     t0, t0, t2
    sd      t1, 0(t0)

    la      t0, sv39_pt
    srli    t0, t0, 12
    li      t1, (8ULL << 60)          /* Sv39 */
    or      t0, t0, t1
    csrw    satp, t0
    sfence.vma zero, zero

    /* MPRV=1, MPP=U (PMLEN=16):
     * - Positive tagged: 0x55AA_0000_8000_0000 + off -> 0x0000_0000_8000_0000 + off (bit 47 = 0)
     * - Negative tagged: 0x1234_FFFF_8000_0000 + off -> 0xFFFF_FFFF_8000_0000 + off (bit 47 = 1)
     */
    la      t1, scratch_buf + 208
    li      t2, 0x55AA000000000000
    or      t1, t1, t2

    la      t3, scratch_buf + 208
    li      t4, 0xFFFFFFFF00000000
    or      t3, t3, t4                /* 0xFFFF_FFFF_8000_... */
    li      t4, 0x0000FFFFFFFFFFFF
    and     t3, t3, t4
    li      t4, 0x1234000000000000
    or      t3, t3, t4                /* 0x1234_FFFF_8000_... */

    li      t0, (3 << 11)
    csrc    mstatus, t0               /* MPP=U */
    li      t0, (1 << 17)
    csrs    mstatus, t0               /* MPRV=1 */
    li      t5, 0x1111222233334444
    sd      t5, 0(t1)                 /* store via positive tagged ptr */
    ld      a0, 0(t3)                 /* read back via negative tagged ptr (same PA!) */
    addi    a1, a0, 1
    sd      a1, 0(t3)                 /* store via negative tagged ptr */
    ld      a2, 0(t1)                 /* read back via positive tagged ptr */
    li      t0, (1 << 17)
    csrc    mstatus, t0

    SIG_U64 a0
    SIG_U64 a2

    /* Sv39 PageFault mtval (sign-extended bit 47=1 -> 0xFFFF_8000_4000_0008) */
    li      t0, (3 << 11)
    csrc    mstatus, t0
    li      t0, (1 << 17)
    csrs    mstatus, t0
    li      t1, 0x0000800040000008
    sd      zero, 0(t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    /* Sv39 cbo.zero & RVV vle64.v PageFault mtval (sign-extended bit 56=1, MPP=S PMLEN=7) */
    li      t0, (1 << 17) | (1 << 11)
    csrs    mstatus, t0
    li      t1, 0x0100000040000010
    cbo.zero 0(t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    vsetivli t0, 1, e64, m1, ta, ma
    li      t0, (1 << 17) | (1 << 11)
    csrs    mstatus, t0
    li      t1, 0x0100000040000008
    vle64.v v1, (t1)
    li      t0, (1 << 17)
    csrc    mstatus, t0
    SIG_TRAP_INFO

    /* =========================================================================
     * 6. Paged Sv48 sign-extension (satp.MODE = 9)
     * ========================================================================= */
    la      t0, sv48_pt3
    la      t1, sv39_pt               /* reuse sv39_pt as level-2 table (entries 2 & 510!) */
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x01              /* non-leaf V=1 */
    sd      t1, 0(t0)                 /* sv48_pt3[0]   -> sv39_pt (covers 0x0000_0000_8000_0000) */
    li      t2, 511 * 8
    add     t0, t0, t2
    sd      t1, 0(t0)                 /* sv48_pt3[511] -> sv39_pt (covers 0xFFFF_FFFF_8000_0000) */

    la      t0, sv48_pt3
    srli    t0, t0, 12
    li      t1, (9ULL << 60)          /* Sv48 */
    or      t0, t0, t1
    csrw    satp, t0
    sfence.vma zero, zero

    /* Real U-mode in Sv48 with senvcfg.PMM=3 (PMLEN=16) */
    la      t0, umode_sv48_test
    csrw    mepc, t0
    li      t0, (3 << 11)
    csrc    mstatus, t0               /* MPP=U */
    mret

umode_sv48_test:
    la      t1, scratch_buf + 224
    li      t2, 0xAA00000000000000    /* bit 47 = 0 -> 0x0000_0000_8000_... */
    or      t1, t1, t2

    la      t3, scratch_buf + 224
    li      t4, 0x0000FFFFFFFFFFFF
    and     t3, t3, t4
    li      t4, 0x7777FFFF00000000    /* bit 47 = 1 -> 0xFFFF_FFFF_8000_... */
    or      t3, t3, t4

    li      t5, 0x5A5A6B6B7C7C8D8D
    sd      t5, 0(t1)
    ld      s5, 0(t3)
    RETURN_TO_MMODE
    SIG_U64 s5

    /* Clean up satp */
    csrw    satp, zero
    sfence.vma zero, zero

    RVV_DIFF_HALT_PASS

    .balign 4
rvv_diff_trap_handler:
supm_trap_handler:
    csrr    t5, mcause
    /* Check ecall from U (8) or S (9) with a7 == 0x5555 -> return to M-mode */
    li      t6, 8
    beq     t5, t6, 10f
    li      t6, 9
    beq     t5, t6, 10f
    j       11f
10:
    li      t6, 0x5555
    bne     a7, t6, 11f
    li      t6, (3 << 11)
    csrs    mstatus, t6               /* MPP = Machine */
    csrr    t5, mepc
    addi    t5, t5, 4
    csrw    mepc, t5
    mret

11:
    addi    s1, s1, 1
    mv      s2, t5                    /* mcause */
    csrr    s3, mtval                 /* mtval */
    csrr    t5, mepc
    la      t4, rvtest_entry_point
    sub     s4, t5, t4

    /* InstructionAccessFault (1) or InstructionPageFault (12) -> jump to trap_resume_pc in M-mode */
    li      t6, 1
    beq     s2, t6, 12f
    li      t6, 12
    beq     s2, t6, 12f

    /* Read faulting instruction word from physical/effective address (temporarily ensure M-mode read) */
    lhu     t4, 0(t5)
    andi    t4, t4, 3
    li      t6, 3
    beq     t4, t6, 13f
    addi    t5, t5, 2
    j       14f
13:
    addi    t5, t5, 4
    j       14f
12:
    la      t4, trap_resume_pc
    ld      t5, 0(t4)
14:
    csrw    mepc, t5
    mret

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

    .data
    .balign 4096
sv39_pt:
    .space 4096
    .balign 4096
sv48_pt3:
    .space 4096

    .balign 8
trap_resume_pc:
    .dword 0

    .balign 64
scratch_buf:
    .dword 0x1122334455667788
    .dword 0
    .dword 0
    .dword 0
    .dword 0x1000
    .dword 0, 0, 0
    /* +64: cbo.zero block */
    .dword 0xAAAAAAAAAAAAAAAA, 0xBBBBBBBBBBBBBBBB, 0, 0, 0, 0, 0, 0
    /* +128: RVV scratch & S/U scratch */
    .fill   32, 8, 0

    .balign 8
rvv_src_32:
    .word   10, 20, 30, 40, 50, 60, 70, 80

    .balign 8
rvv_idx_base:
    .dword  0xAA00000000000000 + rvv_src_32
    .dword  0x5500000000000000 + rvv_src_32 + 16

    .balign 16
    .globl begin_signature
begin_signature:
    .fill   256, 8, 0
    .globl end_signature
end_signature:
