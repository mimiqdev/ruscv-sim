#!/usr/bin/env python3
"""Reproducible Milestone 6-A same-host performance baseline harness.

Runs pinned Milestone 5 workloads (OpenSBI v1.9 + Linux 6.12.120 + BusyBox +
optional static kvmtool/lkvm) with deterministic newc CPIO+gzip initramfs
generation, cross-preparation SHA-256 verification, interleaved uninstrumented
release trials, optional baseline-vs-candidate overhead checks against an
uninstrumented build of 18c10c3, and one separate --fast-path-stats diagnostic
run per native workload so diagnostic counters never contaminate timing
measurements.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import pathlib
import platform
import re
import shutil
import stat
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]

OPENSBI_SHA = "7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b"
BUSYBOX_SHA = "c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224"
LINUX_SHA = "c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce"
INITRD_START = "0x85000000"
STD_DTB_ADDR = "0x87000000"
KVM_DTB_ADDR = "0x8f000000"
STD_MAX_CYCLES = 2_000_000_000
KVM_MAX_CYCLES = 4_000_000_000

# Explicit cycle-count tolerances (absolute completed turns) and overhead gate.
CYCLE_TOLERANCE_NATIVE_ABS = 0
CYCLE_TOLERANCE_KVM_ABS = 0
OVERHEAD_GATE_MAX_PCT = 1.0
KVM_GATE_MIN_TPS_RATIO = 0.97


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise RuntimeError(msg)


def cycle_tolerance_for(workload_name: str, spec: dict[str, Any]) -> int:
    _ = workload_name
    return CYCLE_TOLERANCE_KVM_ABS if spec.get("is_kvm") else CYCLE_TOLERANCE_NATIVE_ABS


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def parse_kv(text: str, label: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        require("=" in line, f"malformed line in {label}: {raw!r}")
        k, v = line.split("=", 1)
        k, v = k.strip(), v.strip()
        require(bool(k) and bool(v), f"empty key/value in {label}: {raw!r}")
        require(k not in out, f"duplicate key {k!r} in {label}")
        out[k] = v
    return out


def verify_boot_cache(boot_cache: pathlib.Path) -> dict[str, pathlib.Path]:
    files = {
        "opensbi_tar": (boot_cache / "opensbi-1.9-rv-bin.tar.xz", OPENSBI_SHA),
        "busybox_apk": (boot_cache / "busybox-static-1.37.0-r15.apk", BUSYBOX_SHA),
        "linux_apk": (boot_cache / "linux-lts-6.12.120-r0.apk", LINUX_SHA),
    }
    out: dict[str, pathlib.Path] = {}
    for name, (path, expected) in files.items():
        require(path.is_file(), f"missing cached artifact {path}")
        actual = sha256_file(path)
        require(actual == expected, f"SHA-256 mismatch for {path}: got {actual}, expected {expected}")
        out[name] = path
    return out


def validate_riscv_image_header(path: pathlib.Path) -> None:
    size = path.stat().st_size
    require(size >= 64, f"KVM Image too small ({size} bytes): {path}")
    with path.open("rb") as f:
        head = f.read(64)
    require(
        head[0:2] == b"MZ" and head[48:56] == b"RISCV\x00\x00\x00" and head[56:60] == b"RSC\x05",
        f"invalid RISC-V Linux Image header in {path}",
    )


def validate_elf_header(path: pathlib.Path) -> None:
    size = path.stat().st_size
    require(size >= 64, f"ELF binary too small ({size} bytes): {path}")
    with path.open("rb") as f:
        head = f.read(64)
    require(head[0:4] == b"\x7fELF", f"invalid ELF magic in {path}")
    ei_class = head[4]
    ei_data = head[5]
    require(
        ei_class == 2,
        f"expected ELF64 binary (EI_CLASS=2) in {path}, got EI_CLASS={ei_class}",
    )
    require(
        ei_data == 1,
        f"expected little-endian ELF binary (EI_DATA=1) in {path}, got EI_DATA={ei_data}",
    )
    e_machine = struct.unpack_from("<H", head, 18)[0]
    require(
        e_machine == 243,
        f"expected RISC-V ELF64 binary (EM_RISCV=243) in {path}, got e_machine={e_machine}",
    )


def verify_kvm_cache(kvm_cache: pathlib.Path) -> tuple[dict[str, pathlib.Path], dict[str, str], dict[str, str]]:
    out_dir = kvm_cache / "out"
    image = out_dir / "Image"
    lkvm = out_dir / "lkvm"
    stamp_path = out_dir / "build.stamp"
    require(image.is_file(), f"missing KVM Image: {image}")
    require(lkvm.is_file() and os.access(lkvm, os.X_OK), f"missing executable lkvm: {lkvm}")
    require(stamp_path.is_file(), f"missing KVM build.stamp: {stamp_path}")

    validate_riscv_image_header(image)
    validate_elf_header(lkvm)

    expected_text = subprocess.check_output(
        [str(REPO_ROOT / "scripts/kvm/build_kvm_artifacts.sh"), "--print-source-stamp"],
        text=True,
    )
    expected = parse_kv(expected_text, "expected KVM stamp")
    actual = parse_kv(stamp_path.read_text(errors="replace"), str(stamp_path))
    for k, v in expected.items():
        require(actual.get(k) == v, f"stale KVM stamp for {k}: got {actual.get(k)!r}, expected {v!r}")
    digests = {
        "kvm_image_sha256": sha256_file(image),
        "lkvm_sha256": sha256_file(lkvm),
    }
    return {"kvm_image": image, "lkvm": lkvm, "stamp": stamp_path}, actual, digests


def extract_rvv_user_test_asm() -> str:
    text = (REPO_ROOT / "scripts/verify_linux_boot.sh").read_text()
    m = re.search(r"cat > \"\$WORKDIR/rvv_user_test\.s\" <<'ASM'\n(.*?)\nASM\n", text, re.S)
    require(m is not None, "could not locate rvv_user_test.s heredoc in scripts/verify_linux_boot.sh")
    return m.group(1) + "\n"


def compile_rvv_user_test(workdir: pathlib.Path) -> pathlib.Path:
    asm_path = workdir / "rvv_user_test.s"
    obj_path = workdir / "rvv_user_test.o"
    bin_path = workdir / "rvv_user_test.bin"
    elf_path = workdir / "rvv_user_test"
    asm_path.write_text(extract_rvv_user_test_asm())

    if shutil.which("llvm-mc") and shutil.which("llvm-objcopy"):
        subprocess.run(
            ["llvm-mc", "--triple=riscv64", "--mattr=+a,+v,+m,+f,+d,-c", "--filetype=obj", str(asm_path), "-o", str(obj_path)],
            check=True,
        )
        subprocess.run(
            ["llvm-objcopy", "-O", "binary", "-j", ".text", str(obj_path), str(bin_path)],
            check=True,
        )
    else:
        prefix = None
        for cand in ("riscv64-linux-gnu-", "riscv64-unknown-elf-"):
            if all(shutil.which(f"{cand}{t}") for t in ("as", "ld", "objcopy")):
                prefix = cand
                break
        require(prefix is not None, "need llvm-mc+llvm-objcopy or riscv64-{linux-gnu,unknown-elf}-{as,ld,objcopy}")
        linked = workdir / "rvv_user_test.linked"
        subprocess.run([f"{prefix}as", "-march=rv64imafdv", "-mno-relax", str(asm_path), "-o", str(obj_path)], check=True)
        subprocess.run([f"{prefix}ld", "-Ttext=0x10000", str(obj_path), "-o", str(linked)], check=True)
        subprocess.run([f"{prefix}objcopy", "-O", "binary", "-j", ".text", str(linked), str(bin_path)], check=True)

    payload = bin_path.read_bytes()
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        2, 243, 1, 0x10000, 64, 0, 4, 64, 56, 1, 0, 0, 0,
    )
    phdr = struct.pack(
        "<IIQQQQQQ",
        1, 7, 0x1000, 0x10000, 0x10000, len(payload), len(payload) + 4096, 0x1000,
    )
    elf_path.write_bytes(ehdr + phdr + b"\x00" * (0x1000 - len(ehdr) - len(phdr)) + payload)
    elf_path.chmod(0o755)
    return elf_path


def _pad4(buf: io.BytesIO, n: int) -> None:
    rem = n & 3
    if rem:
        buf.write(b"\x00" * (4 - rem))


def _write_cpio_newc_entry(
    buf: io.BytesIO,
    name: str,
    ino: int,
    mode: int,
    nlink: int,
    data: bytes,
) -> None:
    name_bytes = name.encode("utf-8") + b"\x00"
    header = (
        f"070701"
        f"{ino:08x}"
        f"{mode:08x}"
        f"{0:08x}"
        f"{0:08x}"
        f"{nlink:08x}"
        f"{0:08x}"
        f"{len(data):08x}"
        f"{0:08x}"
        f"{0:08x}"
        f"{0:08x}"
        f"{0:08x}"
        f"{len(name_bytes):08x}"
        f"{0:08x}"
    ).encode("ascii")
    buf.write(header)
    buf.write(name_bytes)
    _pad4(buf, 110 + len(name_bytes))
    if data:
        buf.write(data)
        _pad4(buf, len(data))


def make_cpio_gz(root: pathlib.Path, out_path: pathlib.Path) -> None:
    """Build a byte-deterministic newc CPIO + gzip archive.

    Normalizes mtime=0, uid=0, gid=0, permissions, sorted traversal order,
    sequential inode numbers starting at 1, and gzip header filename="" / mtime=0.
    """
    entries: list[tuple[str, pathlib.Path]] = [(".", root)]

    def walk_sorted(dir_path: pathlib.Path, rel_prefix: str) -> None:
        children = sorted(dir_path.iterdir(), key=lambda p: p.name.encode("utf-8"))
        for child in children:
            rel = f"{rel_prefix}/{child.name}" if rel_prefix else child.name
            entries.append((rel, child))
            st = child.lstat()
            if stat.S_ISDIR(st.st_mode):
                walk_sorted(child, rel)

    walk_sorted(root, "")

    cpio_buf = io.BytesIO()
    ino = 1
    for rel, path in entries:
        st = path.lstat()
        if stat.S_ISDIR(st.st_mode):
            subdirs = sum(1 for c in path.iterdir() if stat.S_ISDIR(c.lstat().st_mode))
            _write_cpio_newc_entry(
                cpio_buf,
                rel,
                ino,
                stat.S_IFDIR | 0o755,
                2 + subdirs,
                b"",
            )
        elif stat.S_ISLNK(st.st_mode):
            target = os.readlink(path).encode("utf-8")
            _write_cpio_newc_entry(
                cpio_buf,
                rel,
                ino,
                stat.S_IFLNK | 0o777,
                1,
                target,
            )
        elif stat.S_ISREG(st.st_mode):
            perm = 0o755 if (st.st_mode & 0o111) else 0o644
            _write_cpio_newc_entry(
                cpio_buf,
                rel,
                ino,
                stat.S_IFREG | perm,
                1,
                path.read_bytes(),
            )
        else:
            raise RuntimeError(f"unsupported file type in initramfs: {path} (mode={oct(st.st_mode)})")
        ino += 1

    _write_cpio_newc_entry(cpio_buf, "TRAILER!!!", 0, 0, 1, b"")

    gz_buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=gz_buf, compresslevel=9, mtime=0) as gz:
        gz.write(cpio_buf.getvalue())
    out_path.write_bytes(gz_buf.getvalue())


def extract_apk(apk_path: pathlib.Path, dest_dir: pathlib.Path) -> None:
    proc = subprocess.run(
        ["tar", "-xzf", str(apk_path), "-C", str(dest_dir)],
        capture_output=True,
        text=True,
    )
    require(
        proc.returncode == 0,
        f"tar extraction failed for {apk_path} (rc={proc.returncode}): {proc.stderr.strip()}",
    )


def build_std_initramfs(
    workdir: pathlib.Path,
    name: str,
    busybox: pathlib.Path,
    modbase: pathlib.Path,
    init_body: str,
    extra_bin: pathlib.Path | None = None,
) -> pathlib.Path:
    root = workdir / f"initramfs_{name}"
    for sub in ("bin", "sbin", "dev", "proc", "sys", "tmp", "mnt", "lib/modules"):
        (root / sub).mkdir(parents=True, exist_ok=True)
    bb_dst = root / "bin/busybox"
    shutil.copy2(busybox, bb_dst)
    bb_dst.chmod(0o755)
    for app in ("sh", "mount", "umount", "insmod", "ls", "cat", "dd", "sync", "uname", "dmesg", "poweroff", "echo", "head", "mkdir", "sleep", "true"):
        (root / "bin" / app).symlink_to("busybox")
    if extra_bin is not None:
        dst = root / "bin" / extra_bin.name
        shutil.copy2(extra_bin, dst)
        dst.chmod(0o755)
    for rel_ko in (
        "virtio/virtio_ring.ko.gz",
        "virtio/virtio.ko.gz",
        "virtio/virtio_mmio.ko.gz",
        "block/virtio_blk.ko.gz",
    ):
        src = modbase / rel_ko
        dst = root / "lib/modules" / pathlib.Path(rel_ko).with_suffix("").name
        dst.write_bytes(subprocess.check_output(["gzip", "-dc", str(src)]))
    init_path = root / "init"
    init_path.write_text(init_body)
    init_path.chmod(0o755)
    out = workdir / f"initramfs_{name}.cpio.gz"
    make_cpio_gz(root, out)
    return out


def compile_dtb(
    workdir: pathlib.Path,
    name: str,
    src_dts: pathlib.Path,
    initrd_start: str,
    initrd_file: pathlib.Path,
    memory_256m: bool = False,
) -> pathlib.Path:
    text = src_dts.read_text()
    if memory_256m:
        old = "reg = <0x0 0x80000000 0x0 0x08000000>;"
        new = "reg = <0x0 0x80000000 0x0 0x10000000>;"
        require(old in text, f"memory anchor missing in {src_dts}")
        text = text.replace(old, new, 1)
    size = initrd_file.stat().st_size
    end_hex = hex(int(initrd_start, 16) + size)
    needle = 'stdout-path = "/soc/serial@10000000";'
    require(needle in text, f"stdout-path anchor missing in {src_dts}")
    rep = (
        needle
        + f"\n\t\tlinux,initrd-start = <0x0 {initrd_start}>;"
        + f"\n\t\tlinux,initrd-end = <0x0 {end_hex}>;"
    )
    text = text.replace(needle, rep, 1)
    dts_out = workdir / f"{name}.dts"
    dtb_out = workdir / f"{name}.dtb"
    dts_out.write_text(text)
    proc = subprocess.run(
        ["dtc", "-I", "dts", "-O", "dtb", "-o", str(dtb_out), str(dts_out)],
        capture_output=True,
        text=True,
    )
    require(proc.returncode == 0 and not proc.stderr.strip(), f"dtc failed for {src_dts}: {proc.stderr}")
    return dtb_out


def prepare_workloads(workdir: pathlib.Path, boot_cache: pathlib.Path, kvm_cache: pathlib.Path) -> tuple[dict[str, Any], dict[str, Any]]:
    boot_files = verify_boot_cache(boot_cache)
    kvm_files, kvm_stamp, kvm_digests = verify_kvm_cache(kvm_cache)

    subprocess.run(["tar", "-xf", str(boot_files["opensbi_tar"]), "-C", str(workdir)], check=True)
    fw_jump = workdir / "opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"
    require(fw_jump.is_file(), f"missing fw_jump.bin at {fw_jump}")

    bb_dir = workdir / "busybox_pkg"
    lx_dir = workdir / "linux_pkg"
    bb_dir.mkdir()
    lx_dir.mkdir()
    extract_apk(boot_files["busybox_apk"], bb_dir)
    extract_apk(boot_files["linux_apk"], lx_dir)
    busybox = bb_dir / "bin/busybox.static"
    require(busybox.is_file(), f"missing busybox.static at {busybox}")
    std_image = workdir / "Image"
    std_image.write_bytes(subprocess.check_output(["gzip", "-dc", str(lx_dir / "boot/vmlinuz-lts")]))
    validate_riscv_image_header(std_image)
    modbases = list(lx_dir.glob("lib/modules/*/kernel/drivers"))
    require(len(modbases) == 1, f"expected 1 module base, got {modbases}")
    modbase = modbases[0]

    rvv_test = compile_rvv_user_test(workdir)

    init_u64 = build_std_initramfs(
        workdir,
        "rva23u64",
        busybox,
        modbase,
        "#!/bin/sh\nexport PATH=/bin:/sbin\nmount -t proc proc /proc\nmount -t sysfs sysfs /sys\nmount -t devtmpfs devtmpfs /dev\necho \"=== RUSCV-RVA23U64-READY ===\"\ncat /proc/cpuinfo\n/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23u64'\n/bin/rvv_user_test\necho \"RVV-USER-RC:$?\"\npoweroff -f\n",
        rvv_test,
    )
    dtb_u64 = compile_dtb(workdir, "rva23u64", REPO_ROOT / "docs/platforms/ruscv-virt-rva23u64.dts", INITRD_START, init_u64)

    init_s64 = build_std_initramfs(
        workdir,
        "rva23s64",
        busybox,
        modbase,
        "#!/bin/sh\nexport PATH=/bin:/sbin\nmount -t proc proc /proc\nmount -t sysfs sysfs /sys\nmount -t devtmpfs devtmpfs /dev\necho \"=== RUSCV-RVA23S64-READY ===\"\ncat /proc/cpuinfo\n/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23s64'\n/bin/rvv_user_test\necho \"RVV-USER-RC:$?\"\npoweroff -f\n",
        rvv_test,
    )
    dtb_s64 = compile_dtb(workdir, "rva23s64", REPO_ROOT / "docs/platforms/ruscv-virt-rva23s64.dts", INITRD_START, init_s64)

    init_s64_tlm = build_std_initramfs(
        workdir,
        "rva23s64_tlm",
        busybox,
        modbase,
        "#!/bin/sh\nexport PATH=/bin:/sbin\nmount -t proc proc /proc\nmount -t sysfs sysfs /sys\nmount -t devtmpfs devtmpfs /dev\necho \"=== RUSCV-RVA23S64-READY ===\"\ncat /proc/cpuinfo\n/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23s64'\npoweroff -f\n",
        None,
    )
    dtb_s64_tlm = compile_dtb(workdir, "rva23s64_tlm", REPO_ROOT / "docs/platforms/ruscv-virt-rva23s64.dts", INITRD_START, init_s64_tlm)

    # KVM guest + host initramfs (mirrors scripts/verify_kvm_guest.sh exactly).
    guest_root = workdir / "guest_initramfs"
    for sub in ("bin", "sbin", "dev", "proc", "sys", "tmp"):
        (guest_root / sub).mkdir(parents=True, exist_ok=True)
    shutil.copy2(busybox, guest_root / "bin/busybox")
    (guest_root / "bin/busybox").chmod(0o755)
    for app in ("sh", "mount", "cat", "echo", "uname", "poweroff", "true"):
        (guest_root / "bin" / app).symlink_to("busybox")
    g_init = guest_root / "init"
    g_init.write_text(
        "#!/bin/sh\nexport PATH=/bin:/sbin\nmount -t proc proc /proc\nmount -t sysfs sysfs /sys\nmount -t devtmpfs devtmpfs /dev\necho \"=== RUSCV-KVM-GUEST-READY ===\"\nuname -a\necho \"=== GUEST-CPUINFO-BEGIN ===\"\ncat /proc/cpuinfo\necho \"=== GUEST-CPUINFO-END ===\"\npoweroff -f\n"
    )
    g_init.chmod(0o755)
    guest_cpio = workdir / "guest_initramfs.cpio.gz"
    make_cpio_gz(guest_root, guest_cpio)

    host_root = workdir / "host_initramfs"
    for sub in ("bin", "sbin", "dev", "proc", "sys", "tmp", "run", "guest"):
        (host_root / sub).mkdir(parents=True, exist_ok=True)
    shutil.copy2(busybox, host_root / "bin/busybox")
    (host_root / "bin/busybox").chmod(0o755)
    for app in ("sh", "mount", "ls", "cat", "echo", "uname", "poweroff", "mkdir", "true"):
        (host_root / "bin" / app).symlink_to("busybox")
    shutil.copy2(kvm_files["lkvm"], host_root / "bin/lkvm")
    (host_root / "bin/lkvm").chmod(0o755)
    shutil.copy2(kvm_files["kvm_image"], host_root / "guest/Image")
    shutil.copy2(guest_cpio, host_root / "guest/initramfs.cpio.gz")
    h_init = host_root / "init"
    h_init.write_text(
        "#!/bin/sh\nexport PATH=/bin:/sbin\nexport HOME=/tmp\nmount -t proc proc /proc\nmount -t sysfs sysfs /sys\nmount -t devtmpfs devtmpfs /dev\nmkdir -p /dev/pts /dev/shm /tmp /run\nmount -t tmpfs tmpfs /tmp\necho \"=== RUSCV-KVM-HOST-READY ===\"\nuname -a\nif [ ! -c /dev/kvm ]; then\n    echo \"HOST-DEV-KVM:MISSING\"\n    ls -la /dev\n    poweroff -f\nfi\necho \"HOST-DEV-KVM:OK\"\necho \"=== LAUNCHING-LKVM ===\"\n/bin/lkvm run \\\n    -c 1 \\\n    -m 64 \\\n    -k /guest/Image \\\n    -i /guest/initramfs.cpio.gz \\\n    --console serial \\\n    --network mode=none \\\n    --name ruscv-guest \\\n    -p \"console=ttyS0 earlycon=sbi rdinit=/init\"\nLKVM_RC=$?\necho \"LKVM-EXIT-RC:$LKVM_RC\"\necho \"=== RUSCV-KVM-HOST-AFTER-GUEST ===\"\npoweroff -f\n"
    )
    h_init.chmod(0o755)
    host_cpio = workdir / "host_initramfs.cpio.gz"
    make_cpio_gz(host_root, host_cpio)
    dtb_kvm = compile_dtb(
        workdir,
        "kvm_host",
        REPO_ROOT / "docs/platforms/ruscv-virt-rva23s64.dts",
        INITRD_START,
        host_cpio,
        memory_256m=True,
    )

    workloads: dict[str, Any] = {
        "rva23u64_native": {
            "args": [
                "run", "--raw", str(fw_jump), "--isa", "rva23u64", "--ram-size", "128M",
                "--dtb", str(dtb_u64), "--dtb-addr", STD_DTB_ADDR,
                "--kernel", str(std_image),
                "--initrd", str(init_u64), "--initrd-addr", INITRD_START,
                "--console", "--max-cycles", str(STD_MAX_CYCLES),
            ],
            "markers": ["=== RUSCV-RVA23U64-READY ===", "BUSYBOX-SHELL-OK:rva23u64", "RVV-USER-RC:0", "Status:     SUCCESS"],
            "is_kvm": False,
            "is_tlm": False,
        },
        "rva23s64_native": {
            "args": [
                "run", "--raw", str(fw_jump), "--isa", "rva23s64", "--ram-size", "128M",
                "--dtb", str(dtb_s64), "--dtb-addr", STD_DTB_ADDR,
                "--kernel", str(std_image),
                "--initrd", str(init_s64), "--initrd-addr", INITRD_START,
                "--console", "--max-cycles", str(STD_MAX_CYCLES),
            ],
            "markers": ["=== RUSCV-RVA23S64-READY ===", "BUSYBOX-SHELL-OK:rva23s64", "RVV-USER-RC:0", "Status:     SUCCESS"],
            "is_kvm": False,
            "is_tlm": False,
        },
        "rva23s64_kvm": {
            "args": [
                "run", "--raw", str(fw_jump), "--isa", "rva23s64", "--ram-size", "256M",
                "--dtb", str(dtb_kvm), "--dtb-addr", KVM_DTB_ADDR,
                "--kernel", str(kvm_files["kvm_image"]),
                "--initrd", str(host_cpio), "--initrd-addr", INITRD_START,
                "--console", "--max-cycles", str(KVM_MAX_CYCLES),
            ],
            "markers": ["Status:     SUCCESS"],
            "is_kvm": True,
            "is_tlm": False,
        },
        "rva23s64_tlm_dmi": {
            "args": [
                "run", "--raw", str(fw_jump), "--isa", "rva23s64", "--transport", "tlm", "--dmi", "--ram-size", "128M",
                "--dtb", str(dtb_s64_tlm), "--dtb-addr", STD_DTB_ADDR,
                "--kernel", str(std_image),
                "--initrd", str(init_s64_tlm), "--initrd-addr", INITRD_START,
                "--console", "--max-cycles", str(STD_MAX_CYCLES),
            ],
            "markers": ["=== RUSCV-RVA23S64-READY ===", "BUSYBOX-SHELL-OK:rva23s64", "Status:     SUCCESS"],
            "is_kvm": False,
            "is_tlm": True,
        },
    }
    generated_artifacts = {
        "fw_jump_sha256": sha256_file(fw_jump),
        "std_image_sha256": sha256_file(std_image),
        "rvv_user_test_sha256": sha256_file(rvv_test),
        "initramfs_rva23u64_sha256": sha256_file(init_u64),
        "dtb_rva23u64_sha256": sha256_file(dtb_u64),
        "initramfs_rva23s64_sha256": sha256_file(init_s64),
        "dtb_rva23s64_sha256": sha256_file(dtb_s64),
        "initramfs_rva23s64_tlm_sha256": sha256_file(init_s64_tlm),
        "dtb_rva23s64_tlm_sha256": sha256_file(dtb_s64_tlm),
        "initramfs_kvm_guest_sha256": sha256_file(guest_cpio),
        "initramfs_kvm_host_sha256": sha256_file(host_cpio),
        "dtb_kvm_host_sha256": sha256_file(dtb_kvm),
    }
    pins = {
        "opensbi_sha256": OPENSBI_SHA,
        "busybox_sha256": BUSYBOX_SHA,
        "linux_apk_sha256": LINUX_SHA,
        "kvm_image_sha256": kvm_digests["kvm_image_sha256"],
        "lkvm_sha256": kvm_digests["lkvm_sha256"],
        "kvm_stamp": kvm_stamp,
        "dts_rva23u64_sha256": sha256_file(REPO_ROOT / "docs/platforms/ruscv-virt-rva23u64.dts"),
        "dts_rva23s64_sha256": sha256_file(REPO_ROOT / "docs/platforms/ruscv-virt-rva23s64.dts"),
        "generated_artifacts": generated_artifacts,
    }
    return workloads, pins


def parse_cycles(log_text: str) -> int:
    m = re.search(r"^Cycles:\s+([1-9][0-9]*)\s*$", log_text, re.M)
    require(m is not None, "could not parse Cycles: line from simulator output")
    return int(m.group(1))


def run_once(
    sim_bin: pathlib.Path,
    spec: dict[str, Any],
    log_path: pathlib.Path,
    stats_path: pathlib.Path | None = None,
) -> dict[str, Any]:
    cmd = [str(sim_bin), *spec["args"]]
    if stats_path is not None:
        cmd.extend(["--fast-path-stats", str(stats_path)])
    t0 = time.monotonic_ns()
    proc = subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    t1 = time.monotonic_ns()
    raw = proc.stdout.decode("utf-8", errors="replace")
    log_path.write_text(raw)
    require(proc.returncode == 0, f"{sim_bin} exited {proc.returncode}; tail:\n{raw[-1000:]}")
    lines = [l.rstrip("\r") for l in raw.splitlines()]
    for marker in spec["markers"]:
        require(marker in lines, f"missing marker {marker!r} in {log_path}")
    if spec["is_kvm"]:
        verify = subprocess.run(
            [str(REPO_ROOT / "scripts/verify_kvm_guest.sh"), "--verify-log", str(log_path)],
            capture_output=True,
            text=True,
        )
        require(verify.returncode == 0, f"KVM log verification failed: {verify.stderr}\n{verify.stdout}")
    cycles = parse_cycles(raw)
    wall_s = max((t1 - t0) / 1e9, 1e-9)
    out: dict[str, Any] = {
        "cycles": cycles,
        "wall_s": wall_s,
        "turns_per_s": cycles / wall_s,
    }
    if stats_path is not None:
        stats = json.loads(stats_path.read_text())
        validate_stats_json(stats, cycles)
        out["stats"] = stats
    return out


U64_MAX = (1 << 64) - 1


def _require_dict(obj: dict[str, Any], key: str, label: str) -> dict[str, Any]:
    val = obj.get(key)
    require(isinstance(val, dict), f"missing or non-object {label}.{key} in fast-path stats JSON")
    return val


def _require_u64(obj: dict[str, Any], key: str, label: str) -> int:
    require(key in obj, f"missing expected diagnostic field '{label}.{key}' in fast-path stats JSON")
    val = obj[key]
    if not isinstance(val, int) or isinstance(val, bool):
        raise RuntimeError(
            f"expected u64 integer (0..={U64_MAX}) for '{label}.{key}' in fast-path stats JSON, got {type(val).__name__}"
        )
    if val < 0 or val > U64_MAX:
        raise RuntimeError(
            f"expected u64 integer (0..={U64_MAX}) for '{label}.{key}' in fast-path stats JSON, got out-of-range int ({val.bit_length()} bits)"
        )
    return val


def _require_bool(obj: dict[str, Any], key: str, label: str) -> bool:
    require(key in obj, f"missing expected diagnostic field '{label}.{key}' in fast-path stats JSON")
    val = obj[key]
    require(
        isinstance(val, bool),
        f"expected boolean for '{label}.{key}' in fast-path stats JSON, got {type(val).__name__}",
    )
    return val


def _validate_u64_group(
    stats: dict[str, Any],
    group_key: str,
    required_keys: tuple[str, ...],
) -> dict[str, Any]:
    grp = _require_dict(stats, group_key, "stats")
    label = f"stats.{group_key}"
    for key in required_keys:
        _require_u64(grp, key, label)
    for key in grp:
        _require_u64(grp, key, label)
    return grp


def validate_stats_json(stats: Any, expected_cycles: int) -> None:
    require(isinstance(stats, dict), f"fast-path stats JSON root must be an object, got {type(stats).__name__}")
    schema_version = _require_u64(stats, "schema_version", "stats")
    require(schema_version == 1, f"unsupported fast-path stats schema_version {schema_version} (expected 1)")
    total_batch_requests = _require_u64(stats, "total_batch_requests", "stats")
    for key in (
        "fp_retries",
        "extension_calls",
        "extension_call_bailouts",
        "pending_interrupt_stops",
        "secondary_hpm_event_fence_co_occurring",
        "v1_coincident_hpm_cy_ir",
        "v1_coincident_hpm_event_fence",
        "v1_coincident_pending_interrupt",
        "fast_blocks_built",
        "fast_ops_built",
        "execution_result_cycles",
        "total_retired_instructions",
    ):
        _require_u64(stats, key, "stats")
    require(
        stats["execution_result_cycles"] == expected_cycles,
        f"execution_result_cycles {stats['execution_result_cycles']} != cycles {expected_cycles}",
    )

    bo = _validate_u64_group(
        stats,
        "batch_outcomes",
        (
            "admission_rejected",
            "zero_retire_after_retry",
            "boundary_shortened",
            "full_limit",
        ),
    )
    bo_sum = (
        bo["admission_rejected"]
        + bo["zero_retire_after_retry"]
        + bo["boundary_shortened"]
        + bo["full_limit"]
    )
    require(bo_sum == total_batch_requests, f"batch_outcomes sum {bo_sum} != total_batch_requests {total_batch_requests}")

    rr = _validate_u64_group(
        stats,
        "admission_reject_reasons",
        (
            "virtualized",
            "effective_data_virtualized_mprv_mpv",
            "hpm_mcountinhibit_cy_ir",
            "hpm_active_event_fence",
            "pending_interrupt",
            "observation_or_debug",
            "unresolved_or_wfi_or_other",
        ),
    )
    rr_sum = sum(rr.values())
    require(rr_sum == bo["admission_rejected"], f"admission_reject_reasons sum {rr_sum} != admission_rejected {bo['admission_rejected']}")

    ex = _validate_u64_group(
        stats,
        "execution",
        (
            "fast_retired_instructions_v0",
            "fast_retired_instructions_v1",
            "single_step_turns_v0",
            "single_step_turns_v1",
            "single_step_retired_instructions_v0",
            "single_step_retired_instructions_v1",
            "single_step_traps_v0",
            "single_step_traps_v1",
            "wfi_wait_turns",
            "wfi_idle_jumps",
            "wfi_idle_jump_ticks",
            "total_completed_turns",
            "v0_turns",
            "v1_turns",
            "total_wall_ns",
            "v0_wall_ns",
            "v1_wall_ns",
            "v1_transitions_in",
            "v1_transitions_out",
        ),
    )
    require(ex["v0_turns"] + ex["v1_turns"] == ex["total_completed_turns"], "v0+v1 != total_completed_turns")
    require(ex["total_completed_turns"] == expected_cycles, f"total_completed_turns {ex['total_completed_turns']} != cycles {expected_cycles}")
    parts = (
        ex["fast_retired_instructions_v0"]
        + ex["fast_retired_instructions_v1"]
        + ex["single_step_turns_v0"]
        + ex["single_step_turns_v1"]
    )
    require(parts == ex["total_completed_turns"], f"fast+single_step {parts} != total_completed_turns {ex['total_completed_turns']}")

    _validate_u64_group(
        stats,
        "pmp",
        (
            "superpage_4k_span_clips",
            "mini_tlb_4k_inserts",
            "bare_fetch_checks",
            "bare_data_checks",
            "bare_denies",
        ),
    )

    tlb = _require_dict(stats, "tlb", "stats")
    tlb_u64_keys = (
        "mini_tlb_misses_fetch",
        "mini_tlb_misses_load",
        "mini_tlb_misses_store",
        "software_tlb_hits",
        "software_tlb_misses",
        "software_tlb_admissions",
        "software_tlb_invalidations",
        "pt_tracking_overflows",
        "pt_pages_tracked_peak",
    )
    for key in tlb_u64_keys:
        _require_u64(tlb, key, "stats.tlb")
    _require_bool(tlb, "pt_pages_overflow_active", "stats.tlb")
    for key in tlb:
        if key != "pt_pages_overflow_active":
            _require_u64(tlb, key, "stats.tlb")

    _validate_u64_group(
        stats,
        "timer_caps",
        (
            "mtimecmp",
            "stimecmp",
            "vstimecmp",
            "u64_max",
            "batches_clamped_below_requested",
            "batches_completed_at_timer_limit",
        ),
    )
    _validate_u64_group(
        stats,
        "block_cache_invalidations",
        (
            "full_invalidate",
            "page_scoped",
            "csr_requested",
            "smc_after_batch",
            "write_gen_mismatch",
            "pmp_epoch_mismatch",
            "config_changed",
        ),
    )
    _validate_u64_group(
        stats,
        "fast_bailout_reasons",
        (
            "fetch_align",
            "fetch_tlb_miss",
            "fetch_pmp_deny",
            "block_build_non_fast_opcode",
            "block_build_out_of_ram",
            "block_build_straddle_4k",
            "block_build_align_or_other",
            "load_tlb_miss",
            "load_align_or_ram",
            "load_pmp_deny",
            "store_tlb_miss",
            "store_align_or_ram",
            "store_pmp_deny",
            "fp_not_capable",
            "fp_compute_bail",
            "ext_scalar_bail",
            "ext_call_bail",
            "ext_call_end_batch",
            "jump_target_misaligned",
            "smc_after_store",
            "pt_page_store",
            "tohost_store",
            "internal_guard",
        ),
    )
    _validate_u64_group(
        stats,
        "block_build_opcode_categories",
        (
            "system_csr_or_priv",
            "amo",
            "fence_i_or_cbo",
            "fp_unsupported",
            "ext_unclaimed_or_mem",
            "decode_or_illegal",
            "other",
        ),
    )


def summarize(values: list[float]) -> dict[str, float]:
    s = sorted(values)
    med = statistics.median(s)
    mad = statistics.median([abs(v - med) for v in s])
    n = len(s)
    if n >= 4:
        q1 = statistics.median(s[: n // 2])
        q3 = statistics.median(s[(n + 1) // 2 :])
        iqr = q3 - q1
    else:
        iqr = s[-1] - s[0]
    range_pct = ((s[-1] - s[0]) / med * 100.0) if med > 0 else 0.0
    mad_pct = (mad / med * 100.0) if med > 0 else 0.0
    return {
        "n": float(n),
        "median": med,
        "min": s[0],
        "max": s[-1],
        "mad": mad,
        "mad_pct": mad_pct,
        "iqr": iqr,
        "range_pct": range_pct,
    }


def host_info(baseline_rev: str | None) -> dict[str, Any]:
    cpu_model = "unknown"
    try:
        for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu_model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    rustc = subprocess.check_output(["rustc", "--version"], text=True).strip()
    candidate_head_sha = subprocess.check_output(["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"], text=True).strip()
    dirty_output = subprocess.check_output(["git", "-C", str(REPO_ROOT), "status", "--porcelain"], text=True)
    return {
        "hostname": platform.node(),
        "kernel": platform.platform(),
        "cpu_model": cpu_model,
        "rustc": rustc,
        "candidate_head_sha": candidate_head_sha,
        "baseline_head_sha": baseline_rev,
        "dirty_tree": bool(dirty_output.strip()),
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }


def summarize_workload(
    workload_name: str,
    trials: list[dict[str, Any]],
    diag: dict[str, Any] | None,
    cycle_tolerance_abs: int,
) -> dict[str, Any]:
    wall_stats = summarize([t["wall_s"] for t in trials])
    tps_stats = summarize([t["turns_per_s"] for t in trials])
    cyc_values = [t["cycles"] for t in trials]
    cyc_stats = summarize([float(c) for c in cyc_values])
    trial_spread = max(cyc_values) - min(cyc_values)
    require(
        trial_spread <= cycle_tolerance_abs,
        f"{workload_name}: cycle spread across trials ({trial_spread}) exceeds tolerance ({cycle_tolerance_abs}): {cyc_values}",
    )
    out: dict[str, Any] = {
        "cycle_tolerance_abs": cycle_tolerance_abs,
        "trials": trials,
        "wall_s": wall_stats,
        "completed_turns": cyc_stats,
        "completed_turns_per_s": tps_stats,
    }
    if diag is not None:
        st = diag["stats"]
        ex = st["execution"]
        retired = st["total_retired_instructions"]
        diag_wall_s = diag["wall_s"]
        diag_delta_abs = abs(diag["cycles"] - int(round(cyc_stats["median"])))
        within_tol = diag_delta_abs <= cycle_tolerance_abs
        require(
            within_tol,
            f"{workload_name}: diagnostic cycles ({diag['cycles']}) differ from uninstrumented median "
            f"({cyc_stats['median']}) by {diag_delta_abs} (> tolerance {cycle_tolerance_abs})",
        )
        v1_wall_s = ex["v1_wall_ns"] / 1e9
        v0_wall_s = ex["v0_wall_ns"] / 1e9
        v1_retired = ex["fast_retired_instructions_v1"] + ex["single_step_retired_instructions_v1"]
        v0_retired = ex["fast_retired_instructions_v0"] + ex["single_step_retired_instructions_v0"]
        derived_retired_per_s = summarize([retired / t["wall_s"] for t in trials])
        out["host_retired_per_s_method"] = (
            "derived_by_pairing_uninstrumented_trial_wall_s_with_cycle_equivalent_diag_host_retired_instructions"
        )
        out["host_retired_per_s_derived"] = derived_retired_per_s
        out["diagnostic"] = {
            "diag_wall_s": diag_wall_s,
            "diag_cycles": diag["cycles"],
            "diag_cycles_delta_from_median_abs": diag_delta_abs,
            "diag_cycles_delta_from_median_pct": (
                ((diag["cycles"] - cyc_stats["median"]) / cyc_stats["median"] * 100.0)
                if cyc_stats["median"] > 0 else 0.0
            ),
            "diag_cycles_within_tolerance": within_tol,
            "host_retired_instructions": retired,
            "host_retired_per_s_using_diag_wall": retired / diag_wall_s if diag_wall_s > 0 else 0.0,
            "host_retired_per_s_using_median_wall": retired / wall_stats["median"] if wall_stats["median"] > 0 else 0.0,
            "phase_attribution": {
                "v0_turns": ex["v0_turns"],
                "v0_retired_instructions": v0_retired,
                "v0_wall_s_diag": v0_wall_s,
                "v0_turns_per_s_diag": ex["v0_turns"] / v0_wall_s if v0_wall_s > 0 else 0.0,
                "v0_retired_per_s_diag": v0_retired / v0_wall_s if v0_wall_s > 0 else 0.0,
                "v1_turns": ex["v1_turns"],
                "v1_retired_instructions": v1_retired,
                "v1_wall_s_diag": v1_wall_s,
                "v1_turns_per_s_diag": ex["v1_turns"] / v1_wall_s if v1_wall_s > 0 else 0.0,
                "v1_retired_per_s_diag": v1_retired / v1_wall_s if v1_wall_s > 0 else 0.0,
                "v1_share_of_turns_pct": (ex["v1_turns"] / ex["total_completed_turns"] * 100.0) if ex["total_completed_turns"] > 0 else 0.0,
                "v1_share_of_wall_pct": (v1_wall_s / (v0_wall_s + v1_wall_s) * 100.0) if (v0_wall_s + v1_wall_s) > 0 else 0.0,
                "v1_transitions_in": ex["v1_transitions_in"],
                "v1_transitions_out": ex["v1_transitions_out"],
            },
            "stats": st,
        }
    return out


def evaluate_kvm_pair(
    baseline_rev: str,
    trials_per_side: int,
    kvm_tol: int,
    base_kvm_trials: list[dict[str, Any]],
    cand_kvm_trials: list[dict[str, Any]],
    base_kvm_diag_trials: list[dict[str, Any]],
    cand_kvm_diag_trials: list[dict[str, Any]],
) -> tuple[dict[str, Any], list[str]]:
    base_full_cycles = [t["cycles"] for t in base_kvm_trials]
    cand_full_cycles = [t["cycles"] for t in cand_kvm_trials]
    all_full_cycles = base_full_cycles + cand_full_cycles
    require(len(all_full_cycles) > 0, "kvm pair requires at least one full-run trial")
    full_cycle_delta = max(all_full_cycles) - min(all_full_cycles)
    require(
        full_cycle_delta <= kvm_tol,
        f"kvm pair full-run cycle mismatch exceeds tolerance {kvm_tol} "
        f"(baseline={base_full_cycles}, candidate={cand_full_cycles})",
    )
    full_cycle_median = int(round(summarize([float(c) for c in all_full_cycles])["median"]))

    base_diag_cycles = [d["cycles"] for d in base_kvm_diag_trials]
    cand_diag_cycles = [d["cycles"] for d in cand_kvm_diag_trials]
    all_diag_cycles = base_diag_cycles + cand_diag_cycles
    require(len(all_diag_cycles) > 0, "kvm pair requires at least one diagnostic trial")
    for label, diag_list in (("baseline", base_kvm_diag_trials), ("candidate", cand_kvm_diag_trials)):
        for idx, d in enumerate(diag_list):
            delta_abs = abs(d["cycles"] - full_cycle_median)
            require(
                delta_abs <= kvm_tol,
                f"kvm pair {label} diagnostic trial {idx} completed_turns ({d['cycles']}) "
                f"differs from full-run median ({full_cycle_median}) by {delta_abs} "
                f"(> tolerance {kvm_tol})",
            )
    diag_cycle_delta = max(all_diag_cycles) - min(all_diag_cycles)
    require(
        diag_cycle_delta <= kvm_tol,
        f"kvm pair diagnostic cycle mismatch exceeds tolerance {kvm_tol} "
        f"(baseline={base_diag_cycles}, candidate={cand_diag_cycles})",
    )

    def extract_v1_metrics(label: str, diag_list: list[dict[str, Any]]) -> tuple[list[int], list[float], list[float]]:
        turns: list[int] = []
        wall_s_list: list[float] = []
        tps_list: list[float] = []
        for idx, d in enumerate(diag_list):
            ex = d["stats"]["execution"]
            v1_turns = ex["v1_turns"]
            require(
                v1_turns > 0,
                f"kvm pair {label} diagnostic trial {idx} reported non-positive v1_turns: {v1_turns}",
            )
            v1_wall_s = ex["v1_wall_ns"] / 1e9
            require(
                v1_wall_s > 0,
                f"kvm pair {label} diagnostic trial {idx} reported zero v1_wall_ns: {ex}",
            )
            turns.append(v1_turns)
            wall_s_list.append(v1_wall_s)
            tps_list.append(v1_turns / v1_wall_s)
        return turns, wall_s_list, tps_list

    base_v1_turns, base_v1_wall_s, base_v1_tps_vals = extract_v1_metrics("baseline", base_kvm_diag_trials)
    cand_v1_turns, cand_v1_wall_s, cand_v1_tps_vals = extract_v1_metrics("candidate", cand_kvm_diag_trials)
    all_v1_turns = base_v1_turns + cand_v1_turns
    v1_turns_delta = max(all_v1_turns) - min(all_v1_turns)
    require(
        v1_turns_delta == 0,
        f"kvm pair diagnostic v1_turns mismatch (baseline={base_v1_turns}, candidate={cand_v1_turns})",
    )

    base_full_tps = summarize([t["turns_per_s"] for t in base_kvm_trials])
    cand_full_tps = summarize([t["turns_per_s"] for t in cand_kvm_trials])
    full_ratio = (
        cand_full_tps["median"] / base_full_tps["median"]
        if base_full_tps["median"] > 0
        else 0.0
    )
    base_v1_tps = summarize(base_v1_tps_vals)
    cand_v1_tps = summarize(cand_v1_tps_vals)
    v1_ratio = (
        cand_v1_tps["median"] / base_v1_tps["median"]
        if base_v1_tps["median"] > 0
        else 0.0
    )

    full_gate_passed = full_ratio >= KVM_GATE_MIN_TPS_RATIO
    v1_gate_passed = v1_ratio >= KVM_GATE_MIN_TPS_RATIO
    all_kvm_gates_passed = full_gate_passed and v1_gate_passed
    kvm_failures: list[str] = []
    if not full_gate_passed:
        kvm_failures.append(
            f"rva23s64_kvm full ratio {full_ratio:.4f}x below M7 floor {KVM_GATE_MIN_TPS_RATIO:.2f}x"
        )
    if not v1_gate_passed:
        kvm_failures.append(
            f"rva23s64_kvm V=1 ratio {v1_ratio:.4f}x below M7 floor {KVM_GATE_MIN_TPS_RATIO:.2f}x"
        )

    summary = {
        "baseline_rev": baseline_rev,
        "trials_per_side": trials_per_side,
        "cycle_tolerance_abs": kvm_tol,
        "gate_min_tps_ratio": KVM_GATE_MIN_TPS_RATIO,
        "full_gate_passed": full_gate_passed,
        "v1_gate_passed": v1_gate_passed,
        "all_kvm_gates_passed": all_kvm_gates_passed,
        "full_run": {
            "baseline_trials": base_kvm_trials,
            "candidate_trials": cand_kvm_trials,
            "baseline_cycles": base_full_cycles,
            "candidate_cycles": cand_full_cycles,
            "cycle_delta_abs": full_cycle_delta,
            "baseline_turns_per_s": base_full_tps,
            "candidate_turns_per_s": cand_full_tps,
            "candidate_vs_baseline_tps_ratio": full_ratio,
            "tps_delta_pct": (full_ratio - 1.0) * 100.0,
            "gate_passed": full_gate_passed,
        },
        "v1_diag_guest_phase": {
            "baseline_cycles": base_diag_cycles,
            "candidate_cycles": cand_diag_cycles,
            "diag_cycle_delta_abs": diag_cycle_delta,
            "v1_turns_delta_abs": v1_turns_delta,
            "baseline_turns_per_s": base_v1_tps,
            "candidate_turns_per_s": cand_v1_tps,
            "candidate_vs_baseline_tps_ratio": v1_ratio,
            "tps_delta_pct": (v1_ratio - 1.0) * 100.0,
            "gate_passed": v1_gate_passed,
            "baseline_v1_turns": base_v1_turns,
            "candidate_v1_turns": cand_v1_turns,
            "baseline_v1_wall_s_diag": base_v1_wall_s,
            "candidate_v1_wall_s_diag": cand_v1_wall_s,
        },
    }
    return summary, kvm_failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate-bin", type=pathlib.Path, required=True)
    parser.add_argument("--baseline-bin", type=pathlib.Path, default=None)
    parser.add_argument("--baseline-rev", default="18c10c3e9d651605722e4586aa6c537d281fd051")
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--overhead-trials", type=int, default=5)
    parser.add_argument("--skip-tlm", action="store_true")
    parser.add_argument("--cross-prep-cycle-check", action="store_true")
    parser.add_argument("--allow-overhead-fail", action="store_true")
    parser.add_argument("--allow-kvm-fail", action="store_true")
    parser.add_argument(
        "--pair-kvm",
        action="store_true",
        help="When --baseline-bin is given, also run interleaved baseline-vs-candidate "
        "rva23s64_kvm pairs (uninstrumented full run + --fast-path-stats V=1 diagnostic guest phase).",
    )
    parser.add_argument("--output-json", type=pathlib.Path, required=True)
    args = parser.parse_args()

    require(args.trials >= 1, "--trials must be >= 1")
    require(args.overhead_trials >= 1, "--overhead-trials must be >= 1")
    require(args.candidate_bin.is_file(), f"missing candidate binary: {args.candidate_bin}")
    if args.baseline_bin is not None:
        require(args.baseline_bin.is_file(), f"missing baseline binary: {args.baseline_bin}")

    boot_cache = pathlib.Path(os.environ.get("RUSCV_LINUX_BOOT_CACHE", pathlib.Path.home() / ".cache/ruscv-sim/linux-boot"))
    kvm_cache = pathlib.Path(os.environ.get("RUSCV_LINUX_KVM_CACHE", pathlib.Path.home() / ".cache/ruscv-sim/linux-kvm"))

    with (
        tempfile.TemporaryDirectory(prefix="ruscv-m6-prep1-") as tmp1,
        tempfile.TemporaryDirectory(prefix="ruscv-m6-prep2-") as tmp2,
    ):
        workdir = pathlib.Path(tmp1)
        workdir2 = pathlib.Path(tmp2)

        print("==> Preparing pinned workloads (preparation 1)", flush=True)
        workloads, pins = prepare_workloads(workdir, boot_cache, kvm_cache)
        print("==> Preparing pinned workloads (preparation 2, determinism check)", flush=True)
        workloads2, pins2 = prepare_workloads(workdir2, boot_cache, kvm_cache)

        gen1 = pins["generated_artifacts"]
        gen2 = pins2["generated_artifacts"]
        mismatches = {
            k: {"prep1": gen1.get(k), "prep2": gen2.get(k)}
            for k in sorted(set(gen1) | set(gen2))
            if gen1.get(k) != gen2.get(k)
        }
        require(not mismatches, f"non-deterministic workload preparation detected: {mismatches}")
        print(f"==> Determinism verified: all {len(gen1)} generated artifact SHA-256 digests match identically", flush=True)

        native_order = ["rva23u64_native", "rva23s64_native", "rva23s64_kvm"]
        determinism_report: dict[str, Any] = {
            "two_independent_preparations_identical": True,
            "verified_artifact_count": len(gen1),
            "artifact_sha256_prep1": gen1,
            "artifact_sha256_prep2": gen2,
        }

        # Interleaved uninstrumented timing trials for the 3 native workloads.
        trials_by_wl: dict[str, list[dict[str, Any]]] = {k: [] for k in native_order}
        for i in range(args.trials):
            order = native_order if i % 2 == 0 else list(reversed(native_order))
            for wl in order:
                print(f"==> [trial {i + 1}/{args.trials}] candidate {wl}", flush=True)
                res = run_once(args.candidate_bin, workloads[wl], workdir / f"cand_{wl}_{i}.log")
                trials_by_wl[wl].append(res)
                print(f"    {res['cycles']} turns in {res['wall_s']:.3f}s ({res['turns_per_s'] / 1e6:.2f}M turns/s)", flush=True)

        # Optional cross-preparation cycle check using preparation 2's independently built artifacts.
        if args.cross_prep_cycle_check:
            cross_checks: dict[str, Any] = {}
            for wl in native_order:
                print(f"==> [cross-prep] candidate {wl} (preparation 2)", flush=True)
                res2 = run_once(args.candidate_bin, workloads2[wl], workdir2 / f"cross_{wl}.log")
                prep1_cycles = int(round(statistics.median([t["cycles"] for t in trials_by_wl[wl]])))
                tol = cycle_tolerance_for(wl, workloads[wl])
                delta_abs = abs(res2["cycles"] - prep1_cycles)
                require(
                    delta_abs <= tol,
                    f"{wl}: cross-preparation cycle delta {delta_abs} exceeds tolerance {tol} "
                    f"(prep1={prep1_cycles}, prep2={res2['cycles']})",
                )
                cross_checks[wl] = {
                    "prep1_cycles": prep1_cycles,
                    "prep2_cycles": res2["cycles"],
                    "delta_abs": delta_abs,
                    "tolerance_abs": tol,
                    "matched": delta_abs <= tol,
                }
                print(f"    prep1={prep1_cycles} prep2={res2['cycles']} delta={delta_abs} (tol={tol})", flush=True)
            determinism_report["cross_preparation_cycles"] = cross_checks

        # Separate diagnostic run per native workload (never mixed into timing trials).
        diag_by_wl: dict[str, dict[str, Any]] = {}
        for wl in native_order:
            print(f"==> [diag] candidate {wl} --fast-path-stats", flush=True)
            res = run_once(
                args.candidate_bin,
                workloads[wl],
                workdir / f"diag_{wl}.log",
                stats_path=workdir / f"diag_{wl}.json",
            )
            diag_by_wl[wl] = res
            st = res["stats"]
            ex = st["execution"]
            print(
                f"    diag: {res['cycles']} turns, {st['total_retired_instructions']} host-retired, "
                f"fast_v0={ex['fast_retired_instructions_v0']}, ss_v0={ex['single_step_turns_v0']}, "
                f"ss_v1={ex['single_step_turns_v1']}, v1_wall={ex['v1_wall_ns'] / 1e9:.3f}s, "
                f"v1_coincident=(cy_ir={st['v1_coincident_hpm_cy_ir']},"
                f"ev_fence={st['v1_coincident_hpm_event_fence']},"
                f"irq={st['v1_coincident_pending_interrupt']})",
                flush=True,
            )

        results: dict[str, Any] = {
            "schema_version": 2,
            "host": host_info(args.baseline_rev if args.baseline_bin is not None else None),
            "pins": pins,
            "gates": {
                "cycle_tolerance_native_abs": CYCLE_TOLERANCE_NATIVE_ABS,
                "cycle_tolerance_kvm_abs": CYCLE_TOLERANCE_KVM_ABS,
                "overhead_gate_max_pct": OVERHEAD_GATE_MAX_PCT,
            },
            "determinism": determinism_report,
            "workloads": {},
        }
        for wl in native_order:
            results["workloads"][wl] = summarize_workload(
                wl,
                trials_by_wl[wl],
                diag_by_wl[wl],
                cycle_tolerance_for(wl, workloads[wl]),
            )

        if not args.skip_tlm:
            print("==> [obs] candidate rva23s64_tlm_dmi (1 run, observation only)", flush=True)
            tlm_res = run_once(args.candidate_bin, workloads["rva23s64_tlm_dmi"], workdir / "tlm.log")
            print(f"    {tlm_res['cycles']} turns in {tlm_res['wall_s']:.3f}s ({tlm_res['turns_per_s'] / 1e6:.2f}M turns/s)", flush=True)
            results["workloads"]["rva23s64_tlm_dmi"] = summarize_workload(
                "rva23s64_tlm_dmi",
                [tlm_res],
                None,
                cycle_tolerance_for("rva23s64_tlm_dmi", workloads["rva23s64_tlm_dmi"]),
            )

        # Optional interleaved baseline (18c10c3) vs candidate overhead check.
        overhead_failures: list[str] = []
        kvm_failures: list[str] = []
        if args.baseline_bin is not None:
            overhead: dict[str, Any] = {
                "baseline_rev": args.baseline_rev,
                "trials_per_side": args.overhead_trials,
                "overhead_gate_limit_pct": OVERHEAD_GATE_MAX_PCT,
                "workloads": {},
            }
            for wl in ("rva23u64_native", "rva23s64_native"):
                tol = cycle_tolerance_for(wl, workloads[wl])
                base_trials: list[dict[str, Any]] = []
                cand_trials: list[dict[str, Any]] = []
                for i in range(args.overhead_trials):
                    pair = [("baseline", args.baseline_bin, base_trials), ("candidate", args.candidate_bin, cand_trials)]
                    if i % 2 == 1:
                        pair.reverse()
                    for label, bpath, dest in pair:
                        print(f"==> [overhead {i + 1}/{args.overhead_trials}] {label} {wl}", flush=True)
                        res = run_once(bpath, workloads[wl], workdir / f"ov_{wl}_{label}_{i}.log")
                        dest.append(res)
                        print(f"    {res['cycles']} turns in {res['wall_s']:.3f}s ({res['turns_per_s'] / 1e6:.2f}M turns/s)", flush=True)
                base_cycles = [t["cycles"] for t in base_trials]
                cand_cycles = [t["cycles"] for t in cand_trials]
                all_cycles = base_cycles + cand_cycles
                cycle_delta_abs = max(all_cycles) - min(all_cycles)
                cycle_equivalent = cycle_delta_abs <= tol
                require(
                    cycle_equivalent,
                    f"overhead check {wl}: cycle mismatch exceeds tolerance {tol} "
                    f"(baseline={base_cycles}, candidate={cand_cycles})",
                )
                base_wall = summarize([t["wall_s"] for t in base_trials])
                cand_wall = summarize([t["wall_s"] for t in cand_trials])
                base_tps = summarize([t["turns_per_s"] for t in base_trials])
                cand_tps = summarize([t["turns_per_s"] for t in cand_trials])
                wall_delta_pct = (cand_wall["median"] - base_wall["median"]) / base_wall["median"] * 100.0
                tps_delta_pct = (cand_tps["median"] - base_tps["median"]) / base_tps["median"] * 100.0
                gate_passed = wall_delta_pct <= OVERHEAD_GATE_MAX_PCT
                if not gate_passed:
                    overhead_failures.append(
                        f"{wl}: wall overhead {wall_delta_pct:+.2f}% exceeds {OVERHEAD_GATE_MAX_PCT:.2f}% gate"
                    )
                overhead["workloads"][wl] = {
                    "baseline_trials": base_trials,
                    "candidate_trials": cand_trials,
                    "baseline_cycles": base_cycles,
                    "candidate_cycles": cand_cycles,
                    "cycle_tolerance_abs": tol,
                    "cycle_delta_abs": cycle_delta_abs,
                    "cycle_equivalent": cycle_equivalent,
                    "baseline_wall_s": base_wall,
                    "candidate_wall_s": cand_wall,
                    "baseline_turns_per_s": base_tps,
                    "candidate_turns_per_s": cand_tps,
                    "wall_overhead_pct": wall_delta_pct,
                    "tps_delta_pct": tps_delta_pct,
                    "overhead_gate_limit_pct": OVERHEAD_GATE_MAX_PCT,
                    "overhead_gate_passed": gate_passed,
                }
            overhead["all_gates_passed"] = len(overhead_failures) == 0
            results["default_build_overhead"] = overhead

            if args.pair_kvm:
                kvm_wl = "rva23s64_kvm"
                kvm_tol = cycle_tolerance_for(kvm_wl, workloads[kvm_wl])
                base_kvm_trials: list[dict[str, Any]] = []
                cand_kvm_trials: list[dict[str, Any]] = []
                for i in range(args.overhead_trials):
                    pair = [
                        ("baseline", args.baseline_bin, base_kvm_trials),
                        ("candidate", args.candidate_bin, cand_kvm_trials),
                    ]
                    if i % 2 == 1:
                        pair.reverse()
                    for label, bpath, dest in pair:
                        print(
                            f"==> [kvm-pair {i + 1}/{args.overhead_trials}] {label} {kvm_wl}",
                            flush=True,
                        )
                        res = run_once(
                            bpath,
                            workloads[kvm_wl],
                            workdir / f"kvmpair_{label}_{i}.log",
                        )
                        dest.append(res)
                        print(
                            f"    {res['cycles']} turns in {res['wall_s']:.3f}s "
                            f"({res['turns_per_s'] / 1e6:.2f}M turns/s)",
                            flush=True,
                        )

                base_kvm_diag_trials: list[dict[str, Any]] = []
                cand_kvm_diag_trials: list[dict[str, Any]] = []
                for i in range(args.overhead_trials):
                    pair = [
                        ("baseline", args.baseline_bin, base_kvm_diag_trials),
                        ("candidate", args.candidate_bin, cand_kvm_diag_trials),
                    ]
                    if i % 2 == 1:
                        pair.reverse()
                    for label, bpath, dest in pair:
                        print(
                            f"==> [kvm-v1-diag-pair {i + 1}/{args.overhead_trials}] {label} {kvm_wl} --fast-path-stats",
                            flush=True,
                        )
                        res = run_once(
                            bpath,
                            workloads[kvm_wl],
                            workdir / f"kvmdiag_{label}_{i}.log",
                            stats_path=workdir / f"kvmdiag_{label}_{i}.json",
                        )
                        dest.append(res)
                        ex = res["stats"]["execution"]
                        v1_wall_s = ex["v1_wall_ns"] / 1e9
                        v1_tps = ex["v1_turns"] / v1_wall_s if v1_wall_s > 0 else 0.0
                        print(
                            f"    {res['cycles']} turns, v1={ex['v1_turns']} turns in "
                            f"{v1_wall_s:.3f}s ({v1_tps / 1e6:.2f}M v1 turns/s)",
                            flush=True,
                        )

                kvm_summary, kvm_failures = evaluate_kvm_pair(
                    baseline_rev=args.baseline_rev,
                    trials_per_side=args.overhead_trials,
                    kvm_tol=kvm_tol,
                    base_kvm_trials=base_kvm_trials,
                    cand_kvm_trials=cand_kvm_trials,
                    base_kvm_diag_trials=base_kvm_diag_trials,
                    cand_kvm_diag_trials=cand_kvm_diag_trials,
                )
                results["kvm_paired_comparison"] = kvm_summary

        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(results, indent=2) + "\n")
        print(f"==> Wrote baseline results to {args.output_json}", flush=True)

        gate_errors: list[str] = []
        if overhead_failures and not args.allow_overhead_fail:
            gate_errors.append("overhead gate failed: " + "; ".join(overhead_failures))
        if kvm_failures and not args.allow_kvm_fail:
            gate_errors.append("kvm gate failed: " + "; ".join(kvm_failures))
        if gate_errors:
            raise RuntimeError(" | ".join(gate_errors))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, OSError, subprocess.CalledProcessError, ValueError, KeyError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        sys.exit(1)
