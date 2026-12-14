#include "priv_diff_macros.h"

    .section .text.init
    .globl rvtest_entry_point
rvtest_entry_point:
    PRIV_DIFF_INIT

    /* =====================================================================
     * Part 1: Smstateen / Ssstateen 1.0
     * ===================================================================== */

    /* 1a. Reset values of mstateen0..3 and sstateen0..3 (M-mode). */
    SIG_CSR CSR_MSTATEEN0
    SIG_CSR CSR_MSTATEEN1
    SIG_CSR CSR_MSTATEEN2
    SIG_CSR CSR_MSTATEEN3
    SIG_CSR CSR_SSTATEEN0
    SIG_CSR CSR_SSTATEEN1
    SIG_CSR CSR_SSTATEEN2
    SIG_CSR CSR_SSTATEEN3

    /* 1b. WARL write -1 to mstateen0..3 and sstateen0..3 (from M-mode). */
    li      t0, -1
    csrw    CSR_MSTATEEN0, t0
    csrw    CSR_MSTATEEN1, t0
    csrw    CSR_MSTATEEN2, t0
    csrw    CSR_MSTATEEN3, t0
    SIG_CSR CSR_MSTATEEN0
    SIG_CSR CSR_MSTATEEN1
    SIG_CSR CSR_MSTATEEN2
    SIG_CSR CSR_MSTATEEN3

    csrw    CSR_SSTATEEN0, t0
    csrw    CSR_SSTATEEN1, t0
    csrw    CSR_SSTATEEN2, t0
    csrw    CSR_SSTATEEN3, t0
    SIG_CSR CSR_SSTATEEN0
    SIG_CSR CSR_SSTATEEN1
    SIG_CSR CSR_SSTATEEN2
    SIG_CSR CSR_SSTATEEN3

    /* 1c. With mstateen0 == 0, M-mode senvcfg & sstateen0..3 still succeed. */
    csrw    CSR_MSTATEEN0, zero
    li      t0, 1
    csrw    senvcfg, t0
    SIG_CSR senvcfg
    SIG_CSR CSR_SSTATEEN0

    /* Drop to S-mode with mstateen0 == 0: sstateen0..3 and senvcfg all trap. */
    ENTER_SMODE s_stateen_zero
s_stateen_zero:
    csrr    t0, CSR_SSTATEEN0
    csrr    t0, CSR_SSTATEEN1
    csrr    t0, CSR_SSTATEEN2
    csrr    t0, CSR_SSTATEEN3
    csrr    t0, senvcfg
    csrw    senvcfg, zero
    ecall
    SIG_U64 s1                  /* expect 6 traps */
    SIG_U64 s2                  /* mcause == 2 */

    /* 1d. Enable mstateen0.SE0 (bit 63) only: sstateen0 succeeds in S-mode;
     *     sstateen1..3 and senvcfg still trap; sstateen0 stays masked to 0. */
    li      t0, 1
    slli    t0, t0, 63
    csrw    CSR_MSTATEEN0, t0
    ENTER_SMODE s_stateen_se0
s_stateen_se0:
    csrr    t1, CSR_SSTATEEN0   /* succeeds */
    SIG_U64 t1
    li      t0, -1
    csrw    CSR_SSTATEEN0, t0   /* succeeds, writes 0 */
    SIG_CSR CSR_SSTATEEN0
    csrr    t0, CSR_SSTATEEN1   /* traps (7) */
    csrr    t0, senvcfg         /* traps (8) */
    ecall
    SIG_U64 s1                  /* expect 8 traps */

    /* 1e. Enable mstateen0.ENVCFG (bit 62) as well: S-mode senvcfg succeeds. */
    li      t0, 3
    slli    t0, t0, 62
    csrw    CSR_MSTATEEN0, t0
    ENTER_SMODE s_stateen_envcfg
s_stateen_envcfg:
    SIG_CSR senvcfg
    csrw    senvcfg, zero
    SIG_CSR senvcfg
    ecall
    SIG_U64 s1                  /* still 8 traps */

    /* 1f. U-mode: mstateen0, sstateen0, senvcfg all trap. */
    ENTER_UMODE_FROM_M u_stateen_check
u_stateen_check:
    csrr    t0, CSR_MSTATEEN0   /* trap 9 */
    csrr    t0, CSR_SSTATEEN0   /* trap 10 */
    csrr    t0, senvcfg         /* trap 11 */
    ecall
    SIG_U64 s1                  /* expect 11 traps */

    /* =====================================================================
     * Part 2: Sscofpmf 1.0
     * ===================================================================== */

    /* 2a. WARL masks on mhpmevent3, mcountinhibit, mcounteren, scounteren. */
    li      t0, -1
    csrw    CSR_MHPMEVENT3, t0
    SIG_CSR CSR_MHPMEVENT3
    csrw    CSR_MCOUNTINHIBIT, t0
    SIG_CSR CSR_MCOUNTINHIBIT
    csrw    mcounteren, t0
    SIG_CSR mcounteren
    csrw    scounteren, t0
    SIG_CSR scounteren

    /* Clear mcountinhibit & mhpmevent3..31. */
    csrw    CSR_MCOUNTINHIBIT, zero
    csrw    CSR_MHPMEVENT3, zero

    /* 2b. scountovf M-mode vs S-mode mcounteren gating & read-only write trap. */
    csrw    mcounteren, zero
    li      t1, 1
    slli    t1, t1, 63
    ori     t1, t1, 1           /* OF=1, EV_FENCE=1 */
    csrw    CSR_MHPMEVENT3, t1
    csrw    CSR_MHPMEVENT4, t1
    SIG_CSR CSR_SCOUNTOVF       /* M-mode ignores mcounteren -> 0x18 */
    SIG_CSR mip                 /* software OF=1 must NOT set LCOFIP */
    csrw    CSR_SCOUNTOVF, zero /* traps (12) */
    SIG_U64 s1

    /* S-mode scountovf with mcounteren = (1 << 3): only bit 3 visible! */
    li      t0, (1 << 3)
    csrw    mcounteren, t0
    li      t0, 0x1234
    csrw    CSR_MHPMCOUNTER3, t0
    csrw    CSR_MHPMCOUNTER4, t0
    ENTER_SMODE s_scountovf_check
s_scountovf_check:
    SIG_CSR CSR_SCOUNTOVF       /* 0x08 */
    SIG_CSR CSR_HPMCOUNTER3     /* 0x1234 */
    csrr    t0, (CSR_HPMCOUNTER3 + 1) /* hpmcounter4 traps (13) */
    csrw    CSR_SCOUNTOVF, zero /* traps (14) */
    ecall
    SIG_U64 s1                  /* expect 14 traps */
    csrw    CSR_MHPMEVENT4, zero

    /* 2c. U-mode scountovf traps, hpmcounter3 gated by mcounteren & scounteren. */
    li      t0, (1 << 3)
    csrw    mcounteren, t0
    csrw    scounteren, zero
    ENTER_UMODE_FROM_M u_hpm_gated
u_hpm_gated:
    csrr    t0, CSR_SCOUNTOVF   /* trap 15 */
    csrr    t0, CSR_HPMCOUNTER3 /* trap 16 */
    ecall
    li      t0, (1 << 3)
    csrw    scounteren, t0
    ENTER_UMODE_FROM_M u_hpm_allowed
u_hpm_allowed:
    SIG_CSR CSR_HPMCOUNTER3     /* 0x1234 */
    ecall
    SIG_U64 s1                  /* expect 16 traps */

    /* 2d. Privilege inhibit filtering (MINH/SINH/UINH) & mcountinhibit using FENCE. */
    csrw    CSR_MCOUNTINHIBIT, zero
    li      t0, 1               /* MINH=0, SINH=0, UINH=0, EV_FENCE=1 */
    csrw    CSR_MHPMEVENT3, t0
    csrw    CSR_MHPMCOUNTER3, zero
    fence
    SIG_CSR CSR_MHPMCOUNTER3    /* 1 */

    /* Inhibit M-mode (MINH=1, bit 62): M-mode fence ignored, S-mode fence counts! */
    li      t0, 1
    slli    t0, t0, 62
    ori     t0, t0, 1
    csrw    CSR_MHPMEVENT3, t0
    fence
    SIG_CSR CSR_MHPMCOUNTER3    /* still 1 */
    ENTER_SMODE s_inh_s_counts
s_inh_s_counts:
    fence
    ecall
    SIG_CSR CSR_MHPMCOUNTER3    /* 2 */

    /* Inhibit M+S (MINH=1, SINH=1), allow U (UINH=0): U-mode fence counts! */
    li      t0, 3
    slli    t0, t0, 61
    ori     t0, t0, 1
    csrw    CSR_MHPMEVENT3, t0
    ENTER_SMODE s_inh_s_blocked
s_inh_s_blocked:
    fence
    ecall
    SIG_CSR CSR_MHPMCOUNTER3    /* still 2 */
    ENTER_UMODE_FROM_M u_inh_u_counts
u_inh_u_counts:
    fence
    ecall
    SIG_CSR CSR_MHPMCOUNTER3    /* 3 */

    /* mcountinhibit[3]=1 inhibits even when xINH=0. */
    li      t0, 1
    csrw    CSR_MHPMEVENT3, t0
    li      t0, (1 << 3)
    csrw    CSR_MCOUNTINHIBIT, t0
    fence
    SIG_CSR CSR_MHPMCOUNTER3    /* still 3 */
    csrw    CSR_MCOUNTINHIBIT, zero

    /* 2e. Software writes to mhpmcounter3 never trigger OF/LCOFIP;
     *     hardware overflow 0xFFFF_FFFF_FFFF_FFFF -> 0 sets OF=1 & LCOFIP=1 and fires LCOFI in M-mode. */
    csrw    mideleg, zero
    csrw    mip, zero
    li      t0, (1 << 13)
    csrw    mie, t0
    li      t0, 1
    csrw    CSR_MHPMEVENT3, t0
    li      t0, -1
    csrw    CSR_MHPMCOUNTER3, t0
    csrw    CSR_MHPMCOUNTER3, zero
    SIG_CSR CSR_MHPMEVENT3      /* OF must still be 0 */
    SIG_CSR mip                 /* LCOFIP must still be 0 */

    csrw    CSR_MHPMCOUNTER3, t0
    li      t1, (1 << 3)        /* mstatus.MIE = 1 */
    csrs    mstatus, t1
    fence                       /* overflows & sets OF=1, LCOFIP=1; next instr traps LCOFI! */
    nop
    SIG_U64 s4                  /* M-mode irq count = 1 */
    SIG_U64 s5                  /* mcause = 0x8000_0000_0000_000D */
    SIG_CSR CSR_MHPMEVENT3      /* OF=1 | 1 */
    SIG_CSR CSR_MHPMCOUNTER3    /* 0 */

    /* Repeat overflow when OF=1 already: wraps to 0, LCOFIP stays 0! */
    csrw    mip, zero
    li      t0, -1
    csrw    CSR_MHPMCOUNTER3, t0
    fence
    SIG_CSR CSR_MHPMCOUNTER3    /* 0 */
    SIG_CSR mip                 /* bit 13 == 0 */

    /* 2f. Delegated LCOFI fires in S-mode (scause = 0x8000_0000_0000_000D),
     *     and sip.LCOFIP can be cleared in S-mode. */
    li      t0, (1 << 13)
    csrw    mideleg, t0
    csrw    mie, t0
    csrw    mip, zero
    li      t0, 1
    slli    t0, t0, 62          /* MINH=1 so M-mode setup does not count */
    ori     t0, t0, 1           /* OF=0, EV_FENCE=1 */
    csrw    CSR_MHPMEVENT3, t0
    li      t0, -1
    csrw    CSR_MHPMCOUNTER3, t0
    li      t0, (1 << 3)        /* ensure MIE=0 */
    csrc    mstatus, t0
    li      t0, (1 << 1)        /* sstatus.SIE=1 */
    csrs    mstatus, t0
    ENTER_SMODE s_delegated_lcofi
s_delegated_lcofi:
    fence                       /* overflows in S-mode -> S-mode LCOFI! */
    nop
    SIG_CSR sip                 /* 0 (cleared by priv_s_trap_handler) */
    ecall
    SIG_U64 s6                  /* S-mode irq count = 1 */
    SIG_U64 s7                  /* scause = 0x8000_0000_0000_000D */

    /* 2g. Interrupt priority: STI(5) & MTI(7) outrank LCOFI(13). */
    li      t0, (1 << 3)
    csrc    mstatus, t0
    csrw    mideleg, zero
    li      t0, (1 << 13) | (1 << 7) | (1 << 5)
    csrw    mie, t0
    li      t0, (1 << 13) | (1 << 5)
    csrw    mip, t0
    /* Trigger CLINT MTI (mtimecmp = 0) so MTIP(7), STIP(5), LCOFIP(13) are all pending! */
    li      t0, CLINT_MTIMECMP
    sd      zero, 0(t0)

    li      t0, (1 << 3)
    csrs    mstatus, t0         /* MTI(7) fires first */
    nop
    SIG_U64 s5                  /* 0x8000_0000_0000_0007 */
    li      t0, (1 << 3)
    csrs    mstatus, t0         /* STI(5) fires second */
    nop
    SIG_U64 s5                  /* 0x8000_0000_0000_0005 */
    li      t0, (1 << 3)
    csrs    mstatus, t0         /* LCOFI(13) fires third */
    nop
    SIG_U64 s5                  /* 0x8000_0000_0000_000D */
    SIG_U64 s4                  /* total M-mode irqs = 4 */

    /* 2h. mcountinhibit transition timing (writes take effect after retiring). */
    csrw    mcountinhibit, zero
    csrw    minstret, zero
    csrsi   mcountinhibit, 4    /* IR 0->1: writing instruction still increments minstret (1) */
    csrr    t0, minstret
    SIG_U64 t0                  /* 1 */

    csrw    minstret, zero
    csrci   mcountinhibit, 4    /* IR 1->0: writing instruction stays inhibited (0) */
    csrr    t1, minstret
    SIG_U64 t1                  /* 0 */

    li      t2, 4
    csrw    minstret, zero
    csrw    mcountinhibit, t2   /* CSRRW x0 stop: writing instruction still increments (1) */
    csrr    t0, minstret
    SIG_U64 t0                  /* 1 */

    csrw    minstret, zero
    csrw    mcountinhibit, zero /* CSRRW x0 restart: writing instruction stays inhibited (0) */
    csrr    t1, minstret
    SIG_U64 t1                  /* 0 */

    PRIV_DIFF_HALT_PASS

PRIV_DIFF_HANDLERS_AND_DATA 64
