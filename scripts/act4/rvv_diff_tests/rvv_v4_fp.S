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
     * 1. Single-precision (SEW=32) arithmetic, edge cases & fflags
     * ========================================================================= */
    vsetivli t0, 8, e32, m1, tu, mu
    la      t1, fp32_a
    la      t2, fp32_b
    vle32.v v2, (t1)
    vle32.v v3, (t2)

    /* Test all 5 static frm modes? Here use RNE (frm=0), then RDN (frm=2) for +-0. */
    fsrmi   0
    CLEAR_FFLAGS
    vfadd.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    fsrmi   2                       /* RDN: +0.0 + (-0.0) = -0.0 */
    CLEAR_FFLAGS
    vfadd.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    fsrmi   0
    CLEAR_FFLAGS
    vfsub.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    la      t1, fp32_scalar
    flw     f1, 0(t1)
    CLEAR_FFLAGS
    vfrsub.vf v4, v2, f1
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfmul.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfdiv.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfrdiv.vf v4, v2, f1
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    la      t1, fp32_sqrt_in
    vle32.v v5, (t1)
    CLEAR_FFLAGS
    vfsqrt.v v4, v5
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* =========================================================================
     * 2. vfrsqrt7.v & vfrec7.v across SEW=32 and SEW=64
     * ========================================================================= */
    la      t1, fp32_est_in
    vle32.v v5, (t1)
    CLEAR_FFLAGS
    vfrsqrt7.v v4, v5
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfrec7.v v4, v5
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* vfrec7 under all 5 rounding modes (RNE=0, RTZ=1, RDN=2, RUP=3, RMM=4) on
     * subnormal-producing / overflowing / tiny negative inputs! */
    la      t1, fp32_rec7_edge
    vle32.v v5, (t1)
    li      t5, 0
1:
    fsrm    t5
    CLEAR_FFLAGS
    vfrec7.v v4, v5
    SIG_VREG_SLOT v4
    SIG_FFLAGS
    addi    t5, t5, 1
    li      t4, 5
    blt     t5, t4, 1b
    fsrmi   0

    vsetivli t0, 4, e64, m1, tu, mu
    la      t1, fp64_est_in
    vle64.v v6, (t1)
    CLEAR_FFLAGS
    vfrsqrt7.v v7, v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfrec7.v v7, v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    /* =========================================================================
     * 3. vfmin, vfmax, vfsgnj/n/x, vfclass, comparisons
     * ========================================================================= */
    vsetivli t0, 8, e32, m1, tu, mu
    la      t1, fp32_minmax_a
    la      t2, fp32_minmax_b
    vle32.v v2, (t1)
    vle32.v v3, (t2)

    CLEAR_FFLAGS
    vfmin.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfmax.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfsgnj.vv v4, v2, v3
    SIG_VREG_SLOT v4
    vfsgnjn.vv v4, v2, v3
    SIG_VREG_SLOT v4
    vfsgnjx.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS                      /* sign-inject must set 0 flags even on sNaN */

    /* vfclass.v on 10 representative f32 values (e32 m2 -> v8..v9) */
    vsetivli t0, 10, e32, m2, tu, mu
    la      t1, fp32_class10
    vle32.v v8, (t1)
    vfclass.v v10, v8
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11

    /* All 6 FP compares on 8 f32 pairs (quiet vs signaling NaN fflags!) */
    vsetivli t0, 8, e32, m1, tu, mu
    CLEAR_FFLAGS
    vmfeq.vv v12, v2, v3
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vmfne.vv v12, v2, v3
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vmflt.vv v12, v2, v3
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vmfle.vv v12, v2, v3
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    la      t1, fp32_scalar
    flw     f1, 0(t1)
    CLEAR_FFLAGS
    vmfgt.vf v12, v2, f1
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vmfge.vf v12, v2, f1
    vmv.x.s t4, v12
    andi    t4, t4, 0xFF
    SIG_U64 t4
    SIG_FFLAGS

    /* =========================================================================
     * 4. Fused Multiply-Add (all 8 variants, SEW=64 true FMA cancellation test)
     * ========================================================================= */
    vsetivli t0, 4, e64, m1, tu, mu
    la      t1, fp64_fma_a
    la      t2, fp64_fma_b
    la      t3, fp64_fma_c
    vle64.v v2, (t1)
    vle64.v v3, (t2)

    vle64.v v4, (t3)
    CLEAR_FFLAGS
    vfmacc.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    vle64.v v4, (t3)
    vfnmacc.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfmsac.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfnmsac.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfmadd.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfnmadd.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfmsub.vv v4, v2, v3
    SIG_VREG_SLOT v4

    vle64.v v4, (t3)
    vfnmsub.vv v4, v2, v3
    SIG_VREG_SLOT v4

    /* =========================================================================
     * 5. Widening FP (SEW=32 -> 64) + Non-NaN-boxed scalar check
     * ========================================================================= */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp32_widen_a
    la      t2, fp32_widen_b
    vle32.v v2, (t1)
    vle32.v v3, (t2)

    CLEAR_FFLAGS
    vfwadd.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    vfwsub.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    vfwmul.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    vfwadd.wv v6, v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    la      t1, fp64_fma_c
    vsetivli t0, 4, e64, m2, tu, mu
    vle64.v v6, (t1)
    vsetivli t0, 4, e32, m1, tu, mu
    vfwmacc.vv  v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vfwnmacc.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vfwmsac.vv  v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vfwnmsac.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    /* Unboxed f32 scalar in f2 (upper 32 bits != 0xFFFFFFFF) -> treated as canonical qNaN! */
    li      t1, 0x3f800000          /* f32 1.0, upper 32 bits = 0 (unboxed!) */
    fmv.d.x f2, t1
    CLEAR_FFLAGS
    vfadd.vf v4, v2, f2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* =========================================================================
     * 6. FP Reductions (vfred*, vfwred*, ordered cancellation, -0.0, vl=0, masked-all-off)
     * ========================================================================= */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp32_red_vals
    vle32.v v2, (t1)
    la      t1, fp32_red_seed
    vle32.v v3, (t1)

    CLEAR_FFLAGS
    vfredosum.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfredusum.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfredmin.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfredmax.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    /* Widening FP reductions (f32 -> f64): vfwredosum & vfwredusum */
    la      t1, fp64_red_seed
    vsetivli t0, 4, e64, m1, tu, mu
    vle64.v v5, (t1)
    vsetivli t0, 4, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfwredosum.vs v6, v2, v5
    vsetivli t0, 1, e64, m1, tu, mu
    vfmv.f.s f3, v6
    fmv.x.d  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    vsetivli t0, 4, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfwredusum.vs v6, v2, v5
    vsetivli t0, 1, e64, m1, tu, mu
    vfmv.f.s f3, v6
    fmv.x.d  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    /* vfredmin/vfredmax with -0.0 vs +0.0 and masked-all-off payload qNaN */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp32_red_zeros
    vle32.v v2, (t1)
    la      t1, fp32_red_pos0
    vle32.v v3, (t1)
    CLEAR_FFLAGS
    vfredmin.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    vfredmax.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    la      t1, fp32_red_qnan_seed
    vle32.v v3, (t1)
    vmv.v.i v0, 0
    CLEAR_FFLAGS
    vfredosum.vs v4, v2, v3, v0.t   /* masked all-off: preserves vs1[0] qNaN payload or canonical? */
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    la      t1, fp32_red_vals
    vle32.v v2, (t1)
    la      t1, fp32_red_seed
    vle32.v v3, (t1)

    /* Masked reduction with all mask bits 0 -> vd[0] = vs1[0] without flags */
    vsetivli t0, 4, e32, m1, tu, mu
    vmv.v.i v0, 0
    CLEAR_FFLAGS
    vfredosum.vs v4, v2, v3, v0.t
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    /* vl=0 FP reduction -> vd[0] undisturbed */
    vsetivli t0, 0, e32, m1, tu, mu
    la      t1, pattern_deadbeef
    vle32.v v4, (t1)                /* nope: vl=0! set vl=1 first to seed v4 */
    vsetivli t0, 1, e32, m1, tu, mu
    vle32.v v4, (t1)
    vsetivli t0, 0, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfredosum.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    /* =========================================================================
     * 7. FP <-> Int Conversions (vfcvt, vfwcvt, vfncvt including RTZ, ROD, NaN/Inf sat)
     * ========================================================================= */
    /* Sub-unit negative values (-0.25, -0.5, -0.75, -1.0) -> vfcvt.xu.f.v edge cases */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp32_cvt_neg_sub1
    vle32.v v2, (t1)
    CLEAR_FFLAGS
    vfcvt.xu.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS
    CLEAR_FFLAGS
    vfcvt.rtz.xu.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    la      t1, fp32_cvt_in
    vle32.v v2, (t1)
    vsetivli t0, 8, e32, m1, tu, mu

    CLEAR_FFLAGS
    vfcvt.xu.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfcvt.x.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfcvt.rtz.xu.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfcvt.rtz.x.f.v v4, v2
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    la      t1, int32_cvt_in
    vle32.v v3, (t1)
    CLEAR_FFLAGS
    vfcvt.f.xu.v v4, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfcvt.f.x.v v4, v3
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* vfwcvt f32 -> i64/u64/f64 & i32/u32 -> f64 */
    vsetivli t0, 4, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfwcvt.xu.f.v v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfwcvt.x.f.v v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfwcvt.f.f.v v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    vfwcvt.f.x.v v6, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    vfwcvt.f.xu.v v6, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    /* vfncvt f64 -> f32 (RNE & ROD), f64 -> i32/u32, i64/u64 -> f32 */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp64_narrow_in
    vle64.v v8, (t1)                /* m2: v8..v9 */

    CLEAR_FFLAGS
    vfncvt.f.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.rod.f.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.rtz.x.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.rtz.xu.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.x.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    CLEAR_FFLAGS
    vfncvt.xu.f.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    vsetivli t0, 4, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfwcvt.rtz.x.f.v v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS
    CLEAR_FFLAGS
    vfwcvt.rtz.xu.f.v v6, v2
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    SIG_FFLAGS

    la      t1, int64_narrow_in
    vsetivli t0, 4, e64, m2, tu, mu
    vle64.v v8, (t1)
    vsetivli t0, 4, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfncvt.f.x.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS
    CLEAR_FFLAGS
    vfncvt.f.xu.w v4, v8
    SIG_VREG_SLOT v4
    SIG_FFLAGS

    /* VLEN-scaled FP reduction across full VLEN (4 elems on VLEN=128, 8 elems on VLEN=256)
     * plus vfredosum.vs with vstart != 0 trapping as illegal instruction! */
    vsetvli t0, x0, e32, m1, tu, mu
    la      t1, fp32_full8
    vle32.v v2, (t1)
    la      t1, fp32_red_seed
    vle32.v v3, (t1)
    CLEAR_FFLAGS
    vfredosum.vs v4, v2, v3
    vfmv.f.s f3, v4
    fmv.x.w  t4, f3
    SIG_U64  t4
    SIG_FFLAGS

    csrwi   vstart, 1
    vfredosum.vs v4, v2, v3         /* traps because vstart != 0 */
    SIG_TRAP_INFO
    csrwi   vstart, 0

    /* =========================================================================
     * 8. vfmv.f.s (NaN-boxing), vfmv.s.f, vfslide1up/down, vfmerge, vfmv.v.f
     *    + masked-off/tail sNaN fflags isolation!
     * ========================================================================= */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, fp32_scalar
    flw     f1, 0(t1)               /* 2.5f, NaN-boxed */
    la      t1, pattern_deadbeef
    vle32.v v4, (t1)
    vfmv.s.f v4, f1
    SIG_VREG_SLOT v4
    vfmv.f.s f4, v4
    fmv.x.d  t4, f4                 /* must be 0xFFFF_FFFF_4020_0000 (NaN-boxed!) */
    SIG_U64  t4

    vfslide1up.vf v5, v2, f1
    SIG_VREG_SLOT v5
    vfslide1down.vf v5, v2, f1
    SIG_VREG_SLOT v5

    la      t1, mask_5
    vlm.v   v0, (t1)                /* bits 0, 2 active; 1, 3 masked off */
    vfmerge.vfm v5, v2, f1, v0
    SIG_VREG_SLOT v5
    vfmv.v.f v5, f1
    SIG_VREG_SLOT v5

    /* Masked-off (lane 1, 3) & tail (lane 2, 3 when vl=2) sNaN / 1/0 MUST NOT set fflags! */
    vsetivli t0, 2, e32, m1, tu, mu
    la      t1, fp32_snan_masked_a
    la      t2, fp32_snan_masked_b
    vle32.v v2, (t1)                /* lane 0 = 1.0, lane 1 = sNaN, lane 2 = 1.0, lane 3 = sNaN */
    vle32.v v3, (t2)                /* lane 0 = 2.0, lane 1 = 0.0,  lane 2 = 0.0, lane 3 = 0.0 */
    li      t1, 0x01
    vsetivli t0, 1, e8, m1, tu, mu
    vmv.s.x v0, t1                  /* only lane 0 active; lane 1 masked off; lanes 2,3 tail */
    vsetivli t0, 2, e32, m1, tu, mu
    CLEAR_FFLAGS
    vfdiv.vv v4, v2, v3, v0.t       /* only lane 0 (1.0 / 2.0 = 0.5) executes -> fflags = 0! */
    SIG_FFLAGS

    RVV_DIFF_HALT_PASS

RVV_DIFF_TRAP_AND_DATA

    .data
    .balign 16
pattern_deadbeef:
    .word   0xDEADBEEF, 0xDEADBEEF, 0xDEADBEEF, 0xDEADBEEF
mask_5:
    .byte   0x05, 0x00, 0x00, 0x00
    .balign 8
fp32_scalar:
    .word   0x40200000              /* 2.5f */
fp32_a:
    /* +0.0, 1.5, +Inf, 0.0, 1e38, 1e-38, 0x7f800001(sNaN), 0x7fc01234(qNaN) */
    .word   0x00000000, 0x3fc00000, 0x7f800000, 0x00000000
    .word   0x7f000000, 0x00800000, 0x7f800001, 0x7fc01234
fp32_b:
    /* -0.0, 2.25, +Inf, +Inf, 1e38, 1e-38, 1.0, 1.0 */
    .word   0x80000000, 0x40100000, 0x7f800000, 0x7f800000
    .word   0x7f000000, 0x00800000, 0x3f800000, 0x3f800000
fp32_sqrt_in:
    /* +0.0, -0.0, 4.0, 2.0, 0x00000001(subnorm), +Inf, -1.0, 0x7f800001(sNaN) */
    .word   0x00000000, 0x80000000, 0x40800000, 0x40000000
    .word   0x00000001, 0x7f800000, 0xbf800000, 0x7f800001
fp32_est_in:
    /* +0.0, -0.0, 1.0, 3.0, 0x00400000(subnorm), +Inf, -Inf, 0x7f800001(sNaN) */
    .word   0x00000000, 0x80000000, 0x3f800000, 0x40400000
    .word   0x00400000, 0x7f800000, 0xff800000, 0x7f800001
fp32_rec7_edge:
    /* FLT_MIN_SUBNORM, -FLT_MIN_SUBNORM, 2^-128, FLT_MAX, -FLT_MAX, 0x00800000, 0x00000003, -0x00000003 */
    .word   0x00000001, 0x80000001, 0x00200000, 0x7f7fffff
    .word   0xff7fffff, 0x00800000, 0x00000003, 0x80000003
fp64_est_in:
    .dword  0x0000000000000000, 0x8000000000000000
    .dword  0x3ff0000000000000, 0x7ff0000000000001
fp32_minmax_a:
    /* -0.0, +0.0, 0x7fc01234(qNaN), 0x7f800001(sNaN), 0x7fc00001(qNaN), -1.0, 5.0, +Inf */
    .word   0x80000000, 0x00000000, 0x7fc01234, 0x7f800001
    .word   0x7fc00001, 0xbf800000, 0x40a00000, 0x7f800000
fp32_minmax_b:
    /* +0.0, -0.0, 3.0, 3.0, 0x7fc00002(qNaN), -2.0, 2.0, -Inf */
    .word   0x00000000, 0x80000000, 0x40400000, 0x40400000
    .word   0x7fc00002, 0xc0000000, 0x40000000, 0xff800000
fp32_class10:
    .word   0xff800000, 0xbf800000, 0x80000001, 0x80000000
    .word   0x00000000, 0x00000001, 0x3f800000, 0x7f800000
    .word   0x7f800001, 0x7fc00000
fp64_fma_a:
    /* 1.0 + 2^-26, 1e200, 1.5, 0x7ff0000000000001(sNaN) */
    .dword  0x3ff0000004000000, 0x6970000000000000
    .dword  0x3ff8000000000000, 0x7ff0000000000001
fp64_fma_b:
    /* 1.0 - 2^-26, 1e200, 2.0, 1.0 */
    .dword  0x3fefffffffffffc0, 0x6970000000000000
    .dword  0x4000000000000000, 0x3ff0000000000000
fp64_fma_c:
    /* -1.0, -Inf?, -1e400->use -0x7fefffffffffffff, 3.0, 0.0 */
    .dword  0xbff0000000000000, 0xffefffffffffffff
    .dword  0x4008000000000000, 0x0000000000000000
fp32_widen_a:
    .word   0x3f800000, 0x40400000, 0xbf800000, 0x7f800001
fp32_widen_b:
    .word   0x40000000, 0xc0000000, 0x3e800000, 0x3f800000
fp32_red_vals:
    /* 1e20, 1.0, -1e20, 2.0 -> ordered vs unordered cancellation! */
    .word   0x60ad78ec, 0x3f800000, 0xe0ad78ec, 0x40000000
fp32_red_seed:
    .word   0x80000000              /* -0.0 */
fp32_red_pos0:
    .word   0x00000000              /* +0.0 */
fp32_red_zeros:
    .word   0x00000000, 0x80000000, 0x00000000, 0x00000000
fp32_red_qnan_seed:
    .word   0x7fc01234
fp32_cvt_neg_sub1:
    /* -0.25f, -0.5f, -0.75f, -1.0f */
    .word   0xbe800000, 0xbf000000, 0xbf400000, 0xbf800000
fp64_red_seed:
    .dword  0x8000000000000000      /* -0.0 */
fp32_cvt_in:
    /* 3.5, -3.5, 2.5(even tie), -0.5, 1e20(ovf), -1e20(neg ovf), +Inf, 0x7fc01234(qNaN) */
    .word   0x40600000, 0xc0600000, 0x40200000, 0xbf000000
    .word   0x60ad78ec, 0xe0ad78ec, 0x7f800000, 0x7fc01234
int32_cvt_in:
    .word   0, 1, -1, 0x7fffffff, 0x80000000, 42, -42, 0x12345678
fp64_narrow_in:
    /* 1.0 + 2^-24 + 2^-52 (tests ROD vs RNE!), 1e40 (ovf to f32), -0.0, 0x7ff0000000000001(sNaN) */
    .dword  0x3ff0000001000001, 0x483d426172c74d82
    .dword  0x8000000000000000, 0x7ff0000000000001
fp32_snan_masked_a:
    .word   0x3f800000, 0x7f800001, 0x3f800000, 0x7f800001
fp32_snan_masked_b:
    .word   0x40000000, 0x00000000, 0x00000000, 0x00000000
    .balign 8
int64_narrow_in:
    .dword  0x7fffffffffffffff, 0x8000000000000000
    .dword  0x0000000001000001, -123456789012345
fp32_full8:
    .word   0x3f800000, 0x40000000, 0x40400000, 0x40800000
    .word   0x40a00000, 0x40c00000, 0x40e00000, 0x41000000

    .balign 16
    .globl begin_signature
begin_signature:
    .fill   768, 8, 0
    .globl end_signature
end_signature:
