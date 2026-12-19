OUTPUT_ARCH(riscv)
ENTRY(_start)

MEMORY
{
    BOOTROM (rx) : ORIGIN = 0x00010000, LENGTH = 64K
}

SECTIONS
{
    . = 0x00010000;
    .text : {
        *(.text.entry)
        *(.text .text.*)
    } > BOOTROM

    .rodata : ALIGN(8) {
        *(.rodata .rodata.*)
    } > BOOTROM

    /DISCARD/ : {
        *(.comment)
        *(.note.*)
        *(.eh_frame*)
        *(.riscv.attributes)
    }
}
