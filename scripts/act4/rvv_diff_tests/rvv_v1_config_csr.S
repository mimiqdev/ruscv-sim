#include "rvv_diff_macros.h"

    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    RVV_DIFF_INIT_NO_VS

    /* 1. mstatus.VS == Off (00): executing vsetivli and reading vlenb must trap (illegal instr). */
    li      t0, (3 << 9)
    csrc    mstatus, t0
    csrr    t1, mstatus
    li      t2, (3 << 9)
    and     t1, t1, t2
    SIG_U64 t1                      /* mstatus.VS == 0 */

    vsetivli t0, 4, e32, m1, ta, ma /* traps with VS == Off */
    SIG_TRAP_INFO                   /* trap #1 */

    csrr    t0, vlenb               /* traps with VS == Off */
    SIG_TRAP_INFO                   /* trap #2 */

    /* 2. Enable mstatus.VS = Initial (01), verify vlenb, initial vtype=vill, vl=0. */
    li      t0, (1 << 9) | (1 << 13)
    csrs    mstatus, t0
    SIG_CSR vlenb
    SIG_CSR vl
    SIG_CSR vtype
    SIG_CSR vstart
    SIG_CSR vxsat
    SIG_CSR vxrm
    SIG_CSR vcsr

    /* Mask out VS[10:9], FS[14:13], SD[63] from mstatus to observe Initial -> Dirty. */
    li      t2, (3 << 9) | (3 << 13)
    li      t3, 1
    slli    t3, t3, 63
    or      t2, t2, t3
    csrr    t1, mstatus
    and     t1, t1, t2
    SIG_U64 t1

    /* Executing vsetivli transitions mstatus.VS from Initial (01) -> Dirty (11) & sets SD=1. */
    vsetivli t0, 4, e8, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype
    csrr    t1, mstatus
    and     t1, t1, t2
    SIG_U64 t1

    /* 3. Clean -> Dirty transition on vector CSR write (vstart) and vector op.
     *    Reset VS to Clean before vse32.v/vmv.x.s; the signature masks VS[9]
     *    and SD so either Clean or Dirty matches per RVV while asserting
     *    VS >= Clean and unchanged FS. */
    li      t0, (1 << 9)            /* clear bit 9 -> 11 becomes 10 (Clean) */
    csrc    mstatus, t0
    csrr    t1, mstatus
    and     t1, t1, t2
    SIG_U64 t1

    /* Store & vmv.x.s starting from VS==Clean (signature permits Clean or Dirty): */
    vsetivli t0, 1, e32, m1, tu, mu
    li      t0, (1 << 9)            /* vsetivli dirtied VS; reset 11 -> 10 (Clean) */
    csrc    mstatus, t0
    vse32.v v1, (s0)
    addi    s0, s0, 8
    vmv.x.s t4, v1
    SIG_U64 t4
    csrr    t1, mstatus
    /* Sail 0.17.1 marks VS=Dirty (11) after vse32.v/vmv.x.s, which RVV permits.
     * Mask VS[9] and SD[63] so both VS=Clean and VS=Dirty match while still
     * asserting VS >= Clean (bit 10) and unchanged FS bits. */
    li      t3, (1 << 10) | (3 << 13)
    and     t1, t1, t3
    SIG_U64 t1

    csrwi   vstart, 2
    SIG_CSR vstart
    csrr    t1, mstatus
    and     t1, t1, t2
    SIG_U64 t1
    csrwi   vstart, 0

    /* 4. vsetvli across SEW=8/16/32/64 and LMUL=1/8,1/4,1/2,1,2,4,8 (legal & illegal). */
    /* Legal: e8, mf8 (SEW/LMUL=64=ELEN), mf4, mf2, m1, m2, m4, m8 with avl=max (rs1=x0, rd!=x0). */
    vsetvli t0, x0, e8, mf8, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, mf4, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, mf2, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, m2, ta, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, m4, tu, ma
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e8, m8, ta, ma
    SIG_U64 t0
    SIG_CSR vtype

    /* e16, mf4 (legal), mf2, m1, m2, m4, m8; e16, mf8 (illegal: 16/(1/8)=128 > ELEN=64). */
    vsetvli t0, x0, e16, mf4, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e16, mf8, tu, mu
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    /* e32, mf2 (legal), mf4 (illegal). */
    vsetvli t0, x0, e32, mf2, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e32, mf4, tu, mu
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    /* e64, m1 (legal), mf2 (illegal). */
    vsetvli t0, x0, e64, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vtype
    vsetvli t0, x0, e64, mf2, tu, mu
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    /* 5. avl=0, small avl, avl > VLMAX, avl = -1 (MAX_UINT). */
    li      t1, 0
    vsetvli t0, t1, e32, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vl

    li      t1, 3
    vsetvli t0, t1, e32, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vl

    li      t1, 999
    vsetvli t0, t1, e32, m1, tu, mu
    SIG_U64 t0
    SIG_CSR vl

    li      t1, -1
    vsetvli t0, t1, e16, m2, tu, mu
    SIG_U64 t0
    SIG_CSR vl

    /* 6. Keep-vl form: vsetvli x0, x0, vtypei when VLMAX matches vs when VLMAX changes. */
    li      t1, 3
    vsetvli t0, t1, e32, m2, tu, mu /* e32/m2 -> ratio 16, vl=3 */
    vsetvli x0, x0, e16, m1, ta, ma /* e16/m1 -> same ratio 16 -> keep vl=3! */
    SIG_CSR vl
    SIG_CSR vtype

    vsetvli x0, x0, e16, m2, tu, mu /* ratio 8 != 16 -> vill=1, vl=0! */
    SIG_CSR vl
    SIG_CSR vtype

    /* Keep-vl when vill==1 must stay vill==1, vl=0 even with valid vtype. */
    vsetvli x0, x0, e32, m1, tu, mu
    SIG_CSR vl
    SIG_CSR vtype

    /* 7. Executing vector instruction when vill == 1 must trap with illegal instruction. */
    vadd.vv v1, v2, v3              /* traps because vill == 1 */
    SIG_TRAP_INFO                   /* trap #3 */

    /* 8. vsetvl rd, rs1, rs2 with illegal upper bits / reserved sew / reserved lmul. */
    vsetivli t0, 2, e32, m1, tu, mu
    li      t1, 3
    li      t2, (1 << 8) | 0x10     /* reserved bit 8 set -> vill=1 */
    vsetvl  t0, t1, t2
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    li      t2, (4 << 3) | 0        /* reserved SEW=128 (0b100) -> vill=1 */
    vsetvl  t0, t1, t2
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    li      t2, (0 << 3) | 4        /* reserved LMUL=0b100 -> vill=1 */
    vsetvl  t0, t1, t2
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    li      t2, (1 << 7) | (1 << 6) | (2 << 3) | 1 /* legal e32, m2, ta, ma */
    vsetvl  t0, t1, t2
    SIG_U64 t0
    SIG_CSR vl
    SIG_CSR vtype

    /* 9. vstart, vxrm, vxsat, vcsr read/write & WARL masking + vcsr alias consistency. */
    li      t0, 0xFFFF              /* vstart WARL masked to VLEN-1 */
    csrw    vstart, t0
    SIG_CSR vstart
    csrwi   vstart, 0

    li      t0, 0xF                 /* vxrm WARL masked to 2 bits */
    csrw    vxrm, t0
    SIG_CSR vxrm
    SIG_CSR vcsr

    li      t0, 0xF                 /* vxsat WARL masked to 1 bit */
    csrw    vxsat, t0
    SIG_CSR vxsat
    SIG_CSR vcsr

    li      t0, 0x5                 /* vcsr = (vxrm=2 << 1) | (vxsat=1) */
    csrw    vcsr, t0
    SIG_CSR vxrm
    SIG_CSR vxsat
    SIG_CSR vcsr

    /* 10. Writing read-only vector CSRs (vl, vtype, vlenb) must trap as illegal instr. */
    csrw    vl, x0                  /* traps */
    SIG_TRAP_INFO                   /* trap #4 */
    csrw    vtype, x0               /* traps */
    SIG_TRAP_INFO                   /* trap #5 */
    csrw    vlenb, x0               /* traps */
    SIG_TRAP_INFO                   /* trap #6 */

    RVV_DIFF_HALT_PASS

RVV_DIFF_TRAP_AND_DATA

    .data
    .balign 16
    .globl begin_signature
begin_signature:
    .fill   128, 8, 0
    .globl end_signature
end_signature:
