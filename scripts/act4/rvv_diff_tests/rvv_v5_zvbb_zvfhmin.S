#include "rvv_diff_macros.h"

.macro CLEAR_FFLAGS
    fsflags x0
.endm

.macro SIG_FFLAGS
    frflags t6
    SIG_U64 t6
.endm

    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    RVV_DIFF_INIT

    /* =========================================================================
     * 1. Zvbb single-width ops across SEW=8/16/32/64 & LMUL=mf2/m1/m2
     * ========================================================================= */
    la      t1, mask_aa55
    vsetivli t0, 16, e8, m1, tu, mu
    vlm.v   v0, (t1)

    /* --- SEW=8 --- */
    vsetivli t0, 16, e8, m1, tu, mu
    la      t1, vec8_a
    la      t2, vec8_b
    vle8.v  v2, (t1)
    vle8.v  v3, (t2)
    la      t3, pattern_a5
    vle8.v  v4, (t3)

    vandn.vv v4, v2, v3, v0.t
    SIG_VREG_SLOT v4
    li      t4, -0x55
    vandn.vx v5, v2, t4
    SIG_VREG_SLOT v5

    vbrev.v  v5, v2
    SIG_VREG_SLOT v5
    vbrev8.v v5, v2
    SIG_VREG_SLOT v5
    vrev8.v  v5, v2                  /* SEW=8: no-op */
    SIG_VREG_SLOT v5
    vclz.v   v5, v2
    SIG_VREG_SLOT v5
    vctz.v   v5, v2
    SIG_VREG_SLOT v5
    vcpop.v  v5, v2
    SIG_VREG_SLOT v5

    vrol.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    li      t4, 13                  /* 13 & 7 == 5 */
    vrol.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vror.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 35              /* 6-bit imm (>31): 35 & 7 == 3 */
    SIG_VREG_SLOT v5

    /* --- SEW=16 --- */
    vsetivli t0, 8, e16, m1, tu, mu
    la      t1, vec16_a
    la      t2, vec16_b
    vle16.v v2, (t1)
    vle16.v v3, (t2)
    la      t3, pattern_a5
    vle16.v v4, (t3)

    vandn.vv v4, v2, v3, v0.t
    SIG_VREG_SLOT v4
    li      t4, 0x1234
    vandn.vx v5, v2, t4
    SIG_VREG_SLOT v5

    vbrev.v  v5, v2
    SIG_VREG_SLOT v5
    vbrev8.v v5, v2
    SIG_VREG_SLOT v5
    vrev8.v  v5, v2
    SIG_VREG_SLOT v5
    vclz.v   v5, v2
    SIG_VREG_SLOT v5
    vctz.v   v5, v2
    SIG_VREG_SLOT v5
    vcpop.v  v5, v2
    SIG_VREG_SLOT v5

    vrol.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    li      t4, 29                  /* 29 & 15 == 13 */
    vrol.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vror.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 47              /* 6-bit imm: 47 & 15 == 15 */
    SIG_VREG_SLOT v5

    /* --- SEW=32 --- */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, vec32_a
    la      t2, vec32_b
    vle32.v v2, (t1)
    vle32.v v3, (t2)
    la      t3, pattern_a5
    vle32.v v4, (t3)

    vandn.vv v4, v2, v3, v0.t
    SIG_VREG_SLOT v4
    li      t4, 0x0F0F0F0F
    vandn.vx v5, v2, t4
    SIG_VREG_SLOT v5

    vbrev.v  v5, v2
    SIG_VREG_SLOT v5
    vbrev8.v v5, v2
    SIG_VREG_SLOT v5
    vrev8.v  v5, v2
    SIG_VREG_SLOT v5
    vclz.v   v5, v2
    SIG_VREG_SLOT v5
    vctz.v   v5, v2
    SIG_VREG_SLOT v5
    vcpop.v  v5, v2
    SIG_VREG_SLOT v5

    vrol.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    li      t4, 41                  /* 41 & 31 == 9 */
    vrol.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vror.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 63              /* 6-bit imm: 63 & 31 == 31 */
    SIG_VREG_SLOT v5

    /* --- SEW=64 (including 6-bit vror.vi > 31 and in-place vd == vs2) --- */
    vsetivli t0, 2, e64, m1, tu, mu
    la      t1, vec64_a
    la      t2, vec64_b
    vle64.v v2, (t1)
    vle64.v v3, (t2)

    vandn.vv v4, v2, v3
    SIG_VREG_SLOT v4
    li      t4, -1
    vandn.vx v4, v2, t4              /* ~(-1) == 0 -> result 0 */
    SIG_VREG_SLOT v4

    /* In-place vd == vs2 on unary & binary Zvbb */
    vmv.v.v v6, v2
    vbrev.v  v6, v6
    SIG_VREG_SLOT v6
    vmv.v.v v6, v2
    vbrev8.v v6, v6
    SIG_VREG_SLOT v6
    vmv.v.v v6, v2
    vrev8.v  v6, v6
    SIG_VREG_SLOT v6
    vclz.v   v5, v2
    SIG_VREG_SLOT v5
    vctz.v   v5, v2
    SIG_VREG_SLOT v5
    vcpop.v  v5, v2
    SIG_VREG_SLOT v5

    vrol.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    li      t4, 37
    vrol.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vror.vx  v5, v2, t4
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 0
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 33              /* bit 26 = 1, uimm5 = 1 */
    SIG_VREG_SLOT v5
    vror.vi  v5, v2, 63              /* bit 26 = 1, uimm5 = 31 */
    SIG_VREG_SLOT v5

    /* Fractional LMUL=mf2 & LMUL=m2 */
    vsetivli t0, 4, e16, mf2, tu, mu
    la      t1, vec16_a
    la      t2, vec16_b
    vle16.v v2, (t1)
    vle16.v v3, (t2)
    vror.vi  v4, v2, 7
    SIG_VREG_SLOT v4

    vsetivli t0, 8, e32, m2, tu, mu
    la      t1, vec32_m2_a
    la      t2, vec32_m2_b
    vle32.v v8, (t1)
    vle32.v v10, (t2)
    vrol.vv  v12, v8, v10
    SIG_VREG_SLOT v12
    SIG_VREG_SLOT v13

    /* =========================================================================
     * 2. Zvbb widening vwsll.{vv,vx,vi} across SEW=8/16/32 + overlap + VLEN
     * ========================================================================= */
    /* SEW=8 -> 16, LMUL=mf2 -> EMUL=m1 (4 elems) */
    vsetivli t0, 4, e8, mf2, tu, mu
    la      t1, vec8_a
    la      t2, vec8_shamt
    vle8.v  v2, (t1)
    vle8.v  v3, (t2)
    vwsll.vv v4, v2, v3
    SIG_VREG_SLOT v4
    li      t4, 15                  /* 15 & 15 == 15 */
    vwsll.vx v4, v2, t4
    SIG_VREG_SLOT v4
    vwsll.vi v4, v2, 25              /* 25 & 15 == 9 (> SEW=8, < 2*SEW=16) */
    SIG_VREG_SLOT v4

    /* SEW=16 -> 32, LMUL=m1 -> EMUL=m2 (4 elems) + masked v0.t + highest-part overlap */
    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, vec16_a
    la      t2, vec16_shamt
    vle16.v v2, (t1)
    vle16.v v3, (t2)
    la      t3, pattern_a5
    vle32.v v4, (t3)
    vle32.v v5, (t3)
    vwsll.vv v4, v2, v3, v0.t
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5

    li      t4, 21                  /* > SEW=16 */
    vwsll.vx v4, v2, t4
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5

    vwsll.vi v4, v2, 31              /* uimm=31 */
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5

    /* Legal highest-part widening overlap: vd=v6 (v6..v7), vs2=v7 at e16, m1 */
    vle16.v v7, (t1)
    vwsll.vi v6, v7, 17
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    /* SEW=32 -> 64, LMUL=m1 -> EMUL=m2 (2 elems) */
    vsetivli t0, 2, e32, m1, tu, mu
    la      t1, vec32_a
    la      t2, vec32_shamt
    vle32.v v2, (t1)
    vle32.v v3, (t2)
    vwsll.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    li      t4, 63                  /* 63 & 63 == 63 */
    vwsll.vx v4, v2, t4
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    vwsll.vi v4, v2, 31
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5

    /* VLEN-scaled full-VLMAX Zvbb (covers upper lanes [128..255] on VLEN=256!) */
    vsetvli t0, x0, e16, m1, tu, mu
    la      t1, vec16_full16
    vle16.v v2, (t1)
    vbrev.v  v4, v2
    SIG_VREG_SLOT v4
    vwsll.vi v6, v2, 19
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    /* Non-zero vstart (mid-vector & vstart >= vl) on Zvbb */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t3, pattern_a5
    vle32.v v4, (t3)
    la      t1, vec32_a
    vle32.v v2, (t1)
    csrwi   vstart, 2
    vrev8.v v4, v2
    SIG_CSR vstart                  /* reset to 0 */
    SIG_VREG_SLOT v4

    vle32.v v4, (t3)
    csrwi   vstart, 4                /* vstart == vl: no elements modified */
    vbrev.v v4, v2
    SIG_CSR vstart
    SIG_VREG_SLOT v4

    /* =========================================================================
     * 3. Zvfhmin: vfwcvt.f.f.v (FP16 -> FP32) & vfncvt.f.f.w (FP32 -> FP16)
     * ========================================================================= */
    /* --- vfwcvt.f.f.v at SEW=16, LMUL=m1 (8 elems: normals, subnormals, +-0, +-Inf, qNaN, sNaN) --- */
    fsrmi   0
    vsetivli t0, 8, e16, m1, tu, mu
    la      t1, fp16_in
    vle16.v v2, (t1)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    SIG_FFLAGS

    /* vfwcvt.f.f.v with only qNaN/normals/subnormals -> fflags == 0 */
    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, fp16_clean
    vle16.v v2, (t1)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    SIG_FFLAGS

    /* vfwcvt.f.f.v masked v0.t: lane 1 & tail lanes 2,3 contain sNaN -> must NOT raise NV! */
    vsetivli t0, 2, e16, m1, tu, mu
    la      t1, fp16_snan_masked
    vle16.v v2, (t1)
    li      t1, 0x01
    vsetivli t0, 1, e8, m1, tu, mu
    vmv.s.x v0, t1                  /* only lane 0 active */
    vsetivli t0, 2, e16, m1, tu, mu
    la      t3, pattern_a5
    vle32.v v4, (t3)
    vle32.v v5, (t3)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v4, v2, v0.t
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    SIG_FFLAGS

    /* vfwcvt.f.f.v fractional LMUL=mf2 & highest-part overlap (vd=v6, vs2=v7 at m1) */
    vsetivli t0, 4, e16, mf2, tu, mu
    la      t1, fp16_clean
    vle16.v v2, (t1)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, fp16_clean
    vle16.v v7, (t1)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v6, v7
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    /* --- vfncvt.f.f.w at SEW=16, LMUL=m1 across all 5 rounding modes (frm = 0..4) --- */
    vsetivli t0, 8, e32, m2, tu, mu
    la      t1, fp32_to_f16_edge
    vle32.v v8, (t1)
    vsetivli t0, 8, e16, m1, tu, mu
    li      t5, 0
1:
    fsrm    t5
    CLEAR_FFLAGS
    vfncvt.f.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS
    addi    t5, t5, 1
    li      t4, 5
    blt     t5, t4, 1b

    /* vfncvt.f.f.w second batch (tininess-after-rounding, subnormals, +-0, +-Inf, qNaN, sNaN) */
    vsetivli t0, 8, e32, m2, tu, mu
    la      t1, fp32_to_f16_special
    vle32.v v8, (t1)
    vsetivli t0, 8, e16, m1, tu, mu
    li      t5, 0
2:
    fsrm    t5
    CLEAR_FFLAGS
    vfncvt.f.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS
    addi    t5, t5, 1
    li      t4, 5
    blt     t5, t4, 2b
    fsrmi   0

    /* vfncvt.f.f.w masked v0.t: masked-off & tail sNaN/overflow must NOT raise flags */
    vsetivli t0, 4, e32, m2, tu, mu
    la      t1, fp32_to_f16_masked
    vle32.v v8, (t1)
    li      t1, 0x01
    vsetivli t0, 1, e8, m1, tu, mu
    vmv.s.x v0, t1
    vsetivli t0, 2, e16, m1, tu, mu
    la      t3, pattern_a5
    vle16.v v4, (t3)
    CLEAR_FFLAGS
    vfncvt.f.f.w v4, v8, v0.t
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* vfncvt.f.f.w lowest-part overlap (vd=v8, vs2=v8 at e16, m1) + vstart != 0 */
    vsetivli t0, 4, e16, m1, tu, mu
    CLEAR_FFLAGS
    vfncvt.f.f.w v8, v8
    SIG_VREG_SLOT v8
    SIG_FFLAGS

    vsetivli t0, 4, e32, m2, tu, mu
    la      t1, fp32_to_f16_special
    vle32.v v8, (t1)
    vsetivli t0, 4, e16, m1, tu, mu
    la      t3, pattern_a5
    vle16.v v4, (t3)
    csrwi   vstart, 2
    CLEAR_FFLAGS
    vfncvt.f.f.w v4, v8
    SIG_CSR vstart
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* VLEN-scaled full-VLMAX Zvfhmin (8 elems on VLEN=128, 16 elems on VLEN=256!) */
    vsetvli t0, x0, e16, m1, tu, mu
    la      t1, fp16_full16
    vle16.v v2, (t1)
    CLEAR_FFLAGS
    vfwcvt.f.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_VREG_SLOT v5
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.f.f.w v6, v4
    SIG_VREG_SLOT v6
    SIG_FFLAGS

    /* =========================================================================
     * 4. Illegal-instruction traps (Zvbb + Zvfhmin legality & gating)
     * ========================================================================= */
    /* Zvbb: vwsll at SEW=64 (illegal: 2*SEW > ELEN=64) */
    vsetivli t0, 2, e64, m1, tu, mu
    vwsll.vv v4, v2, v3
    SIG_TRAP_INFO

    /* Zvbb: vwsll at LMUL=8 (illegal: 2*LMUL > 8) */
    vsetivli t0, 4, e16, m8, tu, mu
    vwsll.vv v8, v16, v24
    SIG_TRAP_INFO

    /* Zvbb: vwsll invalid lowest-part overlap (vd=v2, vs2=v2 at LMUL=1) */
    vsetivli t0, 4, e16, m1, tu, mu
    vwsll.vv v2, v2, v4
    SIG_TRAP_INFO

    /* Zvbb: masked op with vd=v0 and widening op with vd overlapping vs1 (lowest part) */
    vandn.vv v0, v2, v3, v0.t
    SIG_TRAP_INFO
    vwsll.vv v2, v4, v2
    SIG_TRAP_INFO

    /* Zvfhmin: vfncvt.f.f.w with reserved frm=5 */
    fsrmi   5
    vfncvt.f.f.w v4, v8
    SIG_TRAP_INFO
    fsrmi   0

    /* Zvfhmin: non-Zvfhmin FP ops at SEW=16 MUST still trap (no Zvfh)! */
    vfadd.vv v4, v2, v3
    SIG_TRAP_INFO
    vfwadd.vv v4, v2, v3
    SIG_TRAP_INFO

    /* Zvfhmin: vfwcvt.f.f.v at LMUL=8 traps */
    vsetivli t0, 4, e16, m8, tu, mu
    vfwcvt.f.f.v v8, v16
    SIG_TRAP_INFO

    /* Zvfhmin: vfncvt.f.f.w invalid overlap (vd=v9, vs2=v8 at LMUL=1) */
    vsetivli t0, 4, e16, m1, tu, mu
    vfncvt.f.f.w v9, v8
    SIG_TRAP_INFO

    /* Zvfhmin: mstatus.FS == Off traps */
    li      t0, (3 << 13)
    csrc    mstatus, t0
    vfwcvt.f.f.v v4, v2
    SIG_TRAP_INFO

    RVV_DIFF_HALT_PASS

RVV_DIFF_TRAP_AND_DATA

    .data
    .balign 16
pattern_a5:
    .word   0xA5A5A5A5, 0xA5A5A5A5, 0xA5A5A5A5, 0xA5A5A5A5
    .word   0xA5A5A5A5, 0xA5A5A5A5, 0xA5A5A5A5, 0xA5A5A5A5
mask_aa55:
    .byte   0x55, 0xAA, 0x55, 0xAA
    .balign 8
vec8_a:
    .byte   0x00, 0x01, 0x80, 0xFF, 0x5A, 0xA5, 0x0F, 0xF0
    .byte   0x12, 0x34, 0x7E, 0x81, 0x40, 0x02, 0xAA, 0x55
vec8_b:
    .byte   0xFF, 0x00, 0x01, 0x07, 0x08, 0x09, 0x1F, 0x03
    .byte   0x04, 0x05, 0x06, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E
vec8_shamt:
    .byte   0, 1, 7, 8, 9, 15, 16, 31
    .byte   2, 4, 6, 10, 12, 14, 17, 255
    .balign 8
vec16_a:
    .half   0x0000, 0x0001, 0x8000, 0xFFFF, 0x1234, 0xABCD, 0x00FF, 0xFF00
vec16_b:
    .half   0x0000, 0x000F, 0x0010, 0x001F, 0x0021, 0xF0F0, 0x5555, 0xAAAA
vec16_shamt:
    .half   0, 1, 15, 16, 17, 31, 32, 65
vec16_full16:
    .half   0x0001, 0x0002, 0x0004, 0x0008, 0x0010, 0x0020, 0x0040, 0x0080
    .half   0x0100, 0x0200, 0x0400, 0x0800, 0x1234, 0x5678, 0x9ABC, 0xDEF0
    .balign 8
vec32_a:
    .word   0x00000000, 0x00000001, 0x80000000, 0xFFFFFFFF
vec32_b:
    .word   0x00000005, 0x0000001F, 0x00000023, 0x12345678
vec32_shamt:
    .word   0, 31, 32, 63
vec32_m2_a:
    .word   0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF00
    .word   0x00000001, 0x80000000, 0x12345678, 0xFEDCBA98
vec32_m2_b:
    .word   1, 4, 8, 12, 16, 20, 24, 31
    .balign 8
vec64_a:
    .dword  0x0000000000000000, 0x0123456789ABCDEF
vec64_b:
    .dword  0x000000000000003F, 0xFEDCBA9876543221
    .balign 8
fp16_in:
    /* +0.0, -0.0, +1.0, -1.0, max_normal(65504), min_subnorm, +Inf, sNaN */
    .half   0x0000, 0x8000, 0x3C00, 0xBC00, 0x7BFF, 0x0001, 0x7C00, 0x7C01
fp16_clean:
    /* max_subnorm, -min_subnorm, -Inf, qNaN(0x7FFF) */
    .half   0x03FF, 0x8001, 0xFC00, 0x7FFF
fp16_snan_masked:
    /* lane0=1.5, lane1=sNaN, lane2=-2.0, lane3=sNaN */
    .half   0x3E00, 0x7C01, 0xC000, 0xFC01
fp16_full16:
    .half   0x0000, 0x8000, 0x0001, 0x03FF, 0x0400, 0x3C00, 0x3E00, 0x4000
    .half   0xBC00, 0x7BFF, 0xFBFF, 0x7C00, 0xFC00, 0x7E00, 0x7C01, 0xFC01
    .balign 8
fp32_to_f16_edge:
    /* 1.50097656(tie), -1.50097656, 1.50048828(above/below), 65504.0, 65520.0(ovf), -65520.0, 1e10, -1e10 */
    .word   0x3FC02000, 0xBFC02000, 0x3FC01000, 0x477FE000
    .word   0x477FF000, 0xC77FF000, 0x501502F9, 0xD01502F9
fp32_to_f16_special:
    /* tininess-after-rounding: 0x387FC000, 0x387FE000, 0x387FF000, 0x00000001(tiny), +0.0, -0.0, 0x7FC01234(qNaN), 0x7F800001(sNaN) */
    .word   0x387FC000, 0x387FE000, 0x387FF000, 0x00000001
    .word   0x00000000, 0x80000000, 0x7FC01234, 0x7F800001
fp32_to_f16_masked:
    /* lane0=2.5, lane1=sNaN, lane2=1e10(ovf), lane3=sNaN */
    .word   0x40200000, 0x7F800001, 0x501502F9, 0xFF800001

    .balign 16
    .globl begin_signature
begin_signature:
    .fill   2048, 8, 0
    .globl end_signature
end_signature:
