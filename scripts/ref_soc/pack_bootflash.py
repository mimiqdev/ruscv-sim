#!/usr/bin/env python3
"""Pack a deterministic ruscv-ref-soc BootFlash image (<= 32 MiB).

Matches the 64-byte little-endian BootFlashHeader layout documented in
docs/platforms/ruscv-ref-soc-registers.md §5 and implemented in
src/platform/ref_soc_devices.rs.
"""

from __future__ import annotations

import argparse
import pathlib
import struct
import sys

MAGIC = b"RVSFLASH"
VERSION = 1
HEADER_SIZE = 64
ALIGN = 64
DEST_ALIGN = 8
MAX_FLASH_SIZE = 32 * 1024 * 1024
DEFAULT_RAM_SIZE = 0x0800_0000  # 128 MiB
DEFAULT_KERNEL_LOAD_OFFSET = 0x0020_0000
INITRD_LOAD_OFFSET = 0x0500_0000
DTB_LOAD_OFFSET = 0x0700_0000
HANDOFF_START_OFFSET = 0x0710_0000
HANDOFF_END_OFFSET = 0x0710_0110  # 48B fw_dynamic_info @ +0x000, 16B handoff @ +0x100


def align_up(value: int, align: int) -> int:
    return (value + align - 1) & ~(align - 1)


def validate_dram_layout(
    *,
    ram_size: int,
    opensbi_sz: int,
    dtb_sz: int,
    kernel_sz: int,
    initrd_sz: int,
    kernel_load_offset: int,
) -> list[str]:
    errors: list[str] = []
    if ram_size <= 0:
        return [f"invalid --ram-size {ram_size:#x}: must be positive"]
    if opensbi_sz <= 0:
        errors.append("opensbi payload must be non-empty")
    if dtb_sz <= 0:
        errors.append("dtb payload must be non-empty")
    if kernel_sz <= 0:
        errors.append("kernel payload must be non-empty")
    if kernel_load_offset < 0 or kernel_load_offset > 0xFFFF_FFFF:
        errors.append(
            f"kernel load offset {kernel_load_offset:#x} out of 32-bit range"
        )
    elif (kernel_load_offset & (DEST_ALIGN - 1)) != 0:
        errors.append(
            f"kernel load offset {kernel_load_offset:#x} is not {DEST_ALIGN}-byte aligned"
        )

    regions: list[tuple[str, int, int]] = [
        ("opensbi", 0, opensbi_sz),
        ("kernel", kernel_load_offset, kernel_load_offset + kernel_sz),
        ("dtb", DTB_LOAD_OFFSET, DTB_LOAD_OFFSET + dtb_sz),
        ("handoff", HANDOFF_START_OFFSET, HANDOFF_END_OFFSET),
    ]
    if initrd_sz > 0:
        regions.append(("initrd", INITRD_LOAD_OFFSET, INITRD_LOAD_OFFSET + initrd_sz))

    for name, start, end in regions:
        if start < 0 or end < start or end > ram_size:
            errors.append(
                f"DRAM region '{name}' [{start:#x}, {end:#x}) exceeds DRAM size {ram_size:#x}"
            )

    for i in range(len(regions)):
        name_a, start_a, end_a = regions[i]
        for j in range(i + 1, len(regions)):
            name_b, start_b, end_b = regions[j]
            if start_a < end_b and start_b < end_a:
                errors.append(
                    f"DRAM regions overlap: '{name_a}' [{start_a:#x}, {end_a:#x}) "
                    f"and '{name_b}' [{start_b:#x}, {end_b:#x})"
                )
    return errors


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--opensbi", required=True, type=pathlib.Path)
    ap.add_argument("--dtb", required=True, type=pathlib.Path)
    ap.add_argument("--kernel", required=True, type=pathlib.Path)
    ap.add_argument("--initrd", type=pathlib.Path, default=None)
    ap.add_argument(
        "--kernel-load-offset",
        type=lambda s: int(s, 0),
        default=DEFAULT_KERNEL_LOAD_OFFSET,
    )
    ap.add_argument(
        "--ram-size",
        type=lambda s: int(s, 0),
        default=DEFAULT_RAM_SIZE,
    )
    ap.add_argument("--output", required=True, type=pathlib.Path)
    args = ap.parse_args()

    opensbi = args.opensbi.read_bytes()
    dtb = args.dtb.read_bytes()
    kernel = args.kernel.read_bytes()
    initrd = args.initrd.read_bytes() if args.initrd is not None else b""

    layout_errors = validate_dram_layout(
        ram_size=args.ram_size,
        opensbi_sz=len(opensbi),
        dtb_sz=len(dtb),
        kernel_sz=len(kernel),
        initrd_sz=len(initrd),
        kernel_load_offset=args.kernel_load_offset,
    )
    if layout_errors:
        for err in layout_errors:
            print(f"error: {err}", file=sys.stderr)
        return 1

    buf = bytearray(HEADER_SIZE)

    def append_blob(blob: bytes) -> tuple[int, int]:
        if not blob:
            return (0, 0)
        off = align_up(len(buf), ALIGN)
        if off > len(buf):
            buf.extend(b"\x00" * (off - len(buf)))
        buf.extend(blob)
        return (off, len(blob))

    opensbi_off, opensbi_sz = append_blob(opensbi)
    dtb_off, dtb_sz = append_blob(dtb)
    kernel_off, kernel_sz = append_blob(kernel)
    initrd_off, initrd_sz = append_blob(initrd)

    if len(buf) > MAX_FLASH_SIZE:
        print(
            f"error: packed BootFlash image ({len(buf)} bytes) exceeds "
            f"32 MiB limit ({MAX_FLASH_SIZE} bytes)",
            file=sys.stderr,
        )
        return 1

    # Match exact 64-byte layout: 8s + 12*I (48B) + Q (8B) = 64B.
    header = struct.pack(
        "<8sIIIIIIIIIIIIQ",
        MAGIC,
        VERSION,
        0,  # flags
        opensbi_off,
        opensbi_sz,
        dtb_off,
        dtb_sz,
        kernel_off,
        kernel_sz,
        initrd_off,
        initrd_sz,
        args.kernel_load_offset,
        0,  # reserved
        0,  # reserved2
    )
    assert len(header) == HEADER_SIZE
    buf[0:HEADER_SIZE] = header

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_bytes(bytes(buf))
    print(
        f"packed {args.output}: {len(buf)} bytes "
        f"(opensbi={opensbi_sz}@{opensbi_off:#x}, dtb={dtb_sz}@{dtb_off:#x}, "
        f"kernel={kernel_sz}@{kernel_off:#x}, initrd={initrd_sz}@{initrd_off:#x})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
