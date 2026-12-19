/*
 * Pure RV64 bare-metal BootROM firmware for `ruscv-ref-soc` (ADR-0006 §3.3.1, §6.2).
 *
 * Executes directly from executable read-only BootRom at 0x0001_0000 on every
 * reset (POR, SW_RESET, WDT_RESET, NDM_RESET):
 *   1. Polls CrgSyscon.CLK_PLL_STATUS until locked/ready.
 *   2. Reads RESET_CAUSE (without clearing, so Linux can inspect it too),
 *      64-bit BOOT_STRAPS, and CLINT.mtime, printing a diagnostic banner on UART0.
 *   3. Validates the 64-byte BootFlashHeader ("RVSFLASH", version 1) at 0x2000_0000.
 *   4. Copies OpenSBI v1.9 fw_dynamic.bin -> 0x8000_0000, DTB -> 0x8700_0000,
 *      Linux Image -> 0x8000_0000 + kernel_load_offset, and initrd -> 0x8500_0000
 *      using an 8x-unrolled 64-bit aligned copy loop with byte-tail fallback.
 *   5. Writes the 48-byte little-endian struct fw_dynamic_info at 0x8710_0000
 *      (boot_hart = 0) and a 16-byte (dtb_paddr, fw_dynamic_info_paddr)
 *      shared handoff block at 0x8710_0100.
 *   6. Executes FENCE + FENCE.I and releases secondary harts 1..num_harts-1
 *      (num_harts = straps & 0xff, validated in 1..=32) via CrgSyscon into
 *      secondary_trampoline.
 *   7. Seeds Hart 0 (a0 = 0, a1 = dtb_paddr, a2 = fw_dynamic_info_paddr) and
 *      jumps to OpenSBI fw_dynamic.bin at 0x8000_0000.
 */

.equ CRG_BASE,                0x00100000
.equ CRG_SYSCON_POWEROFF,     0x000
.equ CRG_CLK_PLL_STATUS,      0x008
.equ CRG_RESET_CAUSE,         0x00C
.equ CRG_BOOT_STRAPS_LO,      0x010
.equ CRG_HART_WINDOW_BASE,    0x100
.equ CRG_HART_WINDOW_STRIDE,  0x10
.equ CRG_HART_BOOT_ADDR_OFF,  0x00
.equ CRG_HART_CTRL_OFF,       0x08
.equ CRG_PLL_READY_MASK,      0x3
.equ CRG_HART_CTRL_START,     1
.equ SYSCON_FAIL_CODE_1,      0x00013333

.equ CLINT_MTIME,             0x0200BFF8

.equ UART_BASE,               0x10000000
.equ UART_THR,                0x00
.equ UART_LSR,                0x05
.equ UART_LSR_THRE,           0x20

.equ FLASH_BASE,              0x20000000
.equ FLASH_WINDOW_SIZE,       0x02000000
.equ FLASH_HDR_MAGIC_OFF,     0x00
.equ FLASH_HDR_VER_OFF,       0x08
.equ FLASH_HDR_OPENSBI_OFF,   0x10
.equ FLASH_HDR_OPENSBI_SZ,    0x14
.equ FLASH_HDR_DTB_OFF,       0x18
.equ FLASH_HDR_DTB_SZ,        0x1C
.equ FLASH_HDR_KERNEL_OFF,    0x20
.equ FLASH_HDR_KERNEL_SZ,     0x24
.equ FLASH_HDR_INITRD_OFF,    0x28
.equ FLASH_HDR_INITRD_SZ,     0x2C
.equ FLASH_HDR_KLOAD_OFF,     0x30
.equ FLASH_MAGIC_EXPECTED,    0x4853414C46535652  /* "RVSFLASH" LE */
.equ FLASH_VER_EXPECTED,      1

.equ DRAM_BASE,               0x80000000
.equ DRAM_SIZE,               0x08000000          /* 128 MiB */
.equ INITRD_LOAD_OFF,         0x05000000
.equ DTB_LOAD_OFF,            0x07000000
.equ FWDYN_INFO_OFF,          0x07100000
.equ HANDOFF_END_OFF,         0x07100110          /* 48B fw_dynamic_info + 16B handoff @ +0x100 */
.equ INITRD_LOAD_ADDR,        0x85000000
.equ DTB_LOAD_ADDR,           0x87000000
.equ FWDYN_INFO_ADDR,         0x87100000
.equ HANDOFF_BLOCK_ADDR,      0x87100100
.equ MAX_SMP_HARTS,           32

.equ FWDYN_MAGIC,             0x4942534F          /* "OSBI" LE */
.equ FWDYN_VERSION,           2
.equ FWDYN_NEXT_MODE_S,       1

.equ RESET_CAUSE_POR,         1
.equ RESET_CAUSE_SW,          2
.equ RESET_CAUSE_WDT,         3
.equ RESET_CAUSE_NDM,         4

.section .text.entry, "ax"
.global _start
_start:
    csrr    t0, mhartid
    bnez    t0, secondary_trampoline

    /* 1. Poll CrgSyscon.CLK_PLL_STATUS until locked & ready. */
    li      s0, CRG_BASE
poll_pll:
    lw      t0, CRG_CLK_PLL_STATUS(s0)
    andi    t0, t0, CRG_PLL_READY_MASK
    li      t1, CRG_PLL_READY_MASK
    bne     t0, t1, poll_pll

    /* 2. Read RESET_CAUSE (preserve it for Linux), 64-bit BOOT_STRAPS, and CLINT.mtime. */
    lw      s1, CRG_RESET_CAUSE(s0)
    ld      s2, CRG_BOOT_STRAPS_LO(s0)
    li      t0, CLINT_MTIME
    ld      s3, 0(t0)

    /* Print banner. */
    la      a0, str_banner_prefix
    jal     ra, uart_puts

    li      t0, RESET_CAUSE_POR
    beq     s1, t0, cause_por
    li      t0, RESET_CAUSE_SW
    beq     s1, t0, cause_sw
    li      t0, RESET_CAUSE_WDT
    beq     s1, t0, cause_wdt
    li      t0, RESET_CAUSE_NDM
    beq     s1, t0, cause_ndm
    la      a0, str_cause_unknown
    j       print_cause
cause_por:
    la      a0, str_cause_por
    j       print_cause
cause_sw:
    la      a0, str_cause_sw
    j       print_cause
cause_wdt:
    la      a0, str_cause_wdt
    j       print_cause
cause_ndm:
    la      a0, str_cause_ndm
print_cause:
    jal     ra, uart_puts

    la      a0, str_lparen_hex
    jal     ra, uart_puts
    mv      a0, s1
    jal     ra, uart_put_hex64
    la      a0, str_straps
    jal     ra, uart_puts
    mv      a0, s2
    jal     ra, uart_put_hex64
    la      a0, str_mtime
    jal     ra, uart_puts
    mv      a0, s3
    jal     ra, uart_put_hex64
    la      a0, str_nl
    jal     ra, uart_puts

    /* 3. Validate BootFlashHeader at 0x2000_0000. */
    li      s4, FLASH_BASE
    ld      t0, FLASH_HDR_MAGIC_OFF(s4)
    li      t1, FLASH_MAGIC_EXPECTED
    bne     t0, t1, bad_flash
    lwu     t0, FLASH_HDR_VER_OFF(s4)
    li      t1, FLASH_VER_EXPECTED
    bne     t0, t1, bad_flash

    /* Read header fields. */
    lwu     s5, FLASH_HDR_OPENSBI_OFF(s4)
    lwu     s6, FLASH_HDR_OPENSBI_SZ(s4)
    lwu     s7, FLASH_HDR_DTB_OFF(s4)
    lwu     s8, FLASH_HDR_DTB_SZ(s4)
    lwu     s9, FLASH_HDR_KERNEL_OFF(s4)
    lwu     s10, FLASH_HDR_KERNEL_SZ(s4)
    lwu     s11, FLASH_HDR_KLOAD_OFF(s4)

    /* Require non-empty OpenSBI, DTB, and kernel payloads. */
    beqz    s6, bad_flash
    beqz    s8, bad_flash
    beqz    s10, bad_flash

    /* Check flash bounds for OpenSBI, DTB, kernel, and initrd. */
    li      t2, FLASH_WINDOW_SIZE
    add     t0, s5, s6
    bltu    t0, s5, bad_flash
    bgtu    t0, t2, bad_flash
    add     t0, s7, s8
    bltu    t0, s7, bad_flash
    bgtu    t0, t2, bad_flash
    add     t0, s9, s10
    bltu    t0, s9, bad_flash
    bgtu    t0, t2, bad_flash

    lwu     t3, FLASH_HDR_INITRD_OFF(s4)
    lwu     t4, FLASH_HDR_INITRD_SZ(s4)
    add     t0, t3, t4
    bltu    t0, t3, bad_flash
    bgtu    t0, t2, bad_flash

    /* Check kernel destination 8-byte alignment and all DRAM bounds/disjointness
     * BEFORE copying a single byte. */
    andi    t0, s11, 7
    bnez    t0, bad_flash

    li      t2, DRAM_SIZE
    /* OpenSBI: [0, s6) */
    bgtu    s6, t2, bad_flash
    /* Kernel: [s11, s11 + s10) */
    add     t0, s11, s10
    bltu    t0, s11, bad_flash
    bgtu    t0, t2, bad_flash
    /* DTB: [DTB_LOAD_OFF, DTB_LOAD_OFF + s8) */
    li      t1, DTB_LOAD_OFF
    add     t0, t1, s8
    bltu    t0, t1, bad_flash
    bgtu    t0, t2, bad_flash
    /* Handoff: [FWDYN_INFO_OFF, HANDOFF_END_OFF) */
    li      t0, HANDOFF_END_OFF
    bgtu    t0, t2, bad_flash
    /* Initrd (if present): [INITRD_LOAD_OFF, INITRD_LOAD_OFF + t4) */
    beqz    t4, dram_initrd_bounds_ok
    li      t1, INITRD_LOAD_OFF
    add     t0, t1, t4
    bltu    t0, t1, bad_flash
    bgtu    t0, t2, bad_flash
dram_initrd_bounds_ok:

    /* Pairwise disjointness checks (re-read initrd_sz via s4 when needed). */
    /* OpenSBI vs Kernel */
    li      a0, 0
    mv      a1, s6
    mv      a2, s11
    add     a3, s11, s10
    jal     ra, check_disjoint
    /* OpenSBI vs DTB */
    li      a0, 0
    mv      a1, s6
    li      a2, DTB_LOAD_OFF
    add     a3, a2, s8
    jal     ra, check_disjoint
    /* OpenSBI vs Handoff */
    li      a0, 0
    mv      a1, s6
    li      a2, FWDYN_INFO_OFF
    li      a3, HANDOFF_END_OFF
    jal     ra, check_disjoint
    /* Kernel vs DTB */
    mv      a0, s11
    add     a1, s11, s10
    li      a2, DTB_LOAD_OFF
    add     a3, a2, s8
    jal     ra, check_disjoint
    /* Kernel vs Handoff */
    mv      a0, s11
    add     a1, s11, s10
    li      a2, FWDYN_INFO_OFF
    li      a3, HANDOFF_END_OFF
    jal     ra, check_disjoint
    /* DTB vs Handoff */
    li      a0, DTB_LOAD_OFF
    add     a1, a0, s8
    li      a2, FWDYN_INFO_OFF
    li      a3, HANDOFF_END_OFF
    jal     ra, check_disjoint
    /* Checks involving optional Initrd */
    lwu     t4, FLASH_HDR_INITRD_SZ(s4)
    beqz    t4, dram_disjoint_ok
    /* OpenSBI vs Initrd */
    li      a0, 0
    mv      a1, s6
    li      a2, INITRD_LOAD_OFF
    add     a3, a2, t4
    jal     ra, check_disjoint
    /* Kernel vs Initrd */
    mv      a0, s11
    add     a1, s11, s10
    li      a2, INITRD_LOAD_OFF
    add     a3, a2, t4
    jal     ra, check_disjoint
    /* Initrd vs DTB */
    li      a0, INITRD_LOAD_OFF
    add     a1, a0, t4
    li      a2, DTB_LOAD_OFF
    add     a3, a2, s8
    jal     ra, check_disjoint
    /* Initrd vs Handoff */
    li      a0, INITRD_LOAD_OFF
    add     a1, a0, t4
    li      a2, FWDYN_INFO_OFF
    li      a3, HANDOFF_END_OFF
    jal     ra, check_disjoint
dram_disjoint_ok:

    /* 4. Copy payloads from BootFlash into DRAM. */
    add     a0, s4, s5
    li      a1, DRAM_BASE
    mv      a2, s6
    jal     ra, copy_mem

    add     a0, s4, s7
    li      a1, DTB_LOAD_ADDR
    mv      a2, s8
    jal     ra, copy_mem

    beqz    s10, skip_kernel
    add     a0, s4, s9
    li      a1, DRAM_BASE
    add     a1, a1, s11
    mv      a2, s10
    jal     ra, copy_mem
skip_kernel:

    lwu     t3, FLASH_HDR_INITRD_OFF(s4)
    lwu     t4, FLASH_HDR_INITRD_SZ(s4)
    beqz    t4, skip_initrd
    add     a0, s4, t3
    li      a1, INITRD_LOAD_ADDR
    mv      a2, t4
    jal     ra, copy_mem
skip_initrd:

    /* Print payload summary. */
    la      a0, str_loaded_opensbi
    jal     ra, uart_puts
    mv      a0, s6
    jal     ra, uart_put_hex64
    la      a0, str_loaded_dtb
    jal     ra, uart_puts
    mv      a0, s8
    jal     ra, uart_put_hex64
    la      a0, str_loaded_kernel
    jal     ra, uart_puts
    mv      a0, s10
    jal     ra, uart_put_hex64
    la      a0, str_loaded_initrd
    jal     ra, uart_puts
    lwu     a0, FLASH_HDR_INITRD_SZ(s4)
    jal     ra, uart_put_hex64
    la      a0, str_nl
    jal     ra, uart_puts

    /* 5. Write 48-byte little-endian struct fw_dynamic_info at FWDYN_INFO_ADDR. */
    li      t0, FWDYN_INFO_ADDR
    li      t1, FWDYN_MAGIC
    sd      t1, 0x00(t0)
    li      t1, FWDYN_VERSION
    sd      t1, 0x08(t0)
    li      t1, DRAM_BASE
    add     t1, t1, s11
    sd      t1, 0x10(t0)            /* next_addr = 0x8000_0000 + kernel_load_offset */
    li      t1, FWDYN_NEXT_MODE_S
    sd      t1, 0x18(t0)            /* next_mode = PRV_S (1) */
    sd      zero, 0x20(t0)          /* options = 0 */
    sd      zero, 0x28(t0)          /* boot_hart = 0 */

    /* Write shared (dtb_paddr, fw_dynamic_info_paddr) handoff block. */
    li      t0, HANDOFF_BLOCK_ADDR
    li      t1, DTB_LOAD_ADDR
    sd      t1, 0x00(t0)
    li      t1, FWDYN_INFO_ADDR
    sd      t1, 0x08(t0)

    /* Ensure all DRAM copies and handoff metadata are visible before release. */
    fence   rw, rw
    fence.i

    /* 6. Determine num_harts from straps[7:0] and enforce 1 <= num_harts <= 32. */
    andi    s5, s2, 0xFF
    beqz    s5, bad_harts
    li      t0, MAX_SMP_HARTS
    bgtu    s5, t0, bad_harts

    la      a0, str_jumping
    jal     ra, uart_puts
    mv      a0, s5
    jal     ra, uart_put_hex64
    la      a0, str_rparen_nl
    jal     ra, uart_puts

    li      t0, 1
    la      t1, secondary_trampoline
    li      t2, CRG_BASE + CRG_HART_WINDOW_BASE
    li      t3, CRG_HART_CTRL_START
release_loop:
    bgeu    t0, s5, release_done
    slli    t4, t0, 4
    add     t4, t2, t4
    sd      t1, CRG_HART_BOOT_ADDR_OFF(t4)
    sw      t3, CRG_HART_CTRL_OFF(t4)
    addi    t0, t0, 1
    j       release_loop
release_done:

    /* 7. Seed Hart 0 registers and jump to OpenSBI fw_dynamic.bin @ 0x8000_0000. */
    li      a0, 0
    li      a1, DTB_LOAD_ADDR
    li      a2, FWDYN_INFO_ADDR
    fence.i
    li      t0, DRAM_BASE
    jr      t0

secondary_trampoline:
    csrr    a0, mhartid
    li      t0, HANDOFF_BLOCK_ADDR
    ld      a1, 0x00(t0)
    ld      a2, 0x08(t0)
    fence.i
    li      t1, DRAM_BASE
    jr      t1

bad_flash:
    la      a0, str_err_flash
    jal     ra, uart_puts
    j       fail_poweroff

bad_harts:
    la      a0, str_err_harts
    jal     ra, uart_puts

fail_poweroff:
    li      t0, CRG_BASE
    li      t1, SYSCON_FAIL_CODE_1
    sw      t1, CRG_SYSCON_POWEROFF(t0)
1:  wfi
    j       1b

/* check_disjoint(a0=a_start, a1=a_end, a2=b_start, a3=b_end)
 * Fails closed to bad_flash if [a0, a1) and [a2, a3) overlap. */
check_disjoint:
    bgeu    a0, a3, 1f
    bgeu    a2, a1, 1f
    j       bad_flash
1:  ret

/*
 * copy_mem(src = a0, dst = a1, len = a2)
 * Copies 64 bytes per iteration (8x aligned 64-bit load/store) when both src
 * and dst are 8-byte aligned, then handles remaining 8-byte words and bytes.
 */
copy_mem:
    beqz    a2, copy_done
    or      t0, a0, a1
    andi    t0, t0, 7
    bnez    t0, copy_bytes

copy_64_loop:
    li      t0, 64
    bltu    a2, t0, copy_8_loop
    ld      t1, 0(a0)
    ld      t2, 8(a0)
    ld      t3, 16(a0)
    ld      t4, 24(a0)
    ld      t5, 32(a0)
    ld      t6, 40(a0)
    sd      t1, 0(a1)
    sd      t2, 8(a1)
    sd      t3, 16(a1)
    sd      t4, 24(a1)
    sd      t5, 32(a1)
    sd      t6, 40(a1)
    ld      t1, 48(a0)
    ld      t2, 56(a0)
    sd      t1, 48(a1)
    sd      t2, 56(a1)
    addi    a0, a0, 64
    addi    a1, a1, 64
    addi    a2, a2, -64
    j       copy_64_loop

copy_8_loop:
    li      t0, 8
    bltu    a2, t0, copy_bytes
    ld      t1, 0(a0)
    sd      t1, 0(a1)
    addi    a0, a0, 8
    addi    a1, a1, 8
    addi    a2, a2, -8
    j       copy_8_loop

copy_bytes:
    beqz    a2, copy_done
    lbu     t1, 0(a0)
    sb      t1, 0(a1)
    addi    a0, a0, 1
    addi    a1, a1, 1
    addi    a2, a2, -1
    j       copy_bytes

copy_done:
    ret

/* uart_puts(str = a0) */
uart_puts:
    li      t0, UART_BASE
1:  lbu     t1, 0(a0)
    beqz    t1, 3f
2:  lbu     t2, UART_LSR(t0)
    andi    t2, t2, UART_LSR_THRE
    beqz    t2, 2b
    sb      t1, UART_THR(t0)
    addi    a0, a0, 1
    j       1b
3:  ret

/* uart_put_hex64(val = a0) — prints "0x" followed by minimal hex digits (always >= 1). */
uart_put_hex64:
    li      t0, UART_BASE
    li      t1, '0'
20: lbu     t2, UART_LSR(t0)
    andi    t2, t2, UART_LSR_THRE
    beqz    t2, 20b
    sb      t1, UART_THR(t0)
    li      t1, 'x'
21: lbu     t2, UART_LSR(t0)
    andi    t2, t2, UART_LSR_THRE
    beqz    t2, 21b
    sb      t1, UART_THR(t0)

    li      t3, 60                  /* bit shift */
    li      t4, 0                   /* printed any non-zero nibble */
22: srl     t5, a0, t3
    andi    t5, t5, 0xF
    bnez    t5, 23f
    bnez    t4, 23f
    beqz    t3, 23f                 /* always emit final '0' */
    addi    t3, t3, -4
    j       22b
23: li      t4, 1
    li      t6, 10
    bltu    t5, t6, 24f
    addi    t5, t5, ('a' - 10)
    j       25f
24: addi    t5, t5, '0'
25: lbu     t2, UART_LSR(t0)
    andi    t2, t2, UART_LSR_THRE
    beqz    t2, 25b
    sb      t5, UART_THR(t0)
    beqz    t3, 26f
    addi    t3, t3, -4
    j       22b
26: ret

.section .rodata, "a"
str_banner_prefix:  .asciz "[BootROM] ruscv-ref-soc reset_cause="
str_cause_por:      .asciz "POR"
str_cause_sw:       .asciz "SW_RESET"
str_cause_wdt:      .asciz "WDT_RESET"
str_cause_ndm:      .asciz "NDM_RESET"
str_cause_unknown:  .asciz "UNKNOWN"
str_lparen_hex:     .asciz " ("
str_straps:         .asciz ") straps="
str_mtime:          .asciz " mtime="
str_loaded_opensbi: .asciz "[BootROM] loaded opensbi="
str_loaded_dtb:     .asciz " dtb="
str_loaded_kernel:  .asciz " kernel="
str_loaded_initrd:  .asciz " initrd="
str_jumping:        .asciz "[BootROM] jumping to OpenSBI fw_dynamic @ 0x80000000 (harts="
str_rparen_nl:      .asciz ")\n"
str_nl:             .asciz "\n"
str_err_flash:      .asciz "[BootROM] BOOTROM_FAIL: invalid_flash\n"
str_err_harts:      .asciz "[BootROM] BOOTROM_FAIL: invalid_harts (expected 1..32)\n"
