#!/usr/bin/env bash
# End-to-end real OS boot verification for ruscv-sim:
#   1. OpenSBI v1.9 native vs `--transport tlm --dmi` cycle-exact parity
#   2. RV64GC (`rv64imafdc`) Linux 6.12 LTS + BusyBox + VirtIO-blk raw R/W persistence
#   3. RVA23 scalar (`--isa rva23-scalar`) Linux 6.12 LTS + interactive TTY stdin + /proc/cpuinfo
#   4. RVA23 scalar Linux 6.12 LTS ext4 mount + cold-reboot persistence on VirtIO-blk
#
# Upstream artifacts are downloaded once into RUSCV_LINUX_BOOT_CACHE (outside
# the checkout) and verified against pinned SHA-256 digests.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE_DIR="${RUSCV_LINUX_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot}"
REQUIRE_EXT4=0

while (($# > 0)); do
    case "$1" in
        --require-ext4)
            REQUIRE_EXT4=1
            shift
            ;;
        -h|--help)
            cat <<'USAGE'
Usage: scripts/verify_linux_boot.sh [--require-ext4]

Environment variables:
  RUSCV_LINUX_BOOT_CACHE   Directory for cached upstream firmware/kernel packages
                           (default: ${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot)
  RUSCV_SIM_BIN            Prebuilt ruscv-sim release binary (default: builds target/release/ruscv-sim)
USAGE
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

OPENSBI_URL="https://github.com/riscv-software-src/opensbi/releases/download/v1.9/opensbi-1.9-rv-bin.tar.xz"
OPENSBI_SHA="7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b"

BUSYBOX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/busybox-static-1.37.0-r15.apk"
BUSYBOX_SHA="c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224"

LINUX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/linux-lts-6.12.120-r0.apk"
LINUX_SHA="c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce"

for tool in dtc cpio gzip tar xz curl sha256sum python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required host tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

MKFS_EXT4=""
if command -v mkfs.ext4 >/dev/null 2>&1; then
    MKFS_EXT4="$(command -v mkfs.ext4)"
elif [ -x /sbin/mkfs.ext4 ]; then
    MKFS_EXT4="/sbin/mkfs.ext4"
elif [ "$REQUIRE_EXT4" -eq 1 ]; then
    echo "error: --require-ext4 set, but mkfs.ext4 is not available" >&2
    exit 1
fi

if [ -n "${RUSCV_SIM_BIN:-}" ]; then
    SIM_BIN="$RUSCV_SIM_BIN"
else
    echo "==> Building release ruscv-sim binary"
    SIM_BIN="$(
        cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --release --bin ruscv-sim --message-format=json \
            | python3 -c '
import json, sys
exe = None
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "ruscv-sim" and msg.get("executable"):
        exe = msg["executable"]
if not exe:
    sys.exit("error: cargo build did not report ruscv-sim executable path")
print(exe)
'
    )"
fi

mkdir -p "$CACHE_DIR"

fetch_verified() {
    local url="$1"
    local dst="$2"
    local expected_sha="$3"
    if [ -f "$dst" ]; then
        local actual
        actual="$(sha256sum "$dst" | awk '{print $1}')"
        if [ "$actual" = "$expected_sha" ]; then
            return 0
        fi
        echo "warning: cached $dst checksum mismatch ($actual != $expected_sha); re-downloading" >&2
        rm -f "$dst"
    fi
    echo "==> Downloading $(basename "$dst")"
    local tmp="${dst}.part.$$"
    curl -fsSL -o "$tmp" "$url"
    local actual
    actual="$(sha256sum "$tmp" | awk '{print $1}')"
    if [ "$actual" != "$expected_sha" ]; then
        rm -f "$tmp"
        echo "error: SHA-256 mismatch for $url (got $actual, expected $expected_sha)" >&2
        exit 1
    fi
    mv -f "$tmp" "$dst"
}

OPENSBI_TAR="$CACHE_DIR/opensbi-1.9-rv-bin.tar.xz"
BUSYBOX_APK="$CACHE_DIR/busybox-static-1.37.0-r15.apk"
LINUX_APK="$CACHE_DIR/linux-lts-6.12.120-r0.apk"

fetch_verified "$OPENSBI_URL" "$OPENSBI_TAR" "$OPENSBI_SHA"
fetch_verified "$BUSYBOX_URL" "$BUSYBOX_APK" "$BUSYBOX_SHA"
fetch_verified "$LINUX_URL" "$LINUX_APK" "$LINUX_SHA"

WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

echo "==> Extracting pinned firmware, kernel Image, modules, and BusyBox"
tar -xf "$OPENSBI_TAR" -C "$WORKDIR"
FW_JUMP="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"

mkdir -p "$WORKDIR/busybox_pkg" "$WORKDIR/linux_pkg"
tar -xzf "$BUSYBOX_APK" -C "$WORKDIR/busybox_pkg" 2>/dev/null || true
tar -xzf "$LINUX_APK" -C "$WORKDIR/linux_pkg" 2>/dev/null || true
BUSYBOX_BIN="$WORKDIR/busybox_pkg/bin/busybox.static"
gzip -dc "$WORKDIR/linux_pkg/boot/vmlinuz-lts" > "$WORKDIR/Image"

MODBASE="$(echo "$WORKDIR"/linux_pkg/lib/modules/*/kernel/drivers)"

# Helper: build a gzipped cpio initramfs with a custom /init script.
build_initramfs() {
    local init_script="$1"
    local out_cpio="$2"
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod ls cat dd sync uname dmesg poweroff echo head mkdir sleep true; do
        ln -sf busybox "$root/bin/$app"
    done
    gzip -dc "$MODBASE/virtio/virtio_ring.ko.gz" > "$root/lib/modules/virtio_ring.ko"
    gzip -dc "$MODBASE/virtio/virtio.ko.gz" > "$root/lib/modules/virtio.ko"
    gzip -dc "$MODBASE/virtio/virtio_mmio.ko.gz" > "$root/lib/modules/virtio_mmio.ko"
    gzip -dc "$MODBASE/block/virtio_blk.ko.gz" > "$root/lib/modules/virtio_blk.ko"
    cp "$init_script" "$root/init"
    chmod +x "$root/init"
    (cd "$root" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$out_cpio"
}

# Helper: compile a canonical DTS with optional initrd start/end injected into /chosen.
compile_dtb() {
    local src_dts="$1"
    local out_dtb="$2"
    local initrd_start="${3:-}"
    local initrd_file="${4:-}"
    local tmp_dts="$WORKDIR/$(basename "$out_dtb").dts"
    cp "$src_dts" "$tmp_dts"
    if [ -n "$initrd_start" ] && [ -n "$initrd_file" ]; then
        local size end_hex
        size="$(stat -c %s "$initrd_file")"
        end_hex="$(printf "0x%x" $((initrd_start + size)))"
        python3 - "$tmp_dts" "$initrd_start" "$end_hex" <<'PY'
import sys, pathlib
p = pathlib.Path(sys.argv[1])
start, end = sys.argv[2], sys.argv[3]
text = p.read_text()
needle = 'stdout-path = "/soc/serial@10000000";'
replacement = (
    needle
    + f'\n\t\tlinux,initrd-start = <0x0 {start}>;'
    + f'\n\t\tlinux,initrd-end = <0x0 {end}>;'
)
assert needle in text, "stdout-path anchor missing in DTS"
p.write_text(text.replace(needle, replacement, 1))
PY
    fi
    local dtc_err
    dtc_err="$(dtc -I dts -O dtb -o "$out_dtb" "$tmp_dts" 2>&1)"
    if [ -n "$dtc_err" ]; then
        echo "error: dtc emitted warnings/errors for $src_dts:" >&2
        echo "$dtc_err" >&2
        exit 1
    fi
}

now_ns() {
    python3 -c 'import time; print(time.monotonic_ns())'
}

format_timing() {
    python3 - "$1" "$2" "$3" <<'PY'
import sys
cycles, t0, t1 = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
elapsed = max((t1 - t0) / 1e9, 1e-6)
mips = cycles / elapsed / 1e6
print(f"{cycles} cycles in {elapsed:.2f}s ({mips:.2f} MIPS)")
PY
}

INITRD_START="0x85000000"

# ---------------------------------------------------------------------------
# 1. OpenSBI v1.9 firmware boot: native vs `--transport tlm --dmi` parity
# ---------------------------------------------------------------------------
echo "==> [1/4] OpenSBI v1.9 native vs TLM+DMI parity"
python3 - "$WORKDIR/tiny_shutdown.bin" <<'PY'
import struct, sys, pathlib
# S-mode SBI SRST shutdown (eid=0x53525354, fid=0, type=0, reason=0)
insns = [
    0x535258b7,  # lui a7, 0x53525
    0x35488893,  # addi a7, a7, 0x354
    0x00000813,  # addi a6, x0, 0
    0x00000513,  # addi a0, x0, 0
    0x00000593,  # addi a1, x0, 0
    0x00000073,  # ecall
]
pathlib.Path(sys.argv[1]).write_bytes(b"".join(struct.pack("<I", i) for i in insns))
PY
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt.dts" "$WORKDIR/opensbi.dtb"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --ram-size 128M \
    --dtb "$WORKDIR/opensbi.dtb" --kernel "$WORKDIR/tiny_shutdown.bin" \
    --console --max-cycles 20000000 < /dev/null > "$WORKDIR/opensbi_native.log"
T1="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --transport tlm --dmi --ram-size 128M \
    --dtb "$WORKDIR/opensbi.dtb" --kernel "$WORKDIR/tiny_shutdown.bin" \
    --console --max-cycles 20000000 < /dev/null > "$WORKDIR/opensbi_tlm.log"
T2="$(now_ns)"

NATIVE_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/opensbi_native.log" | awk '{print $2}')"
TLM_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/opensbi_tlm.log" | awk '{print $2}')"
grep -q "OpenSBI v1.9" "$WORKDIR/opensbi_native.log"
grep -q "aclint-mtimer @ 1000000000Hz" "$WORKDIR/opensbi_native.log"
grep -q "Status:     SUCCESS" "$WORKDIR/opensbi_native.log"
grep -q "Status:     SUCCESS" "$WORKDIR/opensbi_tlm.log"
if [ "$NATIVE_CYCLES" != "$TLM_CYCLES" ]; then
    echo "error: OpenSBI native ($NATIVE_CYCLES) vs TLM+DMI ($TLM_CYCLES) cycle mismatch" >&2
    exit 1
fi
echo "    PASS: OpenSBI v1.9 native ($(format_timing "$NATIVE_CYCLES" "$T0" "$T1")) == TLM+DMI ($(format_timing "$TLM_CYCLES" "$T1" "$T2"))"

# ---------------------------------------------------------------------------
# 2. RV64GC Linux 6.12 LTS + BusyBox + VirtIO-blk raw R/W persistence
# ---------------------------------------------------------------------------
echo "==> [2/4] RV64GC Linux 6.12 LTS + VirtIO-blk raw R/W persistence"
cat > "$WORKDIR/init_rv64gc.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RV64GC-READY ==="
uname -a
insmod /lib/modules/virtio_ring.ko
insmod /lib/modules/virtio.ko
insmod /lib/modules/virtio_mmio.ko
insmod /lib/modules/virtio_blk.ko
echo "DISK-S0:$(dd if=/dev/vda bs=512 count=1 2>/dev/null | head -c 23)"
printf "RUSCV-LINUX-WROTE-OK\n" | dd of=/dev/vda bs=512 seek=1 conv=notrunc 2>/dev/null
sync
cat /proc/interrupts
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rv64gc.sh" "$WORKDIR/initramfs_rv64gc.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt.dts" "$WORKDIR/rv64gc.dtb" "$INITRD_START" "$WORKDIR/initramfs_rv64gc.cpio.gz"

dd if=/dev/zero of="$WORKDIR/raw_disk.img" bs=512 count=2048 2>/dev/null
printf "RUSCV-HOST-SEED-SECTOR0" | dd of="$WORKDIR/raw_disk.img" bs=1 conv=notrunc 2>/dev/null

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --ram-size 128M \
    --dtb "$WORKDIR/rv64gc.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_rv64gc.cpio.gz" --initrd-addr "$INITRD_START" \
    --disk "$WORKDIR/raw_disk.img" --console \
    --max-cycles 2000000000 < /dev/null > "$WORKDIR/rv64gc.log"
T1="$(now_ns)"

grep -q "=== RUSCV-RV64GC-READY ===" "$WORKDIR/rv64gc.log"
grep -q "DISK-S0:RUSCV-HOST-SEED-SECTOR0" "$WORKDIR/rv64gc.log"
grep -q "RISC-V INTC   5 Edge      riscv-timer" "$WORKDIR/rv64gc.log"
grep -q "SiFive PLIC  10 Edge      ttyS0" "$WORKDIR/rv64gc.log"
grep -q "SiFive PLIC   8 Edge      virtio0" "$WORKDIR/rv64gc.log"
grep -q "Status:     SUCCESS" "$WORKDIR/rv64gc.log"
HOST_S1="$(dd if="$WORKDIR/raw_disk.img" bs=512 skip=1 count=1 2>/dev/null | head -c 20)"
if [ "$HOST_S1" != "RUSCV-LINUX-WROTE-OK" ]; then
    echo "error: host disk sector 1 mismatch: '$HOST_S1'" >&2
    exit 1
fi
RV64GC_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/rv64gc.log" | awk '{print $2}')"
echo "    PASS: RV64GC Linux 6.12 + VirtIO-blk ($(format_timing "$RV64GC_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 3. RVA23 Scalar Linux 6.12 LTS + interactive TTY stdin + /proc/cpuinfo
# ---------------------------------------------------------------------------
echo "==> [3/4] RVA23 scalar Linux 6.12 LTS + interactive TTY stdin"
cat > "$WORKDIR/init_rva23.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RVA23-READY ==="
cat /proc/cpuinfo
echo "=== INTERACTIVE-PROMPT ==="
read -r CMD
echo "GOT-CMD:[$CMD]"
eval "$CMD"
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rva23.sh" "$WORKDIR/initramfs_rva23.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23.dts" "$WORKDIR/rva23.dtb" "$INITRD_START" "$WORKDIR/initramfs_rva23.cpio.gz"

T0="$(now_ns)"
python3 - "$SIM_BIN" "$FW_JUMP" "$WORKDIR/rva23.dtb" "$WORKDIR/Image" "$WORKDIR/initramfs_rva23.cpio.gz" "$INITRD_START" "$WORKDIR/rva23.log" <<'PY'
import subprocess, sys, pathlib

sim_bin, fw_jump, dtb, kernel, initrd, initrd_start, log_path = sys.argv[1:]
cmd = [
    sim_bin, "run",
    "--raw", fw_jump,
    "--isa", "rva23-scalar",
    "--ram-size", "128M",
    "--dtb", dtb, "--dtb-addr", "0x87000000",
    "--kernel", kernel,
    "--initrd", initrd, "--initrd-addr", initrd_start,
    "--console",
    "--max-cycles", "2000000000",
]
p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, bufsize=0)
buf = bytearray()
sent = False
while True:
    chunk = p.stdout.read(256)
    if not chunk:
        break
    buf.extend(chunk)
    if not sent and b"=== INTERACTIVE-PROMPT ===" in buf:
        p.stdin.write(b"echo HELLO-INTERACTIVE-RVA23 && uname -r\n")
        p.stdin.flush()
        sent = True
p.wait()
pathlib.Path(log_path).write_bytes(bytes(buf))
assert p.returncode == 0, f"rva23 Linux exited with {p.returncode}"
assert sent, "never observed interactive prompt"
PY
T1="$(now_ns)"

for ext in zicbom zicboz zicond zba zbb zbs zcb zfa zfhmin zawrs zihintpause zihintntl zimop zcmop sstc; do
    if ! grep -E '^isa[[:space:]]*:' "$WORKDIR/rva23.log" | grep -q "$ext"; then
        echo "error: expected RVA23 extension '$ext' missing from Linux /proc/cpuinfo" >&2
        exit 1
    fi
done
# Verify exact OpenSBI extension line and standalone command output lines
# (stripping serial CRLF) so extra extensions or `GOT-CMD:[...]` alone cannot pass.
python3 - "$WORKDIR/rva23.log" <<'PY'
import pathlib, re, sys
lines = [line.rstrip("\r") for line in pathlib.Path(sys.argv[1]).read_text(errors="replace").splitlines()]
assert "Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,f,d" in lines, "OpenSBI Boot HART ISA Extensions line mismatch"
assert "GOT-CMD:[echo HELLO-INTERACTIVE-RVA23 && uname -r]" in lines, "missing echoed GOT-CMD line"
assert "HELLO-INTERACTIVE-RVA23" in lines, "missing standalone HELLO-INTERACTIVE-RVA23 output line"
assert any(re.fullmatch(r"6\.12\.[0-9]+-0-lts", l) for l in lines), "missing standalone uname -r release line"
PY
grep -q "Status:     SUCCESS" "$WORKDIR/rva23.log"
RVA23_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/rva23.log" | awk '{print $2}')"
echo "    PASS: RVA23 scalar Linux 6.12 + interactive TTY ($(format_timing "$RVA23_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 4. Ext4 filesystem mount + cold-reboot persistence on VirtIO-blk
# ---------------------------------------------------------------------------
if [ -n "$MKFS_EXT4" ]; then
    echo "==> [4/4] RVA23 scalar Linux 6.12 ext4 mount + cold-reboot persistence"
    dd if=/dev/zero of="$WORKDIR/ext4.img" bs=1M count=4 2>/dev/null
    "$MKFS_EXT4" -q -F "$WORKDIR/ext4.img"

    cat > "$WORKDIR/init_ext4.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
insmod /lib/modules/virtio_ring.ko
insmod /lib/modules/virtio.ko
insmod /lib/modules/virtio_mmio.ko
insmod /lib/modules/virtio_blk.ko
mount -t ext4 /dev/vda /mnt
if [ -f /mnt/boot_marker ]; then
    echo "EXT4-READBACK:$(cat /mnt/boot_marker)"
else
    echo "boot-1-ext4-ok" > /mnt/boot_marker
    echo "EXT4-WRITTEN"
fi
sync
umount /mnt
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_ext4.sh" "$WORKDIR/initramfs_ext4.cpio.gz"
    compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23.dts" "$WORKDIR/ext4.dtb" "$INITRD_START" "$WORKDIR/initramfs_ext4.cpio.gz"

    for pass in 1 2; do
        T0="$(now_ns)"
        "$SIM_BIN" run \
            --raw "$FW_JUMP" --isa rva23-scalar --ram-size 128M \
            --dtb "$WORKDIR/ext4.dtb" --dtb-addr 0x87000000 \
            --kernel "$WORKDIR/Image" \
            --initrd "$WORKDIR/initramfs_ext4.cpio.gz" --initrd-addr "$INITRD_START" \
            --disk "$WORKDIR/ext4.img" --console \
            --max-cycles 2000000000 < /dev/null > "$WORKDIR/ext4_boot${pass}.log"
        T1="$(now_ns)"
        grep -q "Status:     SUCCESS" "$WORKDIR/ext4_boot${pass}.log"
        EXT4_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/ext4_boot${pass}.log" | awk '{print $2}')"
        echo "    ext4 boot ${pass}: $(format_timing "$EXT4_CYCLES" "$T0" "$T1")"
    done
    grep -q "EXT4-WRITTEN" "$WORKDIR/ext4_boot1.log"
    grep -q "EXT4-READBACK:boot-1-ext4-ok" "$WORKDIR/ext4_boot2.log"
    echo "    PASS: ext4 file persisted across cold reboot"
else
    echo "==> [4/4] SKIP: mkfs.ext4 not found (pass --require-ext4 to fail if missing)"
fi

echo "Linux OS boot verification: ALL CHECKS PASSED"
