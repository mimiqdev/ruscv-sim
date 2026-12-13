#include "rvv_diff_macros.h"

    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    RVV_DIFF_INIT

    /* 1. Unit-stride loads/stores across e8, e16, e32, e64 (unaligned base too) + tu/mu checks. */
    vsetivli t0, 8, e8, m1, tu, mu
    la      t1, pattern_a5
    vle8.v  v2, (t1)                /* pre-seed v2 with 0xA5.. */
    la      t2, mask_bits_55        /* 0b0101_0101 */
    vlm.v   v0, (t2)
    la      t1, src_bytes
    addi    t1, t1, 1               /* unaligned base (+1) */
    vsetivli t0, 6, e8, m1, tu, mu
    vle8.v  v2, (t1), v0.t          /* masked load: elems 0,2,4 updated; 1,3,5 & tail 6.. undisturbed */
    SIG_VREG_SLOT v2

    /* Masked unit-stride store into pre-seeded RAM buffer. */
    la      t3, scratch_buf
    vsetivli t0, 16, e8, m1, tu, mu
    la      t1, pattern_5a
    vle8.v  v3, (t1)
    vse8.v  v3, (t3)                /* pre-seed scratch_buf with 0x5A */
    vsetivli t0, 6, e8, m1, tu, mu
    vse8.v  v2, (t3), v0.t          /* only bytes 0, 2, 4 written */
    vsetivli t0, 16, e8, m1, tu, mu
    vle8.v  v4, (t3)
    SIG_VREG_SLOT v4

    /* e16, e32, e64 unit-stride + fractional LMUL (mf2, mf4, mf8) & LMUL=2. */
    vsetivli t0, 4, e16, mf2, tu, mu
    la      t1, src_bytes
    vle16.v v5, (t1)
    SIG_VREG_SLOT v5

    vsetivli t0, 3, e32, m1, tu, mu
    la      t1, src_words
    addi    t1, t1, 2               /* misaligned +2 for e32 */
    vle32.v v6, (t1)
    SIG_VREG_SLOT v6

    vsetivli t0, 2, e64, m1, tu, mu
    la      t1, src_dwords
    vle64.v v7, (t1)
    SIG_VREG_SLOT v7

    /* LMUL=2 load + store (v8..v9) */
    vsetivli t0, 6, e32, m2, tu, mu
    la      t1, src_words
    vle32.v v8, (t1)
    SIG_VREG_SLOT v8
    SIG_VREG_SLOT v9

    /* 2. Strided loads/stores: positive, zero, and negative stride. */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, src_words
    li      t2, 8                   /* stride = +8 bytes */
    vlse32.v v10, (t1), t2
    SIG_VREG_SLOT v10

    li      t2, 0                   /* stride = 0 (broadcast) */
    vlse32.v v11, (t1), t2
    SIG_VREG_SLOT v11

    addi    t1, t1, 28              /* point to last word src_words[7] */
    li      t2, -8                  /* stride = -8 bytes */
    vlse32.v v12, (t1), t2
    SIG_VREG_SLOT v12

    /* Strided store with negative stride into scratch_buf. */
    la      t3, scratch_buf
    vsetivli t0, 8, e32, m1, tu, mu
    vmv.v.i v13, 0
    vse32.v v13, (t3)
    vsetivli t0, 4, e32, m1, tu, mu
    addi    t3, t3, 24
    li      t2, -8
    vsse32.v v10, (t3), t2
    vsetivli t0, 8, e32, m1, tu, mu
    la      t3, scratch_buf
    vle32.v v14, (t3)
    SIG_VREG_SLOT v14

    /* 3. Indexed unordered & ordered loads/stores (mixed EEW/EMUL + duplicate index ordered store). */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, idx_u8
    vle8.v  v15, (t1)               /* index EEW=8 -> EMUL=1/4 */
    la      t1, src_bytes
    vluxei8.v v16, (t1), v15
    SIG_VREG_SLOT v16

    /* Ordered store with duplicate indices: idx = [8, 0, 8, 4], vals = [0x1111, 0x2222, 0x3333, 0x4444].
     * Duplicate index 8 must end up with later value 0x3333! */
    la      t3, scratch_buf
    vsetivli t0, 4, e32, m1, tu, mu
    vmv.v.i v13, 0
    vse32.v v13, (t3)
    la      t1, idx_dup_u16
    vle16.v v17, (t1)               /* index EEW=16 -> EMUL=1/2 */
    la      t1, vals_dup_u32
    vle32.v v18, (t1)
    vsoxei16.v v18, (t3), v17
    vle32.v v19, (t3)
    SIG_VREG_SLOT v19

    /* Widening index EEW=64 with SEW=32 (EMUL_idx = 2 -> v20..v21). */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, idx_u64
    vle64.v v20, (t1)
    la      t1, src_bytes
    vloxei64.v v22, (t1), v20
    SIG_VREG_SLOT v22

    /* 4. Mask load/store (vlm.v / vsm.v) with vl=0 (no-op) and vl=9 (2 bytes). */
    vsetivli t0, 16, e8, m1, tu, mu
    la      t1, pattern_a5
    vle8.v  v23, (t1)
    vsetivli t0, 0, e8, m1, tu, mu
    la      t1, mask_bits_55
    vlm.v   v23, (t1)               /* vl=0: v23 must stay 0xA5.. */
    SIG_VREG_SLOT v23

    vsetivli t0, 9, e8, m1, tu, mu
    la      t1, mask_bits_9
    vlm.v   v24, (t1)
    la      t3, scratch_buf
    vsetivli t0, 8, e8, m1, tu, mu
    vmv.v.i v13, 0
    vse8.v  v13, (t3)
    vsetivli t0, 9, e8, m1, tu, mu
    vsm.v   v24, (t3)               /* writes 2 bytes */
    vsetivli t0, 8, e8, m1, tu, mu
    vle8.v  v25, (t3)
    SIG_VREG_SLOT v25

    /* 5. Whole-register loads & stores (vl1re8, vl2re16, vl4re32, vs2r) including when vill==1! */
    vsetvli x0, x0, e64, mf2, tu, mu /* sets vill == 1 */
    SIG_CSR vtype
    la      t1, src_bytes
    vl1re8.v v26, (t1)              /* must succeed even with vill==1 */
    SIG_VREG_SLOT v26

    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, src_words
    vl2re32.v v28, (t1)             /* loads v28, v29 */
    vs2r.v  v28, (s0)
    addi    s0, s0, 64              /* 2 * 32-byte slot */

    /* 6. Segment loads & stores (vlseg2e16, vsseg2e16, vlseg3e32, vsseg3e32). */
    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, src_bytes
    vlseg2e16.v v10, (t1)           /* writes v10 (field 0), v11 (field 1) */
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11

    la      t3, scratch_buf
    vsetivli t0, 4, e16, m1, tu, mu
    vsseg2e16.v v10, (t3)
    vsetivli t0, 8, e16, m1, tu, mu
    vle16.v v12, (t3)
    SIG_VREG_SLOT v12

    vsetivli t0, 2, e32, m1, tu, mu
    la      t1, src_words
    vlseg3e32.v v16, (t1)           /* writes v16, v17, v18 */
    SIG_VREG_SLOT v16
    SIG_VREG_SLOT v17
    SIG_VREG_SLOT v18

    /* Strided segment load (vlsseg2e32.v) & indexed segment load/store (vluxseg2ei16/vsuxseg2ei16). */
    vsetivli t0, 2, e32, m1, tu, mu
    la      t1, src_words
    li      t2, 16                  /* stride = 16 bytes */
    vlsseg2e32.v v10, (t1), t2
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11

    la      t1, idx_dup_u16
    vle16.v v15, (t1)               /* [8, 0] */
    la      t1, src_words
    vluxseg2ei16.v v12, (t1), v15
    SIG_VREG_SLOT v12
    SIG_VREG_SLOT v13

    la      t3, scratch_buf
    vsuxseg2ei16.v v12, (t3), v15
    vsetivli t0, 6, e32, m1, tu, mu
    vle32.v v14, (t3)
    SIG_VREG_SLOT v14

    /* Whole-register 8-register load/store (vl8re8.v / vs8r.v). */
    la      t1, src_bytes
    vl8re8.v v8, (t1)
    vs8r.v  v8, (s0)
    addi    s0, s0, 256             /* 8 * 32-byte slot */

    /* 7. Explicit vstart > 0 resume for unit-stride load & store. */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, pattern_a5
    vle32.v v20, (t1)               /* pre-seed v20 with 0xA5A5A5A5 */
    csrwi   vstart, 2
    la      t1, src_words
    vle32.v v20, (t1)               /* elements 0, 1 remain 0xA5A5A5A5; 2, 3 loaded */
    SIG_CSR vstart                  /* cleared to 0 */
    SIG_VREG_SLOT v20

    /* 8. Fault-only-first (vle32ff.v):
     * (a) element 0 faults at 0x0 -> traps (mcause=5), vl unchanged, vstart=0.
     * (b) Sv39 via mstatus.MPRV=1, MPP=1 (S-mode): page 0 mapped, page 1 unmapped ->
     *     vle32ff.v starting 8 bytes before page boundary reads elem 0,1 and shortens vl=2 without trap!
     * (c) Regular vle32.v across same page boundary traps at elem 2 (vstart=2), trap handler maps page 1,
     *     resumes via mret, and finishes elem 2..3! */
    vsetivli t0, 4, e32, m1, tu, mu
    li      t1, 0
    vle32ff.v v21, (t1)             /* elem 0 faults -> trap */
    SIG_TRAP_INFO
    SIG_CSR vl
    SIG_CSR vstart

    /* Build Sv39 page tables:
     *   - Identity-map 0x8000_0000..0x801F_FFFF (2 MiB megasection, VPN[2]=2, VPN[1]=0)
     *     so S-mode can execute instructions and read/write data directly.
     *   - Map VA 0x4000_0000..0x4000_0FFF (VPN[2]=1, VPN[1]=0, VPN[0]=0) -> sv39_page0
     *     and leave VA 0x4000_1000..0x4000_1FFF (VPN[0]=1) unmapped initially! */
    la      t0, pt_l2
    la      t1, pt_l1_ram
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x1             /* V=1 (non-leaf) for VPN[2]=2 */
    sd      t1, (2 * 8)(t0)

    la      t1, pt_l1_va
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x1             /* V=1 (non-leaf) for VPN[2]=1 */
    sd      t1, (1 * 8)(t0)

    /* pt_l1_ram[0] = 2 MiB identity leaf for 0x8000_0000 */
    la      t0, pt_l1_ram
    li      t1, 1
    slli    t1, t1, 31              /* 0x00000000_80000000 (avoid RV64 sign-ext of 0x80000000) */
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0xCF            /* D=1,A=1,U=0,X=1,W=1,R=1,V=1 */
    sd      t1, 0(t0)

    /* pt_l1_va[0] -> pt_l0 */
    la      t0, pt_l1_va
    la      t1, pt_l0
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0x1
    sd      t1, 0(t0)

    /* pt_l0[0] -> sv39_page0 */
    la      t0, pt_l0
    la      t1, sv39_page0
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0xCF
    sd      t1, 0(t0)

    /* Enable Sv39 in satp (mode = 8 << 60 | pt_l2 >> 12) + sfence.vma. */
    la      t0, pt_l2
    srli    t0, t0, 12
    li      t1, 8
    slli    t1, t1, 60
    or      t0, t0, t1
    csrw    satp, t0
    sfence.vma x0, x0

    /* Pre-seed v22..v25 in M-mode before entering S-mode. */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, pattern_a5
    vle32.v v22, (t1)
    vle32.v v23, (t1)
    vle32.v v24, (t1)
    vle32.v v25, (t1)
    li      s11, 0

    /* Install M-mode trap handler for S-mode page fault & S->M ecall, then enter S-mode. */
    la      t0, rvv_v2_pf_handler
    csrw    mtvec, t0
    li      t0, (3 << 11) | (1 << 17)
    csrc    mstatus, t0             /* clear MPP and MPRV */
    li      t0, (1 << 11)
    csrs    mstatus, t0             /* MPP = 01 (S-mode) */
    la      t0, 1f
    csrw    mepc, t0
    mret

1:
    /* Now in S-mode with Sv39 active! */
    /* (b) vle32ff.v at VA 0x4000_0FF8 (2 elems in sv39_page0, 2 in unmapped page 1). */
    li      t1, 0x40000FF8
    vle32ff.v v22, (t1)             /* must NOT trap; shortens vl to 2! */
    csrr    s6, vl
    csrr    s7, vstart

    /* (c) Restore vl=4, run regular vle32.v at VA 0x4000_0FF8: traps at elem 2 (vstart=2),
     * M-mode handler captures vstart=2, maps page 1, mrets back to S-mode to finish! */
    vsetivli t0, 4, e32, m1, tu, mu
    li      t1, 0x40000FF8
    vle32.v v23, (t1)
    csrr    s8, vstart              /* 0 after resume */

    /* Return to M-mode via S-mode ecall (mcause=9). */
    ecall

rvv_v2_after_smode:
    /* Also test vlseg2e32ff.v with page 1 unmapped again: element 0 (8 bytes at 0x4000_0FF8)
     * succeeds across both fields; element 1 at 0x4000_1000 faults -> vl shortened to 1! */
    la      t0, pt_l0
    sd      x0, 8(t0)
    sfence.vma x0, x0
    li      t0, (3 << 11) | (1 << 17)
    csrc    mstatus, t0
    li      t0, (1 << 11)
    csrs    mstatus, t0
    la      t0, 2f
    csrw    mepc, t0
    mret
2:
    vsetivli t0, 4, e32, m1, tu, mu
    li      t1, 0x40000FF8
    vlseg2e32ff.v v24, (t1)         /* must NOT trap; shortens vl to 1! */
    csrr    s9, vl
    csrr    s10, vstart
    /* Exit S-mode cleanly via ecall (label 3f) */
    la      t0, rvv_v2_smode_done_target
    /* Use s11 as return PC for second ecall! */
    mv      s11, x0
    addi    s11, s11, 1
    ecall

rvv_v2_smode_done_target:
    csrw    satp, x0
    sfence.vma x0, x0
    SIG_U64 s6                      /* vl after vle32ff.v (must be 2) */
    SIG_U64 s7                      /* vstart after vle32ff.v (must be 0) */
    SIG_VREG_SLOT v22
    SIG_TRAP_INFO                   /* mcause=13 (load PF), mtval=0x40001000 */
    SIG_U64 s5                      /* vstart observed inside trap handler (must be 2!) */
    SIG_U64 s8                      /* vstart after resume (must be 0) */
    SIG_VREG_SLOT v23               /* all 4 elements across page boundary */
    SIG_U64 s9                      /* vl after vlseg2e32ff.v (must be 1) */
    SIG_U64 s10                     /* vstart after vlseg2e32ff.v (must be 0) */
    SIG_VREG_SLOT v24
    SIG_VREG_SLOT v25

    /* 9. Illegal masked indexed load (vs2 == v0) must trap. */
    la      t0, rvv_diff_trap_handler
    csrw    mtvec, t0
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, src_bytes
    vluxei8.v v24, (t1), v0, v0.t   /* illegal: vs2 == v0 when masked */
    SIG_TRAP_INFO

    RVV_DIFF_HALT_PASS

    .balign 4
rvv_v2_pf_handler:
    /* Save t0, t1, t4, t5, t6 (never clobber guest registers on resumable trap!). */
    la      sp, pf_trap_save
    sd      t0, 0(sp)
    sd      t1, 8(sp)
    sd      t4, 16(sp)
    sd      t5, 24(sp)
    sd      t6, 32(sp)

    csrr    t6, mcause
    li      t4, 9                   /* ecall from S-mode -> return to M-mode! */
    beq     t6, t4, 2f
    addi    s1, s1, 1
    mv      s2, t6
    csrr    s3, mtval
    csrr    t5, mepc
    la      t4, rvtest_entry_point
    sub     s4, t5, t4
    csrr    s5, vstart              /* capture vstart at trap time! */
    /* Map VPN[0]=1 -> sv39_page1 and sfence.vma, then restore & mret to S-mode to retry. */
    la      t0, pt_l0
    la      t1, sv39_page1
    srli    t1, t1, 12
    slli    t1, t1, 10
    ori     t1, t1, 0xCF
    sd      t1, 8(t0)
    sfence.vma x0, x0
    ld      t0, 0(sp)
    ld      t1, 8(sp)
    ld      t4, 16(sp)
    ld      t5, 24(sp)
    ld      t6, 32(sp)
    mret
2:
    li      t0, (3 << 11)
    csrs    mstatus, t0             /* set MPP = 11 (M-mode) */
    bnez    s11, 3f
    la      t0, rvv_v2_after_smode
    csrw    mepc, t0
    j       4f
3:
    la      t0, rvv_v2_smode_done_target
    csrw    mepc, t0
4:
    ld      t0, 0(sp)
    ld      t1, 8(sp)
    ld      t4, 16(sp)
    ld      t5, 24(sp)
    ld      t6, 32(sp)
    mret

RVV_DIFF_TRAP_AND_DATA

    .data
    .balign 16
pattern_a5:
    .fill   32, 1, 0xA5
pattern_5a:
    .fill   32, 1, 0x5A
mask_bits_55:
    .byte   0x55, 0x55, 0x00, 0x00
mask_bits_9:
    .byte   0xAD, 0x01, 0xFF, 0xFF
src_bytes:
    .byte   0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17
    .byte   0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f
    .byte   0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27
    .byte   0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f
    .balign 8
src_words:
    .word   0x01020304, 0x11121314, 0x21222324, 0x31323334
    .word   0x41424344, 0x51525354, 0x61626364, 0x71727374
src_dwords:
    .dword  0x0102030405060708, 0x1112131415161718
    .dword  0x2122232425262728, 0x3132333435363738
idx_u8:
    .byte   12, 3, 20, 7
    .balign 4
idx_dup_u16:
    .half   8, 0, 8, 4
vals_dup_u32:
    .word   0x11111111, 0x22222222, 0x33333333, 0x44444444
    .balign 8
idx_u64:
    .dword  0, 5, 11, 17
    .balign 16
scratch_buf:
    .fill   64, 1, 0
pf_trap_save:
    .fill   8, 8, 0

    .balign 4096
pt_l2:
    .fill   512, 8, 0
pt_l1_ram:
    .fill   512, 8, 0
pt_l1_va:
    .fill   512, 8, 0
pt_l0:
    .fill   512, 8, 0
sv39_page0:
    .fill   1022, 4, 0
    .word   0xCAFE0000, 0xCAFE0001
sv39_page1:
    .word   0xBEEF0002, 0xBEEF0003
    .fill   1022, 4, 0

    .balign 16
    .globl begin_signature
begin_signature:
    .fill   256, 8, 0
    .globl end_signature
end_signature:
