/* Adapted from ACT4 a7c9930 config/sail/sail-rv64-max/rvmodel_macros.h.
 * SPDX-License-Identifier: BSD-3-Clause
 *
 * Privileged / Sv39 selection macros. ACT4's rvtest_setup.h emits interrupt
 * stub routines in .text.rvmodel whenever rvtest_mtrap_routine is defined;
 * those stubs fail closed with RVMODEL_HALT_FAIL if unexpectedly invoked.
 */
#ifndef _RVMODEL_MACROS_H
#define _RVMODEL_MACROS_H
#define RVMODEL_DATA_SECTION \
  .pushsection .tohost,"aw",@progbits; \
  .balign 8; .global tohost; tohost: .dword 0; \
  .balign 8; .global fromhost; fromhost: .dword 0; \
  .popsection
#define RVMODEL_BOOT
#define RVMODEL_HALT_PASS \
  li x1, 1; la t0, tohost; sd x1, 0(t0); 1: j 1b;
#define RVMODEL_HALT_FAIL \
  li x1, 3; la t0, tohost; sd x1, 0(t0); 1: j 1b;
/* Diagnostics are intentionally suppressed; failure still writes HTIF 3. */
#define RVMODEL_IO_INIT(_R1, _R2, _R3)
#define RVMODEL_IO_WRITE_STR(_R1, _R2, _R3, _STR_PTR)
#define RVMODEL_ACCESS_FAULT_ADDRESS 0x00000000
#define RVMODEL_INTERRUPT_LATENCY 0
#define RVMODEL_TIMER_INT_SOON_DELAY 0
#define RVMODEL_SET_MEXT_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_CLR_MEXT_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_SET_MSW_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_CLR_MSW_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_SET_SEXT_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_CLR_SEXT_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_SET_SSW_INT(_R1, _R2) RVMODEL_HALT_FAIL
#define RVMODEL_CLR_SSW_INT(_R1, _R2) RVMODEL_HALT_FAIL
#endif
