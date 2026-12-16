/* M4-B Sail 0.17.1 golden differential verification:
 *   - hgatp WARL (PPN[1:0]==0 even in Bare, unsupported MODE retains old MODE)
 *   - Two-stage Sv39 + Sv39x4 address translation (16 KiB G-stage root, 11-bit root VPN)
 *   - G-stage Svnapot (64 KiB), Svpbmt (menvcfg.PBMTE vs henvcfg.PBMTE)
 *   - mstatus.MXR vs vsstatus.MXR, G-stage ignores SUM, GPA zero-extension
 *   - Faults 20/21/23 with htval/mtval2 and htinst/mtinst (0 / 0x3000 / 0x3020) and GVA=1
 *   - All 13 hlv/hlvx/hsv instructions (HS, U+HU=1, U+HU=0, SPVP, HUPMM, Zicclsm misaligned, x0)
 *   - hfence.vvma, hfence.gvma, hinval.vvma, hinval.gvma (priv, mstatus.TVM, VMID isolation)
 *   - MPRV=1 + MPV=1 with two-stage translation
 */
#include "../priv_m3b_diff_tests/priv_diff_macros.h"

#define CSR_MISA      0x301
#define CSR_MENVCFG   0x30A
#define CSR_MTVAL2    0x34B
#define CSR_MTINST    0x34A
#define CSR_HSTATUS   0x600
#define CSR_HEDELEG   0x602
#define CSR_HIDELEG   0x603
#define CSR_HENVCFG   0x60A
#define CSR_HTVAL     0x643
#define CSR_HTINST    0x64A
#define CSR_HGATP     0x680
#define CSR_VSSTATUS  0x200
#define CSR_VSATP     0x280

#define PTE_V         (1 << 0)
#define PTE_R         (1 << 1)
#define PTE_W         (1 << 2)
#define PTE_X         (1 << 3)
#define PTE_U         (1 << 4)
#define PTE_A         (1 << 6)
#define PTE_D         (1 << 7)
#define PTE_RWXU      (PTE_V | PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D)
#define PTE_RWX       (PTE_V | PTE_R | PTE_W | PTE_X | PTE_A | PTE_D)

/* Helper: build leaf/branch PTE into dst from physical addr in addr_reg + flags */
.macro MAKE_PTE dst, addr_reg, flags_imm
    srli    \dst, \addr_reg, 12
    slli    \dst, \dst, 10
    ori     \dst, \dst, \flags_imm
.endm

    .section .text.init
    .option norvc
    .globl _start
_start:
    j       rvtest_entry_point

    .balign 4
    .globl rvtest_entry_point
rvtest_entry_point:
    PRIV_DIFF_INIT
    la      t0, m4b_m_trap
    csrw    mtvec, t0
    la      t0, m4b_s_trap
    csrw    stvec, t0
    li      s7, 0
    li      s8, 0

    /* Fail cleanly via tohost when H extension (misa bit 7) is absent (negative control). */
    csrr    t0, CSR_MISA
    andi    t0, t0, (1 << 7)
    bnez    t0, 1f
m4b_fail:
    li      x1, 3
    la      t0, tohost
0:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       0b
1:
    /* === 1. hgatp WARL === */
    /* Bare mode still clears PPN[1:0] (bits 1:0) */
    li      t0, 0x123
    slli    t0, t0, 44
    li      t1, 0x80003
    or      t0, t0, t1
    csrw    CSR_HGATP, t0
    SIG_CSR CSR_HGATP          /* 1: (0x123<<44) | 0x80000 */

    /* Unsupported Sv48x4 (mode=9) under max_paging=sv39 retains MODE=0 while updating VMID & aligned PPN */
    li      t0, 9
    slli    t0, t0, 60
    li      t1, 0x45
    slli    t1, t1, 44
    or      t0, t0, t1
    li      t1, 0x80017
    or      t0, t0, t1
    csrw    CSR_HGATP, t0
    SIG_CSR CSR_HGATP          /* 2: (0<<60) | (0x45<<44) | 0x80014 */

    /* Reserved mode=15 retains MODE=0 */
    li      t0, 15
    slli    t0, t0, 60
    li      t1, 0x80004
    or      t0, t0, t1
    csrw    CSR_HGATP, t0
    SIG_CSR CSR_HGATP          /* 3: 0x80004 */

    /* === Initialize memory sentinels === */
    la      t0, page_data1
    li      t1, 0x8192A3B4C5D6E7F8
    sd      t1, 0(t0)
    li      t1, 0x1122334455667788
    li      t2, 0xFF8
    add     t2, t0, t2
    sd      t1, 0(t2)          /* For Zicclsm cross-page load with page_data2 */

    la      t0, page_data2
    li      t1, 0x99AABBCCDDEEFF00
    sd      t1, 0(t0)

    la      t0, page_vmid2
    li      t1, 0xCAFEBABEDEADBEEF
    sd      t1, 0(t0)

    la      t0, page_pbmt
    li      t1, 0x0F1E2D3C4B5A6978
    sd      t1, 0(t0)

    la      t0, page_sum_test
    li      t1, 0x5555666677778888
    sd      t1, 0(t0)

    la      t0, napot_buf
    li      t1, 0x5000
    add     t0, t0, t1
    li      t1, 0xA1B2C3D4E5F60718
    sd      t1, 0(t0)

    /* === Build G-stage VMID 1 (Sv39x4 at g_root_vmid1) === */
    /* Identity map 1 GiB at GPA 0x8000_0000 (vpn2 = 2) so all code & RAM labels run cleanly. */
    li      t1, 1
    slli    t1, t1, 31         /* 0x8000_0000 */
    MAKE_PTE t2, t1, PTE_RWXU
    la      t0, g_root_vmid1
    sd      t2, 16(t0)         /* vpn2=2 -> 0x8000_0000 gigapage */

    /* Map GPA 0x1000_0000.. region via vpn2=0, vpn1=128 (0x1000_0000 >> 21 = 128) */
    la      t1, g_l1
    MAKE_PTE t2, t1, PTE_V
    sd      t2, 0(t0)          /* g_root_vmid1[0] -> g_l1 */

    la      t0, g_l1
    la      t1, g_l0
    MAKE_PTE t2, t1, PTE_V
    li      t3, 128 * 8
    add     t3, t0, t3
    sd      t2, 0(t3)          /* g_l1[128] -> g_l0 (GPA 0x1000_0000..0x101F_FFFF) */

    la      t0, g_l0
    /* vpn0=0 (GPA 0x1000_0000) -> page_data1 (RWXU) */
    la      t1, page_data1
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 0(t0)
    /* vpn0=1 (GPA 0x1000_1000) -> page_data2 (RWXU) */
    la      t1, page_data2
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 8(t0)
    /* vpn0=2 (GPA 0x1000_2000) -> UNMAPPED (0) */
    /* vpn0=3 (GPA 0x1000_3000) -> page_sum_test WITHOUT U=1 (PTE_R|PTE_W|PTE_A|PTE_D) */
    la      t1, page_sum_test
    MAKE_PTE t2, t1, (PTE_V | PTE_R | PTE_W | PTE_A | PTE_D)
    sd      t2, 24(t0)
    /* vpn0=4 (GPA 0x1000_4000) -> page_pbmt with X=1, R=0, U=1, PBMT=2 (bits [62:61]=2) */
    la      t1, page_pbmt
    MAKE_PTE t2, t1, (PTE_V | PTE_X | PTE_U | PTE_A | PTE_D)
    li      t3, 2
    slli    t3, t3, 61
    or      t2, t2, t3
    sd      t2, 32(t0)
    /* vpn0=5 (GPA 0x1000_5000) -> vs_l0_ro (R|U|A|D, NO W! Used for StoreGPF & VS PTE write GPF) */
    la      t1, vs_l0_ro
    MAKE_PTE t2, t1, (PTE_V | PTE_R | PTE_U | PTE_A | PTE_D)
    sd      t2, 40(t0)
    /* vpn0=6..7 UNMAPPED (0x1000_7000 is unmapped VS PT GPA for walk read GPF tinst=0x3000) */
    /* vpn0=8..10 -> vs_root, vs_l1, vs_l0 */
    la      t1, vs_root
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 64(t0)
    la      t1, vs_l1
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 72(t0)
    la      t1, vs_l0
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 80(t0)
    /* vpn0=16..31 (GPA 0x1001_0000..0x1001_FFFF) -> 64 KiB Svnapot leaf at napot_buf! */
    la      t1, napot_buf
    srli    t2, t1, 12
    ori     t2, t2, 8          /* PPN[3:0] = 0b1000 */
    slli    t2, t2, 10
    ori     t2, t2, PTE_RWXU
    li      t3, 1
    slli    t3, t3, 63         /* N=1 bit 63 */
    or      t2, t2, t3
    li      t3, 16 * 8
    add     t4, t0, t3
    li      t5, 16
2:
    sd      t2, 0(t4)
    addi    t4, t4, 8
    addi    t5, t5, -1
    bnez    t5, 2b

    /* === Build G-stage VMID 2 (Sv39x4 at g_root_vmid2) mapping SAME GPA 0x1000_0000 -> page_vmid2 === */
    li      t1, 1
    slli    t1, t1, 31
    MAKE_PTE t2, t1, PTE_RWXU
    la      t0, g_root_vmid2
    sd      t2, 16(t0)         /* code identity 1 GiB */
    la      t1, g2_l1
    MAKE_PTE t2, t1, PTE_V
    sd      t2, 0(t0)
    la      t0, g2_l1
    la      t1, g2_l0
    MAKE_PTE t2, t1, PTE_V
    li      t3, 128 * 8
    add     t3, t0, t3
    sd      t2, 0(t3)
    la      t0, g2_l0
    la      t1, page_vmid2
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 0(t0)          /* GPA 0x1000_0000 -> page_vmid2! */
    la      t1, vs_root
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 64(t0)
    la      t1, vs_l1
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 72(t0)
    la      t1, vs_l0
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 80(t0)

    /* === Build VS-stage (Sv39 at vs_root) using GPAs 0x8000_0000 and 0x1000_8000.. === */
    li      t1, 1
    slli    t1, t1, 31
    MAKE_PTE t2, t1, PTE_RWX   /* U=0, R|W|X|A|D -> VS executes 0x8000_xxxx */
    la      t0, vs_root
    sd      t2, 16(t0)
    li      t1, 0x10009000     /* GPA of vs_l1 */
    MAKE_PTE t2, t1, PTE_V
    sd      t2, 0(t0)          /* vs_root[0] -> vs_l1 */

    la      t0, vs_l1
    li      t1, 0x1000A000     /* GPA of vs_l0 */
    MAKE_PTE t2, t1, PTE_V
    li      t3, 128 * 8
    add     t3, t0, t3
    sd      t2, 0(t3)          /* vs_l1[128] -> vs_l0 (VA 0x1000_0000..0x101F_FFFF) */
    /* vs_l1[129] (VA 0x1020_0000) -> GPA 0x1000_5000 (vs_l0_ro, read-only in G-stage!) */
    li      t1, 0x10005000
    MAKE_PTE t2, t1, PTE_V
    sd      t2, 8(t3)
    /* vs_l0_ro[0]: A=0 valid leaf -> triggers VS PTE walk A-bit write GPF (tinst=0x3020)! */
    la      t4, vs_l0_ro
    li      t1, 0x10000000
    MAKE_PTE t2, t1, (PTE_V | PTE_R | PTE_W)
    sd      t2, 0(t4)

    la      t0, vs_l0
    /* VA 0x1000_0000 (vpn0=0) -> GPA 0x1000_0000 (RWX, U=0) */
    li      t1, 0x10000000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 0(t0)
    /* VA 0x1000_1000 (vpn0=1) -> GPA 0x1000_1000 (RWXU, U=1 for hlv U-mode HU=1 & cross-page) */
    li      t1, 0x10001000
    MAKE_PTE t2, t1, PTE_RWXU
    sd      t2, 8(t0)
    /* VA 0x1000_2000 (vpn0=2) -> GPA 0x1000_2000 (unmapped in G-stage -> Load/InstGPF!) */
    li      t1, 0x10002000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 16(t0)
    /* VA 0x1000_3000 (vpn0=3) -> GPA 0x1000_3000 (G-stage U=0) */
    li      t1, 0x10003000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 24(t0)
    /* VA 0x1000_4000 (vpn0=4) -> GPA 0x1000_4000 (G-stage X=1,R=0,PBMT=2) */
    li      t1, 0x10004000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 32(t0)
    /* VA 0x1000_5000 (vpn0=5) -> GPA 0x1000_5000 (G-stage R-only -> StoreGPF 23) */
    li      t1, 0x10005000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 40(t0)
    /* VA 0x1000_6000 (vpn0=6) -> INVALID in VS (0 -> LoadPageFault 13) */
    /* VA 0x1000_7000 (vpn0=7) -> R=1, U=1, X=0 in VS (for hlvx X=0 -> LoadPageFault 13) */
    li      t1, 0x10000000
    MAKE_PTE t2, t1, (PTE_V | PTE_R | PTE_U | PTE_A | PTE_D)
    sd      t2, 56(t0)
    /* VA 0x1000_8000 (vpn0=8) -> GPA 0x1001_5000 (Svnapot 64K!) */
    li      t1, 0x10015000
    MAKE_PTE t2, t1, PTE_RWX
    sd      t2, 64(t0)
    /* VA 0x1000_9000 (vpn0=9) -> unmapped vs_l1? No, use vs_l1[130] (VA 0x1040_0000) -> GPA 0x1000_7000 (unmapped for VS walk READ GPF tinst=0x3000!) */
    la      t0, vs_l1
    li      t1, 0x10007000
    MAKE_PTE t2, t1, PTE_V
    li      t3, 130 * 8
    add     t3, t0, t3
    sd      t2, 0(t3)

    /* === Enable menvcfg.PBMTE (bit 62), leave henvcfg.PBMTE=0 === */
    li      t0, 1
    slli    t0, t0, 62
    csrw    CSR_MENVCFG, t0
    csrw    CSR_HENVCFG, zero

    /* Set hgatp = Sv39x4, VMID=1, g_root_vmid1; vsatp = Sv39, vs_root GPA (0x1000_8000) */
    li      t0, 8
    slli    t0, t0, 60
    li      t1, 1
    slli    t1, t1, 44
    or      t0, t0, t1
    la      t1, g_root_vmid1
    srli    t1, t1, 12
    or      t0, t0, t1
    csrw    CSR_HGATP, t0

    li      t0, 8
    slli    t0, t0, 60
    li      t1, 0x10008000
    srli    t1, t1, 12
    or      t0, t0, t1
    csrw    CSR_VSATP, t0

    hfence.vvma zero, zero
    hfence.gvma zero, zero

    /* === 2. All 13 hlv/hlvx/hsv instructions from M-mode (SPVP=1) === */
    li      t0, (1 << 8)       /* hstatus.SPVP = 1 */
    csrw    CSR_HSTATUS, t0
    li      a0, 0x10000000

    hlv.b   t1, (a0)
    SIG_U64 t1                 /* 4 */
    hlv.bu  t1, (a0)
    SIG_U64 t1                 /* 5 */
    hlv.h   t1, (a0)
    SIG_U64 t1                 /* 6 */
    hlv.hu  t1, (a0)
    SIG_U64 t1                 /* 7 */
    hlvx.hu t1, (a0)
    SIG_U64 t1                 /* 8 */
    hlv.w   t1, (a0)
    SIG_U64 t1                 /* 9 */
    hlv.wu  t1, (a0)
    SIG_U64 t1                 /* 10 */
    hlvx.wu t1, (a0)
    SIG_U64 t1                 /* 11 */
    hlv.d   t1, (a0)
    SIG_U64 t1                 /* 12 */
    /* hlv.d x0, (a0) must leave x0 == 0 */
    hlv.d   x0, (a0)
    mv      t1, x0
    SIG_U64 t1                 /* 13: 0 */

    /* Svnapot 64 KiB read via hlv.d at VA 0x1000_8000 */
    li      a1, 0x10008000
    hlv.d   t1, (a1)
    SIG_U64 t1                 /* 14: 0xA1B2C3D4E5F60718 */

    /* Cross-page Zicclsm misaligned hlv.d at 0x1000_0FFC (page_data1 + U=1 page_data2):
       enable vsstatus.SUM=1 for SPVP=1 access and fail immediately on any unexpected trap. */
    li      t0, (1 << 18)
    csrs    CSR_VSSTATUS, t0
    li      s2, -1
    li      a1, 0x10000FFC
    hlv.d   t1, (a1)
    li      t3, -1
    bne     s2, t3, m4b_fail
    SIG_U64 t1                 /* 15: 0xDDEEFF0011223344 */

    /* All 4 hsv.* instructions on VA 0x1000_1000 (page_data2) and read back */
    li      a1, 0x10001000
    li      t2, 0x123456789ABCDEF0
    hsv.d   t2, (a1)
    hlv.d   t1, (a1)
    bne     s2, t3, m4b_fail
    SIG_U64 t1                 /* 16: 0x123456789ABCDEF0 */
    li      t2, 0xAABBCCDD
    hsv.w   t2, (a1)
    li      t2, 0x5566
    hsv.h   t2, (a1)
    li      t2, 0x77
    hsv.b   t2, (a1)
    hlv.d   t1, (a1)
    bne     s2, t3, m4b_fail
    SIG_U64 t1                 /* 17: 0x12345678AABB5577 */
    csrc    CSR_VSSTATUS, t0

    /* hlvx.hu ignores MXR and checks X=1 (VA 0x1000_7000 has R=1,U=1,X=0); set SUM=1 so only X=0 causes LoadPageFault (13) */
    li      t0, ((1 << 19) | (1 << 18)) /* MXR | SUM */
    csrs    mstatus, t0
    csrs    CSR_VSSTATUS, t0
    li      s2, -1
    li      s4, 0
    li      a1, 0x10007000
    hlvx.hu t1, (a1)
    SIG_U64 s2                 /* 18: 13 */
    SIG_U64 s4                 /* 19: mtval2=0 */
    csrc    mstatus, t0
    csrc    CSR_VSSTATUS, t0

    /* === 3. Faults in M-mode hlv/hsv: VS-PF, GPF, SUM ignored, MXR rule, walk read/write GPF === */
    /* 3a. GPF on final GPA (VA 0x1000_2000 -> GPA 0x1000_2000 unmapped) */
    li      s2, -1
    li      s3, 0
    li      s4, 0
    li      s5, 0
    li      a1, 0x10002000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 20: 21 */
    SIG_U64 s3                 /* 21: mtval = 0x1000_2000 */
    SIG_U64 s4                 /* 22: mtval2 = 0x1000_2000 >> 2 */
    SIG_U64 s5                 /* 23: mtinst = 0 */

    /* 3b. G-stage ignores SUM even when mstatus.SUM=1 & vsstatus.SUM=1 (VA 0x1000_3000) */
    li      t0, (1 << 18)
    csrs    mstatus, t0
    csrs    CSR_VSSTATUS, t0
    li      s2, -1
    li      s4, 0
    li      a1, 0x10003000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 24: 21 */
    SIG_U64 s4                 /* 25: 0x1000_3000 >> 2 */
    csrc    mstatus, t0
    csrc    CSR_VSSTATUS, t0

    /* 3c. Svpbmt PBMT=2 + X-only G-stage page (VA 0x1000_4000): vsstatus.MXR=1 fails (21), mstatus.MXR=1 succeeds! */
    li      t0, (1 << 19)
    csrs    CSR_VSSTATUS, t0
    li      s2, -1
    li      a1, 0x10004000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 26: 21 */
    csrs    mstatus, t0
    li      s2, -1
    li      t3, -1
    hlv.d   t1, (a1)
    bne     s2, t3, m4b_fail
    SIG_U64 t1                 /* 27: 0x0F1E2D3C4B5A6978 */
    csrc    mstatus, t0
    csrc    CSR_VSSTATUS, t0

    /* 3d. StoreAmoGuestPageFault (23) via hsv.w to R-only G-stage GPA 0x1000_5000 */
    li      s2, -1
    li      s4, 0
    li      s5, 0
    li      a1, 0x10005000
    hsv.w   t2, (a1)
    SIG_U64 s2                 /* 28: 23 */
    SIG_U64 s4                 /* 29: 0x1000_5000 >> 2 */
    SIG_U64 s5                 /* 30: 0 */

    /* 3e. VS PTE walk READ GPF (VA 0x1040_0000 -> pte_gpa 0x1000_7000) -> tinst = 0x3000 */
    li      s2, -1
    li      s4, 0
    li      s5, 0
    li      a1, 0x10400000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 31: 21 */
    SIG_U64 s4                 /* 32: 0x1000_7000 >> 2 */
    SIG_U64 s5                 /* 33: 0x3000 */

    /* 3f. VS PTE walk A/D WRITE GPF (VA 0x1020_0000 -> pte_gpa 0x1000_5000) -> tinst = 0x3020 */
    li      s2, -1
    li      s4, 0
    li      s5, 0
    li      a1, 0x10200000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 34: 21 */
    SIG_U64 s4                 /* 35: 0x1000_5000 >> 2 */
    SIG_U64 s5                 /* 36: 0x3020 */

    /* 3g. Implicit VS PTE read ignores mstatus.MXR: clear R/W on g_l0[8] (keep X|U|A|D), set mstatus.MXR=1 -> LoadGuestPageFault (21) with tinst=0x3000 */
    la      s8, g_l0
    ld      s9, 8*8(s8)        /* save original g_l0[8] (s8/s9 preserved across m4b_m_trap) */
    li      t6, ~0x6           /* clear R (bit 1) and W (bit 2), keep V|X|U|A|D */
    and     t6, s9, t6
    sd      t6, 8*8(s8)
    .word   0x62000073         /* hfence.gvma */
    .word   0x22000073         /* hfence.vvma */
    li      t0, (1 << 19)      /* mstatus.MXR */
    csrs    mstatus, t0
    li      s2, -1
    li      s4, 0
    li      s5, 0
    li      a1, 0x10000000
    hlv.d   t1, (a1)
    SIG_U64 s2                 /* 37: 21 */
    SIG_U64 s4                 /* 38: 0x1000_8000 >> 2 = 0x0400_2000 */
    SIG_U64 s5                 /* 39: 0x3000 */
    csrc    mstatus, t0
    sd      s9, 8*8(s8)        /* restore g_l0[8] */
    .word   0x62000073         /* hfence.gvma */

    /* === 4. U-mode hlv with HU=0 (Illegal=2) vs HU=1 + HUPMM=11 + SPVP=0 (succeeds!) === */
    li      t0, (1 << 8)       /* SPVP=1, HU=0 */
    csrw    CSR_HSTATUS, t0
    ENTER_UMODE_FROM_M umode_hu0
umode_hu0:
    li      a1, 0x10001000
    hlv.b   t1, (a1)           /* traps IllegalInstruction (2) */
    ecall                      /* back to M-mode */
    SIG_U64 s2                 /* 37: 2 */

    /* Now HU=1 (bit 9), SPVP=0, HUPMM=11 (bits 49:48 = 3 -> PMLEN=16) */
    li      t0, 3
    slli    t0, t0, 48
    li      t1, (1 << 9)
    or      t0, t0, t1
    csrw    CSR_HSTATUS, t0
    ENTER_UMODE_FROM_M umode_hu1
umode_hu1:
    /* Tagged upper bits 0xCAFE_0000_1000_1000 (U=1 page) -> masked to 0x1000_1000! */
    li      t2, 0xCAFE
    slli    t2, t2, 48
    li      a1, 0x10001000
    or      a1, a1, t2
    hlv.d   t1, (a1)
    ecall                      /* back to M-mode */
    SIG_U64 t1                 /* 38 */

    /* === 5. HS-mode TVM, delegating GPFs (20, 21, 23) to HS, hfence/hinval & VS-mode V=1 === */
    li      t0, (1 << 20) | (1 << 21) | (1 << 23)
    csrw    medeleg, t0
    li      t0, (1 << 20)      /* mstatus.TVM = 1 */
    csrs    mstatus, t0
    ENTER_SMODE hsmode_tvm
hsmode_tvm:
    /* In HS-mode with mstatus.TVM=1: vvma instructions are legal, gvma instructions trap IllegalInstruction (2)! */
    hfence.vvma zero, zero     /* succeeds */
    sfence.w.inval
    hinval.vvma a0, zero       /* succeeds */
    sfence.inval.ir
    li      s2, 0
    hfence.gvma zero, zero     /* traps IllegalInstruction (2) to M-mode */
    SIG_U64 s2                 /* 39: 2 */
    li      s2, 0
    hinval.gvma zero, zero     /* traps IllegalInstruction (2) to M-mode */
    SIG_U64 s2                 /* 40: 2 */
    ecall                      /* back to M-mode */

    li      t0, (1 << 20)      /* clear mstatus.TVM */
    csrc    mstatus, t0

    /* Drop to VS-mode (MPV=1, MPP=1) with medeleg[20|21|23]=1 -> HS-mode handles GPFs! */
    li      t0, 1
    slli    t0, t0, 39         /* MPV */
    li      t1, (1 << 11)      /* MPP=S */
    or      t0, t0, t1
    csrs    mstatus, t0
    la      t0, vsmode_entry
    csrw    mepc, t0
    mret
vsmode_entry:
    /* In V=1 VS-mode: load valid mapped 0x1000_0000 via two-stage translation */
    li      a1, 0x10000000
    ld      t1, 0(a1)
    SIG_U64 t1                 /* 41 */
    sfence.vma zero, zero
    /* hfence.vvma & hlv.b in V=1 trap VirtualInstruction (22) to M-mode */
    li      s2, 0
    hfence.vvma zero, zero
    SIG_U64 s2                 /* 42: 22 */
    li      s2, 0
    hlv.b   t1, (a1)
    SIG_U64 s2                 /* 43: 22 */
    /* Final GPA LoadGPF delegated to HS -> htval, htinst=0, hstatus.GVA=1! */
    li      a1, 0x10002000
    ld      t1, 0(a1)
    SIG_U64 s2                 /* 44: 21 */
    SIG_U64 s4                 /* 45: htval = 0x1000_2000 >> 2 */
    SIG_U64 s5                 /* 46: htinst = 0 */
    li      t3, (1 << 6)       /* hstatus.GVA */
    and     t3, s6, t3
    SIG_U64 t3                 /* 47: 0x40 */
    /* InstructionGuestPageFault (20) delegated to HS via jalr to VA 0x1000_2000 */
    la      s7, after_vs_inst_gpf
    li      a1, 0x10002000
    jalr    zero, 0(a1)
after_vs_inst_gpf:
    SIG_U64 s2                 /* 48: 20 */
    SIG_U64 s3                 /* 49: stval = 0x1000_2000 */
    SIG_U64 s4                 /* 50: htval = 0x1000_2000 >> 2 */
    SIG_U64 s5                 /* 51: htinst = 0 */
    ecall                      /* EcallVs (10) -> M-mode */

    /* === 6. VMID switch & GPA zero-extension fault under MPRV+MPV === */
    li      t0, 8
    slli    t0, t0, 60
    li      t1, 2
    slli    t1, t1, 44         /* VMID = 2 */
    or      t0, t0, t1
    la      t1, g_root_vmid2
    srli    t1, t1, 12
    or      t0, t0, t1
    csrw    CSR_HGATP, t0
    li      a1, 0x10000000
    hlv.d   t1, (a1)
    SIG_U64 t1                 /* 52: 0xCAFEBABEDEADBEEF */

    /* MPRV=1, MPV=1, MPP=S with vsatp=Bare and GPA bit 41 set -> LoadGuestPageFault (21) zero-ext check! */
    csrw    CSR_VSATP, zero
    li      t0, 1
    slli    t0, t0, 39         /* MPV */
    li      t1, (1 << 17) | (1 << 11) /* MPRV | MPP=S */
    or      t0, t0, t1
    csrs    mstatus, t0
    li      a1, 1
    slli    a1, a1, 41
    ld      t1, 0(a1)
    SIG_U64 s2                 /* 53: 21 */
    SIG_U64 s4                 /* 54: mtval2 = (1 << 41) >> 2 */

    PRIV_DIFF_HALT_PASS

/* Custom M4-B M/HS trap handlers capturing (cause, tval, tval2, tinst, status) */
    .balign 4
m4b_m_trap:
    csrr    t5, mcause
    li      t4, 8
    beq     t5, t4, 90f
    li      t4, 9
    beq     t5, t4, 90f
    li      t4, 10
    beq     t5, t4, 90f
    addi    s1, s1, 1
    mv      s2, t5
    csrr    s3, mtval
    csrr    s4, CSR_MTVAL2
    csrr    s5, CSR_MTINST
    csrr    s6, mstatus
    bnez    s7, 85f
    csrr    t5, mepc
    addi    t5, t5, 4
    csrw    mepc, t5
    mret
85:
    li      t4, 1
    slli    t4, t4, 39
    csrc    mstatus, t4
    li      t4, (3 << 11)
    csrs    mstatus, t4
    csrw    mepc, s7
    li      s7, 0
    mret
90:
    li      t4, 1
    slli    t4, t4, 39
    csrc    mstatus, t4
    li      t4, (3 << 11)
    csrs    mstatus, t4
    csrr    t5, mepc
    addi    t5, t5, 4
    csrw    mepc, t5
    mret

    .balign 4
m4b_s_trap:
    addi    s1, s1, 1
    csrr    s2, scause
    csrr    s3, stval
    csrr    s4, CSR_HTVAL
    csrr    s5, CSR_HTINST
    csrr    s6, CSR_HSTATUS
    bnez    s7, 95f
    csrr    t5, sepc
    addi    t5, t5, 4
    csrw    sepc, t5
    sret
95:
    csrw    sepc, s7
    li      s7, 0
    sret

    PRIV_DIFF_HANDLERS_AND_DATA 57

    .section .data
    .balign 16384
g_root_vmid1:
    .space 16384
    .balign 16384
g_root_vmid2:
    .space 16384
    .balign 4096
g_l1:
    .space 4096
    .balign 4096
g_l0:
    .space 4096
    .balign 4096
g2_l1:
    .space 4096
    .balign 4096
g2_l0:
    .space 4096
    .balign 4096
vs_root:
    .space 4096
    .balign 4096
vs_l1:
    .space 4096
    .balign 4096
vs_l0:
    .space 4096
    .balign 4096
vs_l0_ro:
    .space 4096
    .balign 65536
napot_buf:
    .space 65536
    .balign 4096
page_data1:
    .space 4096
    .balign 4096
page_data2:
    .space 4096
    .balign 4096
page_vmid2:
    .space 4096
    .balign 4096
page_pbmt:
    .space 4096
    .balign 4096
page_sum_test:
    .space 4096
