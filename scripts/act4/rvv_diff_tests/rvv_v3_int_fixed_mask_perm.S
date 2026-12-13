#include "rvv_diff_macros.h"

/* Helper: run one fixed-point rounding test across all 4 vxrm modes (0..3).
 * Note: clears vxsat before each run and records (result_vreg, vxsat) per mode. */
    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    RVV_DIFF_INIT

    /* =========================================================================
     * 1. Integer Single-Width ALU (vadd, vsub, vrsub, vmin/u, vmax/u, vand/or/xor)
     * ========================================================================= */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, vec_i32_a
    la      t2, vec_i32_b
    vle32.v v2, (t1)
    vle32.v v3, (t2)
    la      t1, pattern_a5
    vle32.v v4, (t1)                /* sentinel for tu, mu check */
    la      t1, mask_5
    vlm.v   v0, (t1)                /* 0b0101 -> active elems 0, 2 */

    vadd.vv v4, v2, v3, v0.t
    SIG_VREG_SLOT v4
    vadd.vx v5, v2, t0
    SIG_VREG_SLOT v5
    vadd.vi v5, v2, -5
    SIG_VREG_SLOT v5

    vsub.vv v5, v2, v3
    SIG_VREG_SLOT v5
    li      t3, 100
    vsub.vx v5, v2, t3
    SIG_VREG_SLOT v5
    vrsub.vx v5, v2, t3
    SIG_VREG_SLOT v5
    vrsub.vi v5, v2, -16
    SIG_VREG_SLOT v5

    vminu.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vmin.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vmaxu.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vmax.vv v5, v2, v3
    SIG_VREG_SLOT v5

    vand.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vor.vi  v5, v2, 0x0f
    SIG_VREG_SLOT v5
    vxor.vi v5, v2, -1
    SIG_VREG_SLOT v5

    /* =========================================================================
     * 2. Multiply, Divide, Remainder (including div-by-0 & signed MIN/-1 edge cases)
     * ========================================================================= */
    vmul.vv   v5, v2, v3
    SIG_VREG_SLOT v5
    vmulh.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vmulhu.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vmulhsu.vv v5, v2, v3
    SIG_VREG_SLOT v5

    vdivu.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vdiv.vv  v5, v2, v3
    SIG_VREG_SLOT v5
    vremu.vv v5, v2, v3
    SIG_VREG_SLOT v5
    vrem.vv  v5, v2, v3
    SIG_VREG_SLOT v5

    /* =========================================================================
     * 3. Widening Add/Sub/Mul & MACC/NMSAC/MADD/NMSUB + Widening MACC
     * ========================================================================= */
    vsetivli t0, 2, e32, m1, tu, mu
    vwaddu.vv v6, v2, v3            /* writes e64 m2 (v6..v7) */
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwadd.vv  v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwsubu.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwsub.vv  v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwadd.wv  v6, v6, v2            /* .wv form */
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwsub.wv  v6, v6, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    vwmulu.vv  v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwmulsu.vv v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7
    vwmul.vv   v6, v2, v3
    SIG_VREG_SLOT v6
    SIG_VREG_SLOT v7

    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, vec_i32_c
    vle32.v v8, (t1)
    vmacc.vv  v8, v2, v3
    SIG_VREG_SLOT v8
    vnmsac.vv v8, v2, v3
    SIG_VREG_SLOT v8
    vmadd.vv  v8, v2, v3
    SIG_VREG_SLOT v8
    vnmsub.vv v8, v2, v3
    SIG_VREG_SLOT v8

    vsetivli t0, 2, e32, m1, tu, mu
    vmv.v.i v10, 0
    vwmaccu.vv  v10, v2, v3
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11
    vwmacc.vv   v10, v2, v3
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11
    vwmaccsu.vv v10, v2, v3
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11
    li      t3, -3
    vwmaccus.vx v10, t3, v2
    SIG_VREG_SLOT v10
    SIG_VREG_SLOT v11

    /* =========================================================================
     * 4. Carry/Borrow, Shifts, Narrowing, Sign/Zero Ext, Merge/Move, Compares
     * ========================================================================= */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, mask_5
    vlm.v   v0, (t1)
    vadc.vvm  v5, v2, v3, v0
    SIG_VREG_SLOT v5
    vmadc.vvm v12, v2, v3, v0
    vmv.x.s t4, v12
    andi    t4, t4, 0xF             /* mask 4 active bits */
    SIG_U64 t4
    vmadc.vv  v12, v2, v3           /* unmasked carry-out */
    vmv.x.s t4, v12
    andi    t4, t4, 0xF
    SIG_U64 t4

    vsbc.vvm  v5, v2, v3, v0
    SIG_VREG_SLOT v5
    vmsbc.vvm v12, v2, v3, v0
    vmv.x.s t4, v12
    andi    t4, t4, 0xF
    SIG_U64 t4
    vmsbc.vv  v12, v2, v3
    vmv.x.s t4, v12
    andi    t4, t4, 0xF
    SIG_U64 t4

    /* Shifts (including shift amount >= SEW masked to SEW-1) & narrowing shifts */
    la      t1, vec_shamt32
    vle32.v v9, (t1)
    vsll.vv v5, v2, v9
    SIG_VREG_SLOT v5
    vsrl.vv v5, v2, v9
    SIG_VREG_SLOT v5
    vsra.vv v5, v2, v9
    SIG_VREG_SLOT v5
    vsra.vi v5, v2, 31
    SIG_VREG_SLOT v5

    vsetivli t0, 2, e32, m1, tu, mu
    vnsrl.wv v5, v6, v9
    SIG_VREG_SLOT v5
    vnsra.wv v5, v6, v9
    SIG_VREG_SLOT v5

    /* vzext / vsext (vf2, vf4) */
    vsetivli t0, 4, e32, m1, tu, mu
    la      t1, src_bytes16
    vle8.v  v13, (t1)
    vzext.vf2 v14, v13
    SIG_VREG_SLOT v14
    vsext.vf2 v14, v13
    SIG_VREG_SLOT v14
    vzext.vf4 v14, v13
    SIG_VREG_SLOT v14
    vsext.vf4 v14, v13
    SIG_VREG_SLOT v14

    /* vmerge & vmv & all 8 integer compares */
    vmerge.vvm v14, v2, v3, v0
    SIG_VREG_SLOT v14
    li      t3, 0x12345678
    vmerge.vxm v14, v2, t3, v0
    SIG_VREG_SLOT v14
    vmerge.vim v14, v2, -7, v0
    SIG_VREG_SLOT v14
    vmv.v.x v14, t3
    SIG_VREG_SLOT v14
    vmv.v.i v14, -13
    SIG_VREG_SLOT v14

    vmseq.vv  v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsne.vv  v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsltu.vv v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmslt.vv  v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsleu.vv v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsle.vv  v12, v2, v3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsgtu.vx v12, v2, t3
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4
    vmsgt.vi  v12, v2, -1
    vmv.x.s   t4, v12
    andi      t4, t4, 0xF
    SIG_U64   t4

    /* =========================================================================
     * 5. Fixed-Point Saturating & Averaging & Scaling & Clip across ALL 4 vxrm modes!
     * ========================================================================= */
    vsetivli t0, 8, e8, m1, tu, mu
    la      t1, fx_i8_a
    la      t2, fx_i8_b
    vle8.v  v2, (t1)
    vle8.v  v3, (t2)

    /* Non-saturating add does NOT set vxsat; saturating add sets sticky vxsat=1. */
    csrwi   vxsat, 0
    vsaddu.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    csrwi   vxsat, 0
    vsadd.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    /* Verify vxsat stays sticky across non-saturating op! */
    li      t3, 0
    vsaddu.vx v5, v2, t3            /* 0 saturation, vxsat must STAY 1 */
    SIG_CSR vxsat

    csrwi   vxsat, 0
    vssubu.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    csrwi   vxsat, 0
    vssub.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    /* Loop over vxrm = 0 (RNU), 1 (RNE), 2 (RDN), 3 (ROD) for vaadd*, vasub*, vsmul, vssrl, vssra, vnclip* */
    la      t1, fx_i8_shamt
    vle8.v  v6, (t1)
    la      t1, fx_i16_wide
    vsetivli t0, 4, e16, m1, tu, mu
    vle16.v v7, (t1)                /* 4 x i16 wide values for vnclipu/vnclip */
    la      t1, fx_i8_clip_sh
    vsetivli t0, 4, e8, m1, tu, mu
    vle8.v  v8, (t1)

    li      t5, 0                   /* t5 = vxrm in 0..3 */
1:
    csrw    vxrm, t5
    vsetivli t0, 8, e8, m1, tu, mu

    vaaddu.vv v4, v2, v3
    SIG_VREG_SLOT v4
    vaadd.vv  v4, v2, v3
    SIG_VREG_SLOT v4
    vasubu.vv v4, v2, v3
    SIG_VREG_SLOT v4
    vasub.vv  v4, v2, v3
    SIG_VREG_SLOT v4

    csrwi   vxsat, 0
    vsmul.vv v4, v2, v3
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    vssrl.vv v4, v2, v6
    SIG_VREG_SLOT v4
    vssra.vv v4, v2, v6
    SIG_VREG_SLOT v4

    vsetivli t0, 4, e8, m1, tu, mu
    csrwi   vxsat, 0
    vnclipu.wv v4, v7, v8
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    csrwi   vxsat, 0
    vnclip.wv v4, v7, v8
    SIG_VREG_SLOT v4
    SIG_CSR vxsat

    addi    t5, t5, 1
    li      t4, 4
    blt     t5, t4, 1b

    /* =========================================================================
     * 6. Mask Logicals, vcpop.m, vfirst.m, vmsbf/vmsif/vmsof, viota.m, vid.v
     * ========================================================================= */
    vsetivli t0, 8, e8, m1, tu, mu
    la      t1, mask_pair
    vlm.v   v1, (t1)                /* byte 0 = 0xB5 */
    addi    t1, t1, 1
    vlm.v   v2, (t1)                /* byte 0 = 0x6C */
    la      t1, mask_5
    vlm.v   v0, (t1)                /* 0x05 */

    vmand.mm  v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmnand.mm v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmandn.mm v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmxor.mm  v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmor.mm   v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmnor.mm  v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmorn.mm  v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmxnor.mm v3, v1, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4

    vcpop.m t4, v1
    SIG_U64 t4
    vcpop.m t4, v1, v0.t
    SIG_U64 t4
    vfirst.m t4, v2
    SIG_U64 t4
    vmv.v.i v4, 0
    vfirst.m t4, v4                 /* all-zero -> -1 */
    SIG_U64 t4

    vmsbf.m v3, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmsif.m v3, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4
    vmsof.m v3, v2
    vmv.x.s t4, v3
    andi    t4, t4, 0xFF
    SIG_U64 t4

    la      t1, pattern_a5
    vle8.v  v4, (t1)
    viota.m v4, v1, v0.t
    SIG_VREG_SLOT v4

    la      t1, pattern_a5
    vle8.v  v4, (t1)
    vid.v   v4, v0.t
    SIG_VREG_SLOT v4

    /* =========================================================================
     * 7. Integer Reductions (single & widening, unmasked, masked, vl=0)
     * ========================================================================= */
    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, red_i16_vals
    vle16.v v2, (t1)
    la      t1, red_i16_seed
    vle16.v v3, (t1)
    la      t1, mask_5
    vlm.v   v0, (t1)

    vredsum.vs  v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredand.vs  v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredor.vs   v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredxor.vs  v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredminu.vs v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredmin.vs  v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredmaxu.vs v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4
    vredmax.vs  v4, v2, v3
    vmv.x.s     t4, v4
    SIG_U64     t4

    /* Masked reduction with vd==v0 (legal per RVV 1.0 §5.3!) */
    vredsum.vs  v0, v2, v3, v0.t
    vmv.x.s     t4, v0
    SIG_U64     t4

    /* Widening reductions */
    la      t1, red_i32_seed
    vsetivli t0, 4, e32, m1, tu, mu
    vle32.v v5, (t1)
    vsetivli t0, 4, e16, m1, tu, mu
    vwredsumu.vs v6, v2, v5
    vsetivli t0, 1, e32, m1, tu, mu
    vmv.x.s     t4, v6
    SIG_U64     t4
    vsetivli t0, 4, e16, m1, tu, mu
    vwredsum.vs v6, v2, v5
    vsetivli t0, 1, e32, m1, tu, mu
    vmv.x.s     t4, v6
    SIG_U64     t4

    /* vl=0 reduction no-op (v4[0] stays 0x1234) */
    vsetivli t0, 0, e16, m1, tu, mu
    li      t3, 0x1234
    vmv.s.x v4, t3                  /* vl=0: vmv.s.x also no-op! */
    SIG_VREG_SLOT v4
    vredsum.vs v4, v2, v3
    vmv.x.s t4, v4
    SIG_U64 t4

    /* =========================================================================
     * 8. Permutations: vmv.x.s/s.x, slides, vrgather, vrgatherei16, vcompress, vmvNr.v
     * ========================================================================= */
    vsetivli t0, 4, e16, m1, tu, mu
    la      t1, pattern_a5
    vle16.v v4, (t1)
    li      t3, -1234
    vmv.s.x v4, t3                  /* writes elem 0, keeps 1.. undisturbed */
    SIG_VREG_SLOT v4
    vmv.x.s t4, v4                  /* sign-extended to 64-bit */
    SIG_U64 t4

    vsetivli t0, 6, e16, m1, tu, mu
    la      t1, perm_src16
    vle16.v v2, (t1)
    la      t1, pattern_a5
    vle16.v v4, (t1)
    vslideup.vi v4, v2, 2           /* 0..1 undisturbed (0xA5A5), 2..5 = v2[0..3] */
    SIG_VREG_SLOT v4

    vslidedown.vi v4, v2, 2         /* 0..3 = v2[2..5], 4..5 = 0 */
    SIG_VREG_SLOT v4

    li      t3, 0x7777
    vslide1up.vx v4, v2, t3
    SIG_VREG_SLOT v4
    vslide1down.vx v4, v2, t3
    SIG_VREG_SLOT v4

    /* vrgather.vv/.vx/.vi + vrgatherei16.vv (with out-of-bounds index -> 0) */
    la      t1, gather_idx16
    vle16.v v5, (t1)
    vrgather.vv v4, v2, v5
    SIG_VREG_SLOT v4
    li      t3, 3
    vrgather.vx v4, v2, t3
    SIG_VREG_SLOT v4
    vrgather.vi v4, v2, 10          /* >= VLMAX -> 0 */
    SIG_VREG_SLOT v4

    vsetivli t0, 6, e8, m1, tu, mu
    la      t1, src_bytes16
    vle8.v  v2, (t1)
    vrgatherei16.vv v4, v2, v5
    SIG_VREG_SLOT v4

    /* vcompress.vm (store only active count elements via vse16.v!) */
    vsetivli t0, 6, e16, m1, tu, mu
    la      t1, perm_src16
    vle16.v v2, (t1)
    la      t1, mask_compress
    vlm.v   v0, (t1)                /* 0b10_0110 -> 3 elements */
    vcompress.vm v4, v2, v0
    vcpop.m t1, v0
    vsetvli x0, t1, e16, m1, ta, ma
    SIG_VREG_E16_SLOT v4

    /* vslideup with offset >= vl must leave vd untouched! */
    vsetivli t0, 3, e16, m1, tu, mu
    la      t1, pattern_a5
    vle16.v v4, (t1)
    li      t3, 5
    vslideup.vx v4, v2, t3
    SIG_VREG_SLOT v4

    /* vmv.s.x / vmv.x.s at SEW=8 and SEW=64. */
    vsetivli t0, 4, e8, m1, tu, mu
    li      t3, 0xAB
    vmv.s.x v4, t3
    vmv.x.s t4, v4                  /* sign-extended -85 = 0xFFFFFFFFFFFFFFAB */
    SIG_U64 t4
    vsetivli t0, 2, e64, m1, tu, mu
    li      t3, 0x12345678
    vmv.s.x v4, t3
    vmv.x.s t4, v4
    SIG_U64 t4

    /* Whole-register move vmv1r.v / vmv2r.v even when vill == 1! */
    vsetvli x0, x0, e64, mf2, tu, mu
    vmv2r.v v16, v2                 /* copies v2..v3 -> v16..v17 with vill==1 */
    SIG_VREG_SLOT v16
    SIG_VREG_SLOT v17

    /* VLEN-scaled full-register operations (tests bits [128..255] on VLEN=256!):
     * avl = VLMAX at e8, m1 -> vl=16 on VLEN=128, vl=32 on VLEN=256. */
    vsetvli t0, x0, e8, m1, tu, mu
    vid.v   v20
    SIG_VREG_SLOT v20
    la      t1, mask_32
    vlm.v   v0, (t1)                /* 4 bytes = 32 mask bits */
    vcpop.m t4, v0
    SIG_U64 t4
    vfirst.m t4, v0
    SIG_U64 t4
    viota.m v21, v0
    SIG_VREG_SLOT v21
    vslidedown.vi v22, v20, 9       /* crosses 128-bit lane on VLEN=256! */
    SIG_VREG_SLOT v22
    vslideup.vi v23, v20, 17        /* writes into upper half on VLEN=256; no-op on VLEN=128! */
    SIG_VREG_SLOT v23
    vcompress.vm v24, v20, v0
    vcpop.m t1, v0
    vsetvli x0, t1, e8, m1, ta, ma
    SIG_VREG_E8_SLOT v24

    /* vstart != 0 illegal instruction traps for vcpop.m, vredsum.vs, vcompress.vm */
    vsetvli t0, x0, e16, m1, tu, mu
    csrwi   vstart, 1
    vcpop.m t4, v0
    SIG_TRAP_INFO
    csrwi   vstart, 1
    vredsum.vs v4, v2, v3
    SIG_TRAP_INFO
    csrwi   vstart, 1
    vcompress.vm v4, v2, v0
    SIG_TRAP_INFO
    csrwi   vstart, 0

    /* Full-VLMAX upper-lane coverage (exercises lanes 16..31 on VLEN=256). */
    vsetvli t0, x0, e8, m1, ta, ma
    vid.v   v2
    vadd.vi v3, v2, 7
    vmv.v.i v4, 15
    vslideup.vi v4, v3, 17
    li      t3, 31
    vrsub.vx v5, v2, t3
    vrgather.vv v6, v3, v5
    vmsgtu.vi v0, v2, 15
    vcpop.m t1, v0
    vfirst.m t2, v0
    SIG_U64 t0
    SIG_U64 t1
    SIG_U64 t2
    SIG_VREG_E8_SLOT v2
    SIG_VREG_E8_SLOT v3
    SIG_VREG_E8_SLOT v4
    SIG_VREG_E8_SLOT v6

    RVV_DIFF_HALT_PASS

RVV_DIFF_TRAP_AND_DATA

    .data
    .balign 16
pattern_a5:
    .fill   32, 1, 0xA5
mask_5:
    .byte   0x05, 0x00, 0x00, 0x00
mask_pair:
    .byte   0xB5, 0x6C, 0x00, 0x00
mask_compress:
    .byte   0x26, 0x00, 0x00, 0x00
mask_32:
    .byte   0x00, 0x5A, 0xA3, 0x81
    .balign 8
vec_i32_a:
    .word   0x80000000, 0x7FFFFFFF, 0x00000015, 0xFFFFFFFB
vec_i32_b:
    .word   0xFFFFFFFF, 0x00000000, 0x00000004, 0x00000003
vec_i32_c:
    .word   10, 20, 30, 40
vec_shamt32:
    .word   0, 3, 31, 35
src_bytes16:
    .byte   0x81, 0x7F, 0x00, 0xFF, 0x10, 0x20, 0x80, 0x01
    .byte   0x55, 0xAA, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC
fx_i8_a:
    .byte   0x7F, 0x80, 0x05, 0xFB, 0x01, 0xFF, 0x40, 0xC0
fx_i8_b:
    .byte   0x01, 0x80, 0x02, 0x02, 0x02, 0x80, 0x40, 0x81
fx_i8_shamt:
    .byte   0, 1, 2, 3, 4, 1, 2, 7
    .balign 4
fx_i16_wide:
    .half   0x0100, 0xFF80, 0x007F, 0x8000
fx_i8_clip_sh:
    .byte   0, 1, 2, 3
    .balign 4
red_i16_vals:
    .half   100, -50, 30000, -20000
red_i16_seed:
    .half   7
    .balign 4
red_i32_seed:
    .word   -1000
perm_src16:
    .half   0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666, 0x7777, 0x8888
gather_idx16:
    .half   4, 1, 0, 15, 2, 31, 5, 0

    .balign 16
    .globl begin_signature
begin_signature:
    .fill   640, 8, 0
    .globl end_signature
end_signature:
