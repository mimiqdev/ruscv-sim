/* M4-A Sail 0.17.1 differential test for hstatus.HUPMM (bits 49:48) and
 * henvcfg.PMM (bits 33:32) when H + Smnpm/Ssnpm (pointer masking) are enabled.
 */
#include "../priv_m3b_diff_tests/priv_diff_macros.h"

#define CSR_MISA    0x301
#define CSR_HSTATUS 0x600
#define CSR_HENVCFG 0x60A

    .section .text.init
    .option norvc
    .globl _start
_start:
    j       rvtest_entry_point

    .balign 4
    .globl rvtest_entry_point
rvtest_entry_point:
    PRIV_DIFF_INIT
    /* Fail cleanly via tohost when H extension is absent. */
    csrr    t0, CSR_MISA
    andi    t0, t0, (1 << 7)
    bnez    t0, 1f
hupmm_fail:
    li      x1, 3
    la      t0, tohost
0:
    sw      x1, 0(t0)
    sw      x0, 4(t0)
    j       0b
1:
    /* 1. hstatus.HUPMM WARL (bits 49:48): 0b11, 0b01 retains, 0b10, 0b01 retains, 0b00, 0b01 retains */
    li      t0, 3
    slli    t0, t0, 48
    csrw    CSR_HSTATUS, t0
    csrr    t1, CSR_HSTATUS
    li      t2, 0x0003000200000000
    bne     t1, t2, hupmm_fail
    SIG_U64 t1

    li      t0, 1
    slli    t0, t0, 48
    csrw    CSR_HSTATUS, t0
    SIG_CSR CSR_HSTATUS       /* retains 0x0003_0002_0000_0000 */

    li      t0, 2
    slli    t0, t0, 48
    csrw    CSR_HSTATUS, t0
    SIG_CSR CSR_HSTATUS       /* 0x0002_0002_0000_0000 */

    li      t0, 1
    slli    t0, t0, 48
    csrw    CSR_HSTATUS, t0
    SIG_CSR CSR_HSTATUS       /* retains 0x0002_0002_0000_0000 */

    csrw    CSR_HSTATUS, zero
    SIG_CSR CSR_HSTATUS       /* 0x0000_0002_0000_0000 */

    li      t0, 1
    slli    t0, t0, 48
    csrw    CSR_HSTATUS, t0
    SIG_CSR CSR_HSTATUS       /* retains 0x0000_0002_0000_0000 */

    /* 2. henvcfg.PMM WARL (bits 33:32) */
    li      t0, 3
    slli    t0, t0, 32
    csrw    CSR_HENVCFG, t0
    SIG_CSR CSR_HENVCFG

    li      t0, 1
    slli    t0, t0, 32
    csrw    CSR_HENVCFG, t0
    SIG_CSR CSR_HENVCFG       /* retains 3 << 32 */

    li      t0, 2
    slli    t0, t0, 32
    csrw    CSR_HENVCFG, t0
    SIG_CSR CSR_HENVCFG

    csrw    CSR_HENVCFG, zero
    SIG_CSR CSR_HENVCFG

    PRIV_DIFF_HALT_PASS
    PRIV_DIFF_HANDLERS_AND_DATA 10
