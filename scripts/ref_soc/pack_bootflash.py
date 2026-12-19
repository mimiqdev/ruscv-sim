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
MAX_FLASH_SIZE = 32 * 1024 * 1024
DEFAULT_KERNEL_LOAD_OFFSET = 0x0020_0000


def align_up(value: int, align: int) -> int:
    return (value + align - 1) & ~(align - 1)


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
    ap.add_argument("--output", required=True, type=pathlib.Path)
    args = ap.parse_args()

    opensbi = args.opensbi.read_bytes()
    dtb = args.dtb.read_bytes()
    kernel = args.kernel.read_bytes()
    initrd = args.initrd.read_bytes() if args.initrd is not None else b""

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
