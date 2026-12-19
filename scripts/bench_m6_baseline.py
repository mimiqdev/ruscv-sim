#!/usr/bin/env python3
"""Reproducible Milestone 6-A same-host performance baseline harness.

Runs pinned Milestone 5 workloads (OpenSBI v1.9 + Linux 6.12.120 + BusyBox +
optional static kvmtool/lkvm) with interleaved uninstrumented release trials,
optional baseline-vs-candidate overhead checks against an uninstrumented build
of 18c10c3, and one separate --fast-path-stats diagnostic run per native
workload so diagnostic counters never contaminate timing measurements.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import statistics
import struct
import subprocess
import sys
import tarfile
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


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise RuntimeError(msg)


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


def verify_kvm_cache(kvm_cache: pathlib.Path) -> tuple[dict[str, pathlib.Path], dict[str, str]]:
    out_dir = kvm_cache / "out"
    image = out_dir / "Image"
    lkvm = out_dir / "lkvm"
    stamp_path = out_dir / "build.stamp"
    require(image.is_file(), f"missing KVM Image: {image}")
    require(lkvm.is_file() and os.access(lkvm, os.X_OK), f"missing executable lkvm: {lkvm}")
    require(stamp_path.is_file(), f"missing KVM build.stamp: {stamp_path}")

    expected_text = subprocess.check_output(
        [str(REPO_ROOT / "scripts/kvm/build_kvm_artifacts.sh"), "--print-source-stamp"],
        text=True,
    )
    expected = parse_kv(expected_text, "expected KVM stamp")
    actual = parse_kv(stamp_path.read_text(errors="replace"), str(stamp_path))
    for k, v in expected.items():
        require(actual.get(k) == v, f"stale KVM stamp for {k}: got {actual.get(k)!r}, expected {v!r}")
    return {"kvm_image": image, "lkvm": lkvm, "stamp": stamp_path}, actual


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


def make_cpio_gz(root: pathlib.Path, out_path: pathlib.Path) -> None:
    find_proc = subprocess.Popen(
        ["find", ".", "-print0"], cwd=root, stdout=subprocess.PIPE
    )
    cpio_proc = subprocess.Popen(
        ["cpio", "--null", "-o", "--format=newc"],
        cwd=root,
        stdin=find_proc.stdout,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    assert_none = find_proc.stdout
    if assert_none is not None:
        assert_none.close()
    gzip_proc = subprocess.Popen(["gzip", "-9"], stdin=cpio_proc.stdout, stdout=subprocess.PIPE)
    if cpio_proc.stdout is not None:
        cpio_proc.stdout.close()
    data, _ = gzip_proc.communicate()
    rc_gzip = gzip_proc.returncode
    rc_cpio = cpio_proc.wait()
    rc_find = find_proc.wait()
    require(rc_find == 0 and rc_cpio == 0 and rc_gzip == 0, f"initramfs build failed: find={rc_find} cpio={rc_cpio} gzip={rc_gzip}")
    out_path.write_bytes(data)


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
    kvm_files, kvm_stamp = verify_kvm_cache(kvm_cache)

    subprocess.run(["tar", "-xf", str(boot_files["opensbi_tar"]), "-C", str(workdir)], check=True)
    fw_jump = workdir / "opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"
    require(fw_jump.is_file(), f"missing fw_jump.bin at {fw_jump}")

    bb_dir = workdir / "busybox_pkg"
    lx_dir = workdir / "linux_pkg"
    bb_dir.mkdir()
    lx_dir.mkdir()
    subprocess.run(["tar", "-xzf", str(boot_files["busybox_apk"]), "-C", str(bb_dir)], stderr=subprocess.DEVNULL)
    subprocess.run(["tar", "-xzf", str(boot_files["linux_apk"]), "-C", str(lx_dir)], stderr=subprocess.DEVNULL)
    busybox = bb_dir / "bin/busybox.static"
    require(busybox.is_file(), f"missing busybox.static at {busybox}")
    std_image = workdir / "Image"
    std_image.write_bytes(subprocess.check_output(["gzip", "-dc", str(lx_dir / "boot/vmlinuz-lts")]))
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
    pins = {
        "opensbi_sha256": OPENSBI_SHA,
        "busybox_sha256": BUSYBOX_SHA,
        "linux_apk_sha256": LINUX_SHA,
        "kvm_stamp": kvm_stamp,
        "dts_rva23u64_sha256": sha256_file(REPO_ROOT / "docs/platforms/ruscv-virt-rva23u64.dts"),
        "dts_rva23s64_sha256": sha256_file(REPO_ROOT / "docs/platforms/ruscv-virt-rva23s64.dts"),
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


def validate_stats_json(stats: dict[str, Any], expected_cycles: int) -> None:
    bo = stats["batch_outcomes"]
    bo_sum = (
        bo["admission_rejected"]
        + bo["zero_retire_after_retry"]
        + bo["boundary_shortened"]
        + bo["full_limit"]
    )
    require(bo_sum == stats["total_batch_requests"], f"batch_outcomes sum {bo_sum} != total_batch_requests {stats['total_batch_requests']}")
    rr = stats["admission_reject_reasons"]
    rr_sum = sum(rr.values())
    require(rr_sum == bo["admission_rejected"], f"admission_reject_reasons sum {rr_sum} != admission_rejected {bo['admission_rejected']}")
    ex = stats["execution"]
    require(ex["v0_turns"] + ex["v1_turns"] == ex["total_completed_turns"], "v0+v1 != total_completed_turns")
    require(ex["total_completed_turns"] == expected_cycles, f"total_completed_turns {ex['total_completed_turns']} != cycles {expected_cycles}")
    parts = (
        ex["fast_retired_instructions_v0"]
        + ex["fast_retired_instructions_v1"]
        + ex["single_step_turns_v0"]
        + ex["single_step_turns_v1"]
    )
    require(parts == ex["total_completed_turns"], f"fast+single_step {parts} != total_completed_turns {ex['total_completed_turns']}")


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


def host_info() -> dict[str, str]:
    cpu_model = "unknown"
    try:
        for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu_model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    rustc = subprocess.check_output(["rustc", "--version"], text=True).strip()
    head_sha = subprocess.check_output(["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"], text=True).strip()
    return {
        "hostname": platform.node(),
        "kernel": platform.platform(),
        "cpu_model": cpu_model,
        "rustc": rustc,
        "head_sha": head_sha,
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }


def summarize_workload(trials: list[dict[str, Any]], diag: dict[str, Any] | None) -> dict[str, Any]:
    wall_stats = summarize([t["wall_s"] for t in trials])
    tps_stats = summarize([t["turns_per_s"] for t in trials])
    cyc_stats = summarize([float(t["cycles"]) for t in trials])
    out: dict[str, Any] = {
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
        v1_wall_s = ex["v1_wall_ns"] / 1e9
        v0_wall_s = ex["v0_wall_ns"] / 1e9
        v1_retired = ex["fast_retired_instructions_v1"] + ex["single_step_retired_instructions_v1"]
        v0_retired = ex["fast_retired_instructions_v0"] + ex["single_step_retired_instructions_v0"]
        out["diagnostic"] = {
            "diag_wall_s": diag_wall_s,
            "diag_cycles": diag["cycles"],
            "diag_cycles_delta_from_median_pct": (
                ((diag["cycles"] - cyc_stats["median"]) / cyc_stats["median"] * 100.0)
                if cyc_stats["median"] > 0 else 0.0
            ),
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


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate-bin", type=pathlib.Path, required=True)
    parser.add_argument("--baseline-bin", type=pathlib.Path, default=None)
    parser.add_argument("--baseline-rev", default="18c10c3e9d651605722e4586aa6c537d281fd051")
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--overhead-trials", type=int, default=5)
    parser.add_argument("--skip-tlm", action="store_true")
    parser.add_argument("--output-json", type=pathlib.Path, required=True)
    args = parser.parse_args()

    require(args.trials >= 1, "--trials must be >= 1")
    require(args.candidate_bin.is_file(), f"missing candidate binary: {args.candidate_bin}")
    if args.baseline_bin is not None:
        require(args.baseline_bin.is_file(), f"missing baseline binary: {args.baseline_bin}")

    boot_cache = pathlib.Path(os.environ.get("RUSCV_LINUX_BOOT_CACHE", pathlib.Path.home() / ".cache/ruscv-sim/linux-boot"))
    kvm_cache = pathlib.Path(os.environ.get("RUSCV_LINUX_KVM_CACHE", pathlib.Path.home() / ".cache/ruscv-sim/linux-kvm"))

    with tempfile.TemporaryDirectory(prefix="ruscv-m6-baseline-") as tmp_str:
        workdir = pathlib.Path(tmp_str)
        print("==> Preparing pinned workloads", flush=True)
        workloads, pins = prepare_workloads(workdir, boot_cache, kvm_cache)

        # Interleaved uninstrumented timing trials for the 3 native workloads.
        native_order = ["rva23u64_native", "rva23s64_native", "rva23s64_kvm"]
        trials_by_wl: dict[str, list[dict[str, Any]]] = {k: [] for k in native_order}
        for i in range(args.trials):
            order = native_order if i % 2 == 0 else list(reversed(native_order))
            for wl in order:
                print(f"==> [trial {i + 1}/{args.trials}] candidate {wl}", flush=True)
                res = run_once(args.candidate_bin, workloads[wl], workdir / f"cand_{wl}_{i}.log")
                trials_by_wl[wl].append(res)
                print(f"    {res['cycles']} turns in {res['wall_s']:.3f}s ({res['turns_per_s'] / 1e6:.2f}M turns/s)", flush=True)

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
            ex = res["stats"]["execution"]
            print(
                f"    diag: {res['cycles']} turns, {res['stats']['total_retired_instructions']} host-retired, "
                f"fast_v0={ex['fast_retired_instructions_v0']}, ss_v0={ex['single_step_turns_v0']}, "
                f"ss_v1={ex['single_step_turns_v1']}, v1_wall={ex['v1_wall_ns'] / 1e9:.3f}s",
                flush=True,
            )

        results: dict[str, Any] = {
            "schema_version": 1,
            "host": host_info(),
            "pins": pins,
            "workloads": {},
        }
        for wl in native_order:
            results["workloads"][wl] = summarize_workload(trials_by_wl[wl], diag_by_wl[wl])

        if not args.skip_tlm:
            print("==> [obs] candidate rva23s64_tlm_dmi (1 run, observation only)", flush=True)
            tlm_res = run_once(args.candidate_bin, workloads["rva23s64_tlm_dmi"], workdir / "tlm.log")
            print(f"    {tlm_res['cycles']} turns in {tlm_res['wall_s']:.3f}s ({tlm_res['turns_per_s'] / 1e6:.2f}M turns/s)", flush=True)
            results["workloads"]["rva23s64_tlm_dmi"] = summarize_workload([tlm_res], None)

        # Optional interleaved baseline (18c10c3) vs candidate overhead check.
        if args.baseline_bin is not None:
            overhead: dict[str, Any] = {
                "baseline_rev": args.baseline_rev,
                "trials_per_side": args.overhead_trials,
                "workloads": {},
            }
            for wl in ("rva23u64_native", "rva23s64_native"):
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
                base_wall = summarize([t["wall_s"] for t in base_trials])
                cand_wall = summarize([t["wall_s"] for t in cand_trials])
                base_tps = summarize([t["turns_per_s"] for t in base_trials])
                cand_tps = summarize([t["turns_per_s"] for t in cand_trials])
                wall_delta_pct = (cand_wall["median"] - base_wall["median"]) / base_wall["median"] * 100.0
                tps_delta_pct = (cand_tps["median"] - base_tps["median"]) / base_tps["median"] * 100.0
                overhead["workloads"][wl] = {
                    "baseline_wall_s": base_wall,
                    "candidate_wall_s": cand_wall,
                    "baseline_turns_per_s": base_tps,
                    "candidate_turns_per_s": cand_tps,
                    "wall_overhead_pct": wall_delta_pct,
                    "tps_delta_pct": tps_delta_pct,
                }
            results["default_build_overhead"] = overhead

        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(results, indent=2) + "\n")
        print(f"==> Wrote baseline results to {args.output_json}", flush=True)


if __name__ == "__main__":
    main()
