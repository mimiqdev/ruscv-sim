/* Derived from ACT4 0c9b3c9 config/cores/cva6/cv32a60x/rvmodel_macros.h.
 * SPDX-License-Identifier: BSD-3-Clause
 *
 * Uses HTIF tohost for pass/fail termination and ruscv-sim's standard CLINT
 * addresses (MSIP/MTIME/MTIMECMP). Diagnostics are suppressed.
 */
#ifndef _RVMODEL_MACROS_H
#define _RVMODEL_MACROS_H

#define RVMODEL_DATA_SECTION \
  .pushsection .tohost,"aw",@progbits; \
  .balign 8; .global tohost; tohost: .dword 0; \
  .balign 8; .global fromhost; fromhost: .dword 0; \
  .popsection

#define STANDARD_SM_SUPPORTED

#define RVMODEL_HALT_PASS \
  li x1, 1; \
  la t0, tohost; \
  write_tohost_pass: \
    sw x1, 0(t0); \
    sw x0, 4(t0); \
    j write_tohost_pass;

#define RVMODEL_HALT_FAIL \
  li x1, 3; \
  la t0, tohost; \
  write_tohost_fail: \
    sw x1, 0(t0); \
    sw x0, 4(t0); \
    j write_tohost_fail;

#define RVMODEL_IO_INIT(_R1, _R2, _R3)
#define RVMODEL_IO_WRITE_STR(_R1, _R2, _R3, _STR_PTR)

#define RVMODEL_ACCESS_FAULT_ADDRESS 0x00000000

#define RVMODEL_INTERRUPT_LATENCY 1
#define RVMODEL_TIMER_INT_SOON_DELAY 5000

#define RVMODEL_MTIME_ADDRESS     0x0200BFF8
#define RVMODEL_MTIMECMP_ADDRESS  0x02004000
#ifdef UDB_MSI_INTR_IMPL
#define RVMODEL_MSIP_ADDRESS      0x02000000
#endif

#ifdef SSCOFPMF_SUPPORTED
#define RVMODEL_HPM_COUNTER       3
#define RVMODEL_MHPMEVENT_VAL     0x1
#define RVMODEL_MHPMEVENT_CODE(_R1, _R2) \
  fence
#endif

#endif
