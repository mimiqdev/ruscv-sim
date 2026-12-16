/* M4-A differential test: H virtualization state, h- and vs-CSRs, traps, xRET,
 * V=1 substitution, virtual interrupts + priority, and mhpmevent VSINH/VUINH.
 */
#include "../priv_m3b_diff_tests/priv_diff_macros.h"

#define CSR_MSTATUS    0x300
#define CSR_MISA       0x301
#define CSR_MEDELEG    0x302
#define CSR_MIDELEG    0x303
#define CSR_MIE        0x304
#define CSR_MTVEC      0x305
#define CSR_MCOUNTEREN 0x306
#define CSR_MENVCFG    0x30A
#define CSR_MEPC       0x341
#define CSR_MCAUSE     0x342
#define CSR_MTVAL      0x343
#define CSR_MIP        0x344
#define CSR_MTINST     0x34A
#define CSR_MTVAL2     0x34B

#define CSR_SSTATUS    0x100
#define CSR_SIE        0x104
#define CSR_STVEC      0x105
#define CSR_SCOUNTEREN 0x106
#define CSR_SENVCFG    0x10A
#define CSR_SSCRATCH   0x140
#define CSR_SEPC       0x141
#define CSR_SCAUSE     0x142
#define CSR_STVAL      0x143
#define CSR_SIP        0x144
#define CSR_STIMECMP   0x14D
#define CSR_SATP       0x180

#define CSR_HSTATUS    0x600
#define CSR_HEDELEG    0x602
#define CSR_HIDELEG    0x603
#define CSR_HIE        0x604
#define CSR_HTIMEDELTA 0x605
#define CSR_HCOUNTEREN 0x606
#define CSR_HGEIE      0x607
#define CSR_HENVCFG    0x60A
#define CSR_HSTATEEN0  0x60C
#define CSR_HSTATEEN1  0x60D
#define CSR_HSTATEEN2  0x60E
#define CSR_HSTATEEN3  0x60F
#define CSR_HTVAL      0x643
#define CSR_HIP        0x644
#define CSR_HVIP       0x645
#define CSR_HTINST     0x64A
#define CSR_HGATP      0x680
#define CSR_HGEIP      0xE12

#define CSR_VSSTATUS   0x200
#define CSR_VSIE       0x204
#define CSR_VSTVEC     0x205
#define CSR_VSSCRATCH  0x240
#define CSR_VSEPC      0x241
#define CSR_VSCAUSE    0x242
#define CSR_VSTVAL     0x243
#define CSR_VSIP       0x244
#define CSR_VSTIMECMP  0x24D
#define CSR_VSATP      0x280

#define MSTATUS_SIE    (1 << 1)
#define MSTATUS_MIE    (1 << 3)
#define MSTATUS_SPP    (1 << 8)
#define MSTATUS_MPP_S  (1 << 11)
#define MSTATUS_MPP_M  (3 << 11)
#define MSTATUS_TVM    (1 << 20)
#define MSTATUS_TW     (1 << 21)
#define MSTATUS_TSR    (1 << 22)
#define MSTATUS_GVA    (1ULL << 38)
#define MSTATUS_MPV    (1ULL << 39)

#define HSTATUS_GVA    (1 << 6)
#define HSTATUS_SPV    (1 << 7)
#define HSTATUS_SPVP   (1 << 8)
#define HSTATUS_VTVM   (1 << 20)
#define HSTATUS_VTW    (1 << 21)
#define HSTATUS_VTSR   (1 << 22)

    .section .text.init
    .option norvc
    .globl _start
_start:
    j       rvtest_entry_point

    .balign 4
    .globl rvtest_entry_point
rvtest_entry_point:
    PRIV_DIFF_INIT
    /* Fail cleanly via tohost when H extension is absent (negative control). */
    csrr    t0, CSR_MISA
    andi    t0, t0, (1 << 7)
    bnez    t0, 1f
    li      x1, 3
    la      t0, tohost
0:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       0b
1:
    la      a0, m_trap_log
    la      a1, hs_trap_log
    li      s8, 0
    li      s9, 0
    li      s10, 0
    li      s11, 0
    la      t0, m4a_m_trap_handler
    csrw    CSR_MTVEC, t0
    la      t0, m4a_hs_trap_handler
    csrw    CSR_STVEC, t0
    la      t0, m4a_vs_trap_handler
    csrw    CSR_VSTVEC, t0
    csrw    CSR_MCOUNTEREN, zero
    csrw    CSR_HCOUNTEREN, zero
    csrw    CSR_SCOUNTEREN, zero

    /* 1. Base H CSRs, misa.H, mideleg, medeleg, hstatus, hedeleg, hideleg, hgei*. */
    csrr    t0, CSR_MISA
    andi    t0, t0, (1 << 7)
    SIG_U64 t0
    SIG_CSR CSR_HSTATUS
    csrw    CSR_MIDELEG, zero
    SIG_CSR CSR_MIDELEG
    li      t0, -1
    csrw    CSR_MEDELEG, t0
    SIG_CSR CSR_MEDELEG
    csrw    CSR_HSTATUS, t0
    SIG_CSR CSR_HSTATUS
    /* Probe hedeleg across [63:20, 17:0] (bits 18-19 excluded: reserved in M4-A, Zicfilp in Sail 0.17.1). */
    li      t1, ~((1 << 18) | (1 << 19))
    csrw    CSR_HEDELEG, t1
    SIG_CSR CSR_HEDELEG
    csrw    CSR_HIDELEG, t0
    SIG_CSR CSR_HIDELEG
    csrw    CSR_HGEIE, t0
    SIG_CSR CSR_HGEIE
    SIG_CSR CSR_HGEIP
    csrw    CSR_VSSTATUS, t0
    SIG_CSR CSR_VSSTATUS
    csrw    CSR_VSSTATUS, zero

    /* Reset hstatus / delegation cleanly after WARL probes. */
    csrw    CSR_HSTATUS, zero
    csrw    CSR_HEDELEG, zero
    csrw    CSR_MEDELEG, zero

    /* 2. hvip / hip / mip / hie / mie / vsip / vsie AND HS sie/sip aliasing (P1-1). */
    li      t0, 0x444
    csrw    CSR_HIE, t0
    csrw    CSR_HVIP, t0
    csrw    CSR_HIDELEG, t0
    SIG_CSR CSR_HIE
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_HIP
    SIG_CSR CSR_VSIE
    SIG_CSR CSR_VSIP
    /* HS sie/sip (V=0) must NOT expose VSSI/VSTI/VSEI (0x444). */
    SIG_CSR CSR_SIE
    SIG_CSR CSR_SIP
    /* Clearing/writing 0x444 on HS sip/sie must preserve hvip.VSSIP & hie. */
    li      t0, 0x444
    csrc    CSR_SIP, t0
    csrc    CSR_SIE, t0
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_HIE
    li      t0, 0x444
    csrw    CSR_SIP, t0
    csrw    CSR_SIE, t0
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_HIE
    /* Also check HS-mode (V=0) sie/sip before/after writes. */
    ENTER_SMODE hs_sie_sip_check
hs_sie_sip_check:
    SIG_CSR CSR_SIE
    SIG_CSR CSR_SIP
    li      t0, 0x444
    csrc    CSR_SIP, t0
    csrc    CSR_SIE, t0
    ecall
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_HIE
    /* Clear mip with 0x444: only VSSIP(bit 2) clears; VSTIP/VSEIP stay. */
    li      t0, 0x444
    csrc    CSR_MIP, t0
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_HIP
    SIG_CSR CSR_VSIP
    /* Set via vsip.SSIP (bit 1 -> VSSI bit 2). */
    li      t0, 0x222
    csrw    CSR_VSIP, t0
    SIG_CSR CSR_HVIP
    SIG_CSR CSR_VSIP
    csrw    CSR_HVIP, zero
    csrw    CSR_HIE, zero
    csrw    CSR_HIDELEG, zero

    /* 3. hgatp WARL (Sv39 mode: Sv39x4=8 allowed, Sv57x4=10 rejected; PPN[1:0]=0). */
    li      t0, 10
    slli    t0, t0, 60
    li      t1, 0x3FFF
    slli    t1, t1, 44
    or      t0, t0, t1
    ori     t0, t0, 0x107
    csrw    CSR_HGATP, t0
    SIG_CSR CSR_HGATP
    li      t0, 8
    slli    t0, t0, 60
    or      t0, t0, t1
    ori     t0, t0, 0x107
    csrw    CSR_HGATP, t0
    SIG_CSR CSR_HGATP
    csrw    CSR_HGATP, zero

    /* 4. henvcfg read-masking by menvcfg, and hstateen0..3 masking by mstateen0..3. */
    li      t0, 1
    slli    t0, t0, 63        /* STCE */
    csrw    CSR_MENVCFG, t0
    li      t1, -1
    csrw    CSR_HENVCFG, t1
    SIG_CSR CSR_HENVCFG
    csrw    CSR_MENVCFG, zero /* clears visible henvcfg.STCE */
    SIG_CSR CSR_HENVCFG
    csrw    CSR_MENVCFG, t0   /* STCE visible again */
    SIG_CSR CSR_HENVCFG

    li      t0, 3
    slli    t0, t0, 62        /* SE0 | ENVCFG */
    csrw    CSR_MSTATEEN0, t0
    li      t1, 1
    slli    t1, t1, 63
    csrw    CSR_MSTATEEN1, t1
    csrw    CSR_MSTATEEN2, t1
    csrw    CSR_MSTATEEN3, t1
    SIG_CSR CSR_MSTATEEN1
    li      t2, -1
    csrw    CSR_HSTATEEN0, t2
    csrw    CSR_HSTATEEN1, t2
    csrw    CSR_HSTATEEN2, t2
    csrw    CSR_HSTATEEN3, t2
    SIG_CSR CSR_HSTATEEN0
    SIG_CSR CSR_HSTATEEN1

    /* 5. TVM/Stateen/vstimecmp trapping in HS-mode (V=0). */
    csrw    CSR_MSTATEEN0, zero
    li      t0, MSTATUS_TVM
    csrs    CSR_MSTATUS, t0
    li      s1, 0
    la      a0, m_trap_log
    ENTER_SMODE hs_checks
hs_checks:
    csrr    t0, CSR_HGATP     /* trap IllegalInstruction (2) under TVM=1 */
    csrr    t0, CSR_HENVCFG   /* trap IllegalInstruction (2) under mstateen0.ENVCFG=0 */
    csrr    t0, CSR_HSTATEEN0 /* trap IllegalInstruction (2) under mstateen0.SE0=0 */
    ecall                     /* return to M-mode */
    SIG_U64 s1
    /* Record individual trap causes from hs_checks (3 words). */
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2
    ld      t2, 8(t1)
    SIG_U64 t2
    ld      t2, 16(t1)
    SIG_U64 t2
    li      t0, MSTATUS_TVM
    csrc    CSR_MSTATUS, t0
    li      t0, 3
    slli    t0, t0, 62
    csrw    CSR_MSTATEEN0, t0
    csrw    CSR_HSTATEEN0, t0

    /* 5b. Explicit vstimecmp (0x24D) M-level gates (menvcfg.STCE & mcounteren.TM) in HS & VS (P1-4). */
    csrw    CSR_MENVCFG, zero
    li      t0, 2
    csrw    CSR_MCOUNTEREN, t0
    li      s1, 0
    la      a0, m_trap_log
    ENTER_SMODE hs_vstimecmp_stce0
hs_vstimecmp_stce0:
    csrr    t0, CSR_VSTIMECMP /* menvcfg.STCE=0 -> IllegalInstruction (2) */
    ecall
    li      t0, 1
    slli    t0, t0, 63
    csrw    CSR_MENVCFG, t0
    csrw    CSR_MCOUNTEREN, zero
    ENTER_SMODE hs_vstimecmp_tm0
hs_vstimecmp_tm0:
    csrr    t0, CSR_VSTIMECMP /* mcounteren.TM=0 -> IllegalInstruction (2) */
    ecall
    /* Same checks in VS-mode (V=1): MUST raise IllegalInstruction (2), NOT VirtualInstruction (22)! */
    csrw    CSR_MENVCFG, zero
    li      t0, 2
    csrw    CSR_MCOUNTEREN, t0
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S
    csrw    CSR_MSTATUS, t0
    la      t0, vs_vstimecmp_stce0
    csrw    CSR_MEPC, t0
    mret
vs_vstimecmp_stce0:
    csrr    t0, CSR_VSTIMECMP /* menvcfg.STCE=0 -> IllegalInstruction (2) */
    ecall
    li      t0, 1
    slli    t0, t0, 63
    csrw    CSR_MENVCFG, t0
    csrw    CSR_MCOUNTEREN, zero
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S
    csrw    CSR_MSTATUS, t0
    la      t0, vs_vstimecmp_tm0
    csrw    CSR_MEPC, t0
    mret
vs_vstimecmp_tm0:
    csrr    t0, CSR_VSTIMECMP /* mcounteren.TM=0 -> IllegalInstruction (2) */
    ecall
    /* With both menvcfg.STCE=1 & mcounteren.TM=1, VS 0x24D -> VirtualInstruction (22). */
    li      t0, 2
    csrw    CSR_MCOUNTEREN, t0
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S
    csrw    CSR_MSTATUS, t0
    la      t0, vs_vstimecmp_vi
    csrw    CSR_MEPC, t0
    mret
vs_vstimecmp_vi:
    csrr    t0, CSR_VSTIMECMP /* VirtualInstruction (22) */
    ecall
    SIG_U64 s1
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2
    ld      t2, 8(t1)
    SIG_U64 t2
    ld      t2, 16(t1)
    SIG_U64 t2
    ld      t2, 24(t1)
    SIG_U64 t2
    ld      t2, 32(t1)
    SIG_U64 t2
    csrw    CSR_MSTATUS, zero

    /* 6. Enter VS-mode (V=1) via MRET (MPP=S, MPV=1): test V=1 CSR substitution,
     * hstatus.VTW/VTVM/VTSR vs mstatus.TW/TVM/TSR, VirtualInstruction(22), EcallVs(10). */
    li      t0, 0x1111
    csrw    CSR_SSCRATCH, t0
    li      t0, 0x5555
    csrw    CSR_VSSCRATCH, t0
    li      t0, 0x100
    csrw    CSR_HTIMEDELTA, t0
    li      t0, -1
    csrw    CSR_VSTIMECMP, t0
    li      t0, HSTATUS_VTW | HSTATUS_VTVM | HSTATUS_VTSR
    csrw    CSR_HSTATUS, t0
    /* Enable TM in mcounteren/hcounteren, test mstatus.TVM=1 & TSR=1 don't apply with VTVM/VTSR=0 later. */
    li      t0, 2
    csrw    CSR_MCOUNTEREN, t0
    csrw    CSR_HCOUNTEREN, t0
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S | MSTATUS_TVM | MSTATUS_TSR
    csrw    CSR_MSTATUS, t0
    la      t0, vs_phase1
    csrw    CSR_MEPC, t0
    li      s1, 0
    la      a0, m_trap_log
    mret

vs_phase1:
    csrr    t0, CSR_SSCRATCH  /* substituted vsscratch = 0x5555 */
    mv      t3, t0
    csrr    t0, CSR_HSTATUS   /* VirtualInstruction (22) -> M-mode skips */
    csrr    t0, CSR_VSSTATUS  /* VirtualInstruction (22) -> M-mode skips */
    wfi                       /* VTW=1 -> VirtualInstruction (22) */
    csrr    t0, CSR_SATP      /* VTVM=1 -> VirtualInstruction (22) */
    sfence.vma                /* VTVM=1 -> VirtualInstruction (22) */
    sret                      /* VTSR=1 -> VirtualInstruction (22) */
    ecall                     /* EcallVs (10) -> M-mode returns as M-mode */

    SIG_U64 t3
    SIG_U64 s1
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2
    ld      t2, 8(t1)
    SIG_U64 t2
    ld      t2, 16(t1)
    SIG_U64 t2
    ld      t2, 24(t1)
    SIG_U64 t2
    ld      t2, 32(t1)
    SIG_U64 t2
    ld      t2, 40(t1)
    SIG_U64 t2
    SIG_CSR CSR_MTVAL2
    SIG_CSR CSR_MTINST
    /* Now verify mstatus.TW=1 raises IllegalInstruction(2) in V=1 even when VTW=0! */
    csrw    CSR_HSTATUS, zero
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S | MSTATUS_TW | MSTATUS_TVM | MSTATUS_TSR
    csrw    CSR_MSTATUS, t0
    la      t0, vs_phase2
    csrw    CSR_MEPC, t0
    li      s1, 0
    la      a0, m_trap_log
    mret
vs_phase2:
    wfi                       /* mstatus.TW=1 -> IllegalInstruction (2) */
    csrr    t0, CSR_SATP      /* mstatus.TVM=1 IGNORED in V=1, VTVM=0 -> no trap! */
    sfence.vma                /* mstatus.TVM=1 IGNORED in V=1, VTVM=0 -> no trap! */
    ecall                     /* EcallVs (10) -> M-mode */
    SIG_U64 s1
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2

    /* Clear TW/TVM/TSR in mstatus. Test vstimecmp raises mip.VSTI (bit 6). */
    csrw    CSR_MSTATUS, zero
    csrw    CSR_VSTIMECMP, zero /* vtime = time + 0x100 >= 0 -> VSTI=1 */
    csrr    t0, CSR_HIP
    andi    t0, t0, (1 << 6)
    SIG_U64 t0
    li      t0, -1
    csrw    CSR_VSTIMECMP, t0

    /* 7. HS-delegated traps from VS & VU:
     * - misaligned load in VU-mode -> HS sets SPV=1, SPVP=0, GVA=1, scause=4.
     * - VU-mode sstatus access -> VirtualInstruction(22) to HS.
     * - VU-mode ecall -> EcallU(8) to HS (sets SPV=1, SPVP=0, GVA=0). */
    li      t0, (1 << 4) | (1 << 8) | (1 << 10) | (1 << 22)
    csrw    CSR_MEDELEG, t0
    li      t0, (1 << 4) | (1 << 8) /* hedeleg delegates 4 and 8 to VS, wait: test HS catching! Clear hedeleg! */
    csrw    CSR_HEDELEG, zero
    /* Enter VU via MRET (MPP=U, MPV=1). */
    li      t0, MSTATUS_MPV
    csrw    CSR_MSTATUS, t0
    la      t0, vu_phase
    csrw    CSR_MEPC, t0
    li      s6, 0
    li      s9, 0
    la      a1, hs_trap_log
    mret
vu_phase:
    la      t0, begin_signature + 1
    lw      t1, 0(t0)         /* LoadAddressMisaligned (4) -> HS handler: GVA=1, SPV=1, SPVP=0 */
    csrr    t1, CSR_SSTATUS   /* VirtualInstruction (22) -> HS handler: GVA=0, SPV=1, SPVP=0 */
    ecall                     /* EcallU (8) -> HS handler returns via hs_exit_to_m */
hs_exit_to_m:
    ecall                     /* EcallS (9) -> M handler elevates MPP=M */
back_in_m_after_vu:
    SIG_U64 s6
    la      t1, hs_trap_log
    ld      t2, 0(t1)         /* trap 0 scause (4) */
    SIG_U64 t2
    ld      t2, 16(t1)        /* trap 0 hstatus bits (SPV|GVA) */
    SIG_U64 t2
    ld      t2, 24(t1)        /* trap 1 scause (22) */
    SIG_U64 t2
    ld      t2, 40(t1)        /* trap 1 hstatus bits (SPV) */
    SIG_U64 t2
    SIG_U64 s9                /* GVA=1 count recorded in HS handler */
    csrw    CSR_MEDELEG, zero

    /* 8. Virtual interrupt priority & target-privilege preemption (P1-2):
     * 8a. V=0, HS SIE=1, hideleg=0, hie=hvip=4 -> HS takes VSSI (0x8000...0002). */
    csrw    CSR_HIDELEG, zero
    li      t0, 4
    csrw    CSR_MIDELEG, t0
    csrw    CSR_HIE, t0
    csrw    CSR_HVIP, t0
    li      t0, MSTATUS_MPP_S | MSTATUS_SIE
    csrw    CSR_MSTATUS, t0
    la      t0, hs_vssi_phase
    csrw    CSR_MEPC, t0
    li      s6, 0
    la      a1, hs_trap_log
    mret
hs_vssi_phase:
    nop                       /* VSSI traps to HS here! */
    ecall
    SIG_U64 s6
    la      t1, hs_trap_log
    ld      t2, 0(t1)         /* scause = (1<<63)|2 */
    SIG_U64 t2
    ld      t2, 8(t1)         /* first-entry sepc - rvtest_entry_point */
    SIG_U64 t2
    csrw    CSR_HVIP, zero
    csrw    CSR_HIE, zero

    /* 8b. V=1, vsstatus.SIE=1, LCOFI(13, HS-targeted) + VSEI(10, VS-targeted) pending simultaneously:
     * HS-targeted LCOFI MUST preempt VS-targeted VSEI FIRST, saving vs_irq_phase in sepc (not vstvec!).
     * Then after HS clears LCOFI and srets, VS takes VSEI into m4a_vs_trap_handler. */
    li      t0, (1 << 13) | (1 << 10) | (1 << 2) | (1 << 6)
    csrw    CSR_MIDELEG, t0
    csrw    CSR_MIE, t0
    li      t0, (1 << 10) | (1 << 2) | (1 << 6)
    csrw    CSR_HIDELEG, t0
    csrw    CSR_HVIP, t0
    li      t0, (1 << 13)
    csrw    CSR_MIP, t0       /* LCOFI pending */
    li      t0, MSTATUS_SIE
    csrw    CSR_VSSTATUS, t0
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S
    csrw    CSR_MSTATUS, t0
    la      t0, vs_irq_phase
    csrw    CSR_MEPC, t0
    li      s10, 0            /* VS irq count */
    li      s6, 0             /* HS count */
    la      a1, hs_trap_log
    mret
vs_irq_phase:
    nop                       /* 1st trap: HS LCOFI! 2nd trap: VS VSEI! */
    nop
    ecall                     /* EcallVs (10) -> M-mode */
    SIG_U64 s10
    SIG_U64 s11               /* vscause captured by vs_trap_handler: (1<<63)|9 */
    SIG_U64 s6
    la      t1, hs_trap_log
    ld      t2, 0(t1)         /* scause captured by hs_trap_handler: (1<<63)|13 */
    SIG_U64 t2
    ld      t2, 8(t1)         /* first-entry sepc - rvtest_entry_point (== vs_irq_phase - rvtest_entry_point!) */
    SIG_U64 t2
    csrw    CSR_HVIP, zero
    csrw    CSR_MIP, zero
    csrw    CSR_MIE, zero
    csrw    CSR_HIDELEG, zero

    /* 9. Sscofpmf + H mode filtering (VSINH / VUINH on mhpmevent3):
     * Enable EVENT_FENCE(1) | VSINH | VUINH -> fence in VS does NOT increment; fence in HS increments! */
    csrw    CSR_MCOUNTINHIBIT, zero
    li      t0, 1
    li      t1, 3
    slli    t1, t1, 58        /* VSINH | VUINH (bits 59:58) */
    or      t0, t0, t1
    csrw    CSR_MHPMEVENT3, t0
    SIG_CSR CSR_MHPMEVENT3
    csrw    CSR_MHPMCOUNTER3, zero
    li      t0, MSTATUS_MPV | MSTATUS_MPP_S
    csrw    CSR_MSTATUS, t0
    la      t0, vs_hpm_phase
    csrw    CSR_MEPC, t0
    mret
vs_hpm_phase:
    fence                     /* suppressed by VSINH=1 */
    ecall                     /* EcallVs -> M */
    SIG_CSR CSR_MHPMCOUNTER3  /* 0 */
    ENTER_SMODE hs_hpm_phase
hs_hpm_phase:
    fence                     /* HS-mode: SINH=0 -> increments to 1! */
    ecall
    SIG_CSR CSR_MHPMCOUNTER3  /* 1 */

    /* 10. MPRV=1 + MPV=1 + MPP=S translation via vsatp, vsstatus.SUM, and GVA=1/MPV=0 (P1-3). */
    csrw    CSR_SATP, zero
    csrw    CSR_HGATP, zero
    la      t0, vsatp_root
    srli    t1, t0, 12
    li      t2, 8
    slli    t2, t2, 60
    or      t1, t1, t2
    csrw    CSR_VSATP, t1
    /* Install 1GiB U-page PTE in vsatp_root[2] (0x8000_0000 -> 0x8000_0000, V|R|U|A = 0x53). */
    li      t1, 2
    slli    t1, t1, 28
    ori     t1, t1, 0x53
    sd      t1, 16(t0)
    sfence.vma
    /* 10a. mstatus.SUM=1, vsstatus.SUM=0 -> LoadPageFault (13) with GVA=1, MPV=0. */
    csrw    CSR_VSSTATUS, zero
    li      t0, (1 << 17) | MSTATUS_MPP_S | (1 << 18) /* MPRV | MPP_S | SUM */
    li      t1, MSTATUS_MPV
    or      t0, t0, t1
    csrw    CSR_MSTATUS, t0
    la      t0, mprv_sentinel
    li      s1, 0
    la      a0, m_trap_log
    ld      t2, 0(t0)         /* traps LoadPageFault (13) -> M handler captures mstatus in s3 */
    SIG_U64 s1
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2                /* mcause = 13 */
    li      t2, MSTATUS_GVA | MSTATUS_MPV
    and     t2, s3, t2
    SIG_U64 t2                /* GVA=1, MPV=0 */
    /* 10b. Misaligned lw under MPRV+MPV -> LoadAddressMisaligned (4) with GVA=1, MPV=0. */
    li      t0, (1 << 17) | MSTATUS_MPP_S
    li      t1, MSTATUS_MPV
    or      t0, t0, t1
    csrw    CSR_MSTATUS, t0
    la      t0, mprv_sentinel + 1
    li      s1, 0
    la      a0, m_trap_log
    lw      t2, 0(t0)         /* traps LoadAddressMisaligned (4) */
    la      t1, m_trap_log
    ld      t2, 0(t1)
    SIG_U64 t2                /* mcause = 4 */
    li      t2, MSTATUS_GVA | MSTATUS_MPV
    and     t2, s3, t2
    SIG_U64 t2                /* GVA=1, MPV=0 */
    /* 10c. mstatus.SUM=0, vsstatus.SUM=1 -> ld succeeds and reads mprv_sentinel! */
    li      s1, 0
    li      t0, (1 << 18)     /* vsstatus.SUM=1 */
    csrw    CSR_VSSTATUS, t0
    li      t0, (1 << 17) | MSTATUS_MPP_S
    li      t1, MSTATUS_MPV
    or      t0, t0, t1
    csrw    CSR_MSTATUS, t0
    la      t0, mprv_sentinel
    li      t2, 0
    ld      t2, 0(t0)
    csrw    CSR_MSTATUS, zero
    csrw    CSR_VSATP, zero
    bnez    s1, m4a_fail
    li      t1, 0x1122334455667788
    bne     t2, t1, m4a_fail
    SIG_U64 t2                /* 0x1122334455667788 */

    PRIV_DIFF_HALT_PASS

m4a_fail:
    li      x1, 3
    la      t0, tohost
0:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       0b

    .balign 4
m4a_m_trap_handler:
    csrr    t5, CSR_MCAUSE
    li      t4, 10            /* EcallVs */
    beq     t5, t4, 2f
    li      t4, 9             /* EcallS */
    beq     t5, t4, 2f
    /* Capture count/cause/mstatus and record individual cause into m_trap_log. */
    addi    s1, s1, 1
    mv      s2, t5
    csrr    s3, CSR_MSTATUS
    sd      t5, 0(a0)
    addi    a0, a0, 8
    csrr    t5, CSR_MEPC
    addi    t5, t5, 4
    csrw    CSR_MEPC, t5
    mret
2:
    /* Elevate MPP to M and clear MPV cleanly. */
    li      t6, MSTATUS_MPV
    csrc    CSR_MSTATUS, t6
    li      t6, MSTATUS_MPP_M
    csrs    CSR_MSTATUS, t6
    csrr    t5, CSR_MEPC
    addi    t5, t5, 4
    csrw    CSR_MEPC, t5
    mret

    .balign 4
m4a_hs_trap_handler:
    addi    s6, s6, 1
    csrr    s7, CSR_SCAUSE
    csrr    s8, CSR_HSTATUS
    sd      s7, 0(a1)
    csrr    t4, CSR_SEPC
    la      t5, rvtest_entry_point
    sub     t4, t4, t5
    sd      t4, 8(a1)
    andi    t4, s8, 0x1C0
    sd      t4, 16(a1)
    addi    a1, a1, 24
    bltz    s7, 1f            /* interrupt: LCOFI(13) / VSSI(2) */
    li      t4, 8             /* EcallU from VU -> return directly to back_in_m_after_vu via EcallS to M */
    beq     s7, t4, 3f
    /* Check HSTATUS_GVA */
    andi    t4, s8, HSTATUS_GVA
    beqz    t4, 4f
    addi    s9, s9, 1
4:
    csrr    t5, CSR_SEPC
    addi    t5, t5, 4
    csrw    CSR_SEPC, t5
    andi    s8, s8, 0x1C0     /* save SPV | SPVP | GVA bits only */
    sret
1:
    andi    t4, s7, 0x3F
    li      t6, 1
    sll     t6, t6, t4
    csrc    CSR_SIP, t6
    li      t6, 4             /* clear hvip.VSSIP if VSSI(2) fired */
    csrc    CSR_HVIP, t6
    li      t6, (1 << 5)      /* clear sstatus.SPIE so sret returns with SIE=0 */
    csrc    CSR_SSTATUS, t6
    sret
3:
    andi    s8, s8, 0x1C0
    li      t6, (1 << 7)
    csrc    CSR_HSTATUS, t6   /* clear SPV so sret enters HS-mode */
    li      t6, (1 << 8)
    csrs    CSR_SSTATUS, t6   /* set SPP=1 (HS-mode) */
    la      t5, hs_exit_to_m
    csrw    CSR_SEPC, t5
    sret

    .balign 4
m4a_vs_trap_handler:
    addi    s10, s10, 1
    csrr    s11, CSR_SCAUSE   /* reads VSCAUSE -> (1<<63)|9 */
    /* Clear SPIE so sret returns with VS.SIE=0 */
    li      t6, (1 << 5)
    csrc    CSR_SSTATUS, t6   /* clears VSSTATUS.SPIE so sret returns with VS.SIE=0 */
    sret

    PRIV_DIFF_HANDLERS_AND_DATA 84

    .section .data
    .balign 8
mprv_sentinel:
    .dword 0x1122334455667788

    .section .bss
    .balign 4096
vsatp_root:
    .space 4096
    .balign 8
m_trap_log:
    .space 128
hs_trap_log:
    .space 256
