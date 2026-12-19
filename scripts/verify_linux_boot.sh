#!/usr/bin/env bash
# End-to-end real OS boot verification for ruscv-sim:
#   1. OpenSBI v1.9 native vs `--transport tlm --dmi` cycle-exact parity
#   2. RV64GC (`rv64imafdc`) Linux 6.12 LTS + BusyBox + VirtIO-blk raw R/W persistence
#   3. RVA23 scalar (`--isa rva23-scalar`) Linux 6.12 LTS + interactive TTY stdin + /proc/cpuinfo
#   4. RVA23 scalar Linux 6.12 LTS ext4 mount + cold-reboot persistence on VirtIO-blk
#   5. RVA23 + RVV 1.0 (`--isa rva23-scalar --rvv`, VLEN=128 & VLEN=256) real Linux 6.12
#      userspace verification (lazy VS trap, V1-V4 ops, preemptive context switch, SIGUSR1 restore)
#   6. RVA23U64 preset (`--isa rva23u64`) Linux 6.12 LTS + Sv57 + /proc/cpuinfo + RVV userspace test
#   7. RVA23S64 preset (`--isa rva23s64`, Svade default) Linux 6.12 LTS + Sv57 + /proc/cpuinfo + RVV test
#   8. RVA23S64 preset (`--isa rva23s64 --transport tlm --dmi`) Linux 6.12 LTS + Sv57 + /proc/cpuinfo
#
# For Milestone 5-D (Linux 6.12 KVM host + single-vCPU kvmtool guest under
# `--isa rva23s64`), see the sibling script `scripts/verify_kvm_guest.sh`.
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

RVV_ASM_MODE=""
RISCV_PREFIX=""
if command -v llvm-mc >/dev/null 2>&1 && command -v llvm-objcopy >/dev/null 2>&1; then
    RVV_ASM_MODE="llvm"
else
    for prefix in riscv64-linux-gnu- riscv64-unknown-elf-; do
        if command -v "${prefix}as" >/dev/null 2>&1 \
            && command -v "${prefix}ld" >/dev/null 2>&1 \
            && command -v "${prefix}objcopy" >/dev/null 2>&1; then
            RVV_ASM_MODE="binutils"
            RISCV_PREFIX="$prefix"
            break
        fi
    done
fi
if [ -z "$RVV_ASM_MODE" ]; then
    echo "error: need llvm-mc + llvm-objcopy or riscv64-{linux-gnu,unknown-elf}-{as,ld,objcopy} for RVV userspace test" >&2
    exit 1
fi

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

if [ -n "${TMPDIR:-}" ]; then
    mkdir -p "$TMPDIR"
fi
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

# Helper: build a gzipped cpio initramfs with a custom /init script and optional extra binary.
build_initramfs() {
    local init_script="$1"
    local out_cpio="$2"
    local extra_bin="${3:-}"
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod ls cat dd sync uname dmesg poweroff echo head mkdir sleep true; do
        ln -sf busybox "$root/bin/$app"
    done
    if [ -n "$extra_bin" ]; then
        cp "$extra_bin" "$root/bin/$(basename "$extra_bin")"
        chmod +x "$root/bin/$(basename "$extra_bin")"
    fi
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
echo "==> [1/8] OpenSBI v1.9 native vs TLM+DMI parity"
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
echo "==> [2/8] RV64GC Linux 6.12 LTS + VirtIO-blk raw R/W persistence"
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
echo "==> [3/8] RVA23 scalar Linux 6.12 LTS + interactive TTY stdin"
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
    echo "==> [4/8] RVA23 scalar Linux 6.12 ext4 mount + cold-reboot persistence"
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
    echo "==> [4/8] SKIP: mkfs.ext4 not found (pass --require-ext4 to fail if missing)"
fi

# ---------------------------------------------------------------------------
# 5. RVA23 + RVV 1.0 real Linux 6.12 userspace verification (VLEN=128 & 256)
# ---------------------------------------------------------------------------
echo "==> [5/8] RVA23 + RVV 1.0 real Linux 6.12 userspace verification (VLEN=128 & VLEN=256)"
cat > "$WORKDIR/rvv_user_test.s" <<'ASM'
.text
.globl _start
_start:
    addi sp, sp, -128

    # 1. Userspace RVV first use & vlenb width detection:
    #    Executes vsetvli and reads vlenb = VLEN / 8 (16 for VLEN=128, 32 for VLEN=256).
    vsetvli t0, x0, e32, m1, ta, ma
    csrr s0, vlenb

    lla a1, str_vlenb_prefix
    li a2, 6
    jal ra, write_str
    mv a0, s0
    jal ra, print_u64
    jal ra, print_nl

    # 2. Full RVV 1.0 userspace computation (integer, memory, FP):
    li a0, 4
    vsetvli t0, a0, e32, m1, ta, ma
    li t1, 4
    bne t0, t1, fail_compute

    vid.v v1                # [0, 1, 2, 3]
    vmv.v.i v2, 10          # [10, 10, 10, 10]
    vadd.vv v3, v1, v2      # [10, 11, 12, 13]
    li t1, 3
    vmul.vx v4, v3, t1      # [30, 33, 36, 39]
    vse32.v v4, (sp)
    vle32.v v5, (sp)
    vmv.v.i v0, 0
    vredsum.vs v6, v5, v0   # 30 + 33 + 36 + 39 = 138
    vmv.x.s s1, v6
    li t1, 138
    bne s1, t1, fail_compute

    li t1, 0x40800000       # 4.0f
    fmv.w.x fa0, t1
    vfmv.v.f v1, fa0
    vfsqrt.v v2, v1         # [2.0f, 2.0f, 2.0f, 2.0f]
    li t1, 0x40400000       # 3.0f
    fmv.w.x fa1, t1
    vfmv.v.f v3, fa1
    li t1, 0x40a00000       # 5.0f
    fmv.w.x fa2, t1
    vfmv.v.f v4, fa2
    vfmacc.vv v4, v2, v3    # [11.0f, 11.0f, 11.0f, 11.0f]
    fmv.w.x fa3, zero
    vfmv.v.f v0, fa3
    vfredosum.vs v5, v4, v0 # 44.0f (0x42300000)
    vfmv.f.s fa4, v5
    fmv.x.w s2, fa4
    li t1, 0xffffffff
    and s2, s2, t1
    li t1, 0x42300000
    bne s2, t1, fail_compute

    lla a1, str_compute_ok
    li a2, 33
    jal ra, write_str

    # 3. Real Linux kernel vector context switch (clone + preemption + wait4):
    #    Linux 6.12's RISC-V vector syscall ABI discards vstate on ecall, so
    #    parent and child run pure-userspace vector loops tracked via a shared
    #    mmap page while 1 kHz CONFIG_PREEMPT timer ticks drive real kernel
    #    __riscv_v_vstate_save / __riscv_v_vstate_restore across tasks.
    #    mmap(NULL, 4096, PROT_READ|PROT_WRITE=3, MAP_SHARED|MAP_ANONYMOUS=0x21, -1, 0)
    li a0, 0
    li a1, 4096
    li a2, 3
    li a3, 0x21
    li a4, -1
    li a5, 0
    li a7, 222              # mmap
    ecall
    bltz a0, fail_ctx
    mv s3, a0               # [0]=last_owner, [8]=switches, [16]=ctx_done, [24]=sig_ready

    sd zero, 0(s3)
    sd zero, 8(s3)
    sd zero, 16(s3)
    sd zero, 24(s3)

    li a0, 17               # SIGCHLD
    li a1, 0
    li a2, 0
    li a3, 0
    li a4, 0
    li a7, 220              # clone
    ecall
    bltz a0, fail_ctx
    bnez a0, ctx_parent

ctx_child:
    vsetvli s4, x0, e32, m1, ta, ma
    csrr t0, vlenb
    srli t0, t0, 2
    bne s4, t0, ctx_child_fail
    csrr s5, vtype
    vid.v v9
    li t0, 0x100
    vadd.vx v1, v9, t0
    li t0, 0x200
    vadd.vx v2, v9, t0
    li t0, 0x300
    vadd.vx v3, v9, t0
    li t0, 0x400
    vadd.vx v4, v9, t0
    li t0, 0x500
    vadd.vx v5, v9, t0
    li t0, 0x600
    vadd.vx v6, v9, t0
    li t0, 0x700
    vadd.vx v7, v9, t0
    li t0, 0x800
    vadd.vx v8, v9, t0

    # Competing FP32 pattern in v14: v14[i] = (i + 1) * 1.5f
    vadd.vi v11, v9, 1
    vfcvt.f.x.v v14, v11
    li t0, 0x3fc00000
    fmv.w.x fa0, t0
    vfmul.vf v14, v14, fa0

    li s7, 20000000
ctx_child_loop:
    csrr t0, vl
    bne t0, s4, ctx_child_fail
    csrr t0, vtype
    bne t0, s5, ctx_child_fail

    # Per-register, per-lane identity check across v1..v8
    vid.v v10
    li t0, 0x100
    vadd.vx v11, v10, t0
    vmseq.vv v0, v1, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x200
    vadd.vx v11, v10, t0
    vmseq.vv v0, v2, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x300
    vadd.vx v11, v10, t0
    vmseq.vv v0, v3, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x400
    vadd.vx v11, v10, t0
    vmseq.vv v0, v4, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x500
    vadd.vx v11, v10, t0
    vmseq.vv v0, v5, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x600
    vadd.vx v11, v10, t0
    vmseq.vv v0, v6, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x700
    vadd.vx v11, v10, t0
    vmseq.vv v0, v7, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail
    li t0, 0x800
    vadd.vx v11, v10, t0
    vmseq.vv v0, v8, v11
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail

    # Per-lane bit-exact check on competing FP32 v14
    vadd.vi v11, v10, 1
    vfcvt.f.x.v v12, v11
    li t0, 0x3fc00000
    fmv.w.x fa0, t0
    vfmul.vf v12, v12, fa0
    vmseq.vv v0, v14, v12
    vcpop.m t1, v0
    bne t1, s4, ctx_child_fail

    li t2, 2
    amoswap.d t3, t2, (s3)
    beq t3, t2, 1f
    beqz t3, 1f
    li t4, 1
    addi t5, s3, 8
    amoadd.d zero, t4, (t5)
1:
    ld t5, 16(s3)
    bnez t5, ctx_child_ok
    addi s7, s7, -1
    bnez s7, ctx_child_loop
ctx_child_ok:
    li a0, 0
    li a7, 94
    ecall
ctx_child_fail:
    li a0, 1
    li a7, 94
    ecall

ctx_parent:
    mv s8, a0
    vsetvli s4, x0, e64, m1, ta, ma
    csrr t0, vlenb
    srli t0, t0, 3
    bne s4, t0, fail_ctx
    csrr s5, vtype
    vid.v v9
    li t0, 0x1000
    vadd.vx v1, v9, t0
    li t0, 0x2000
    vadd.vx v2, v9, t0
    li t0, 0x3000
    vadd.vx v3, v9, t0
    li t0, 0x4000
    vadd.vx v4, v9, t0
    li t0, 0x5000
    vadd.vx v5, v9, t0
    li t0, 0x6000
    vadd.vx v6, v9, t0
    li t0, 0x7000
    vadd.vx v7, v9, t0
    li t0, 0x8000
    vadd.vx v8, v9, t0

    # Competing FP64 pattern in v14: v14[i] = 2.0d * (i + 1) + 2.0d = [4.0d, 6.0d, ...]
    li t0, 0x40000000       # 2.0d
    slli t0, t0, 32
    fmv.d.x fa0, t0
    vfmv.v.f v14, fa0
    vadd.vi v11, v9, 1
    vfcvt.f.x.v v15, v11
    vfmacc.vf v14, fa0, v15

    li s7, 20000000
ctx_parent_loop:
    csrr t0, vl
    bne t0, s4, fail_ctx
    csrr t0, vtype
    bne t0, s5, fail_ctx

    # Per-register, per-lane identity check across v1..v8
    vid.v v10
    li t0, 0x1000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v1, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x2000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v2, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x3000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v3, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x4000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v4, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x5000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v5, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x6000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v6, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x7000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v7, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx
    li t0, 0x8000
    vadd.vx v11, v10, t0
    vmseq.vv v0, v8, v11
    vcpop.m t1, v0
    bne t1, s4, fail_ctx

    # Per-lane bit-exact check on competing FP64 v14
    li t0, 0x40000000       # 2.0d
    slli t0, t0, 32
    fmv.d.x fa0, t0
    vfmv.v.f v12, fa0
    vadd.vi v11, v10, 1
    vfcvt.f.x.v v13, v11
    vfmacc.vf v12, fa0, v13
    vmseq.vv v0, v14, v12
    vcpop.m t1, v0
    bne t1, s4, fail_ctx

    li t2, 1
    amoswap.d t3, t2, (s3)
    beq t3, t2, 1f
    beqz t3, 1f
    li t4, 1
    addi t5, s3, 8
    amoadd.d zero, t4, (t5)
1:
    ld t5, 8(s3)
    li t6, 4
    bge t5, t6, ctx_parent_done
    addi s7, s7, -1
    bnez s7, ctx_parent_loop
    j fail_ctx

ctx_parent_done:
    li t0, 1
    sd t0, 16(s3)
    ld s10, 8(s3)

    mv a0, s8
    mv a1, sp
    li a2, 0
    li a3, 0
    li a7, 260              # wait4
    ecall
    bltz a0, fail_ctx
    lw t0, 0(sp)
    bnez t0, fail_ctx

    lla a1, str_ctx_ok
    li a2, 16
    jal ra, write_str
    mv a0, s10
    jal ra, print_u64
    jal ra, print_nl

    # 4. Real Linux signal delivery vector save/restore (SIGUSR1):
    #    Parent loads sentinels into v2..v3, sets sig_ready, and spins in
    #    userspace (no ecall) while child sends SIGUSR1 asynchronously.
    #    sig_handler clobbers vtype/vl and v2..v3 with 0xBAD, then returns via
    #    vDSO rt_sigreturn; parent verifies vl, vtype, and v2..v3 are restored.
    lla t0, sig_handler
    sd t0, 0(sp)
    sd zero, 8(sp)
    sd zero, 16(sp)
    sd zero, 24(sp)
    li a0, 10               # SIGUSR1
    mv a1, sp
    li a2, 0
    li a3, 8
    li a7, 134              # rt_sigaction
    ecall
    bltz a0, fail_sig

    li a7, 172              # getpid
    ecall
    mv s2, a0

    li a0, 17               # SIGCHLD
    li a1, 0
    li a2, 0
    li a3, 0
    li a4, 0
    li a7, 220              # clone
    ecall
    bltz a0, fail_sig
    bnez a0, sig_parent

sig_child:
    ld t0, 24(s3)
    beqz t0, sig_child

    mv a0, s2
    li a1, 10               # SIGUSR1
    li a7, 129              # kill
    ecall

    li a0, 0
    li a7, 94
    ecall

sig_parent:
    mv s10, a0              # child pid
    vsetvli s4, x0, e64, m1, ta, ma
    csrr t0, vlenb
    srli t0, t0, 3
    bne s4, t0, fail_sig
    csrr s5, vtype

    li s6, 0x12345678
    slli s6, s6, 32
    li t0, 0x7abcdef0
    or s6, s6, t0

    li s7, 0x0fedcba9
    slli s7, s7, 32
    li t0, 0x13572468
    or s7, s7, t0

    vid.v v9
    vadd.vx v2, v9, s6
    vadd.vx v3, v9, s7

    li t0, 1
    fence rw, rw
    sd t0, 24(s3)           # signal child that v2..v3 hold live sentinels

    lla t1, sig_done
wait_sig_loop:
    ld t2, 0(t1)
    beqz t2, wait_sig_loop

    csrr t0, vl
    bne t0, s4, fail_sig
    csrr t0, vtype
    bne t0, s5, fail_sig

    # Per-register, per-lane identity check: v2[i] == s6 + i and v3[i] == s7 + i
    vid.v v10
    vadd.vx v11, v10, s6
    vmseq.vv v0, v2, v11
    vcpop.m t3, v0
    bne t3, s4, fail_sig
    vadd.vx v11, v10, s7
    vmseq.vv v0, v3, v11
    vcpop.m t3, v0
    bne t3, s4, fail_sig

    mv a0, s10
    mv a1, sp
    li a2, 0
    li a3, 0
    li a7, 260              # wait4
    ecall
    bltz a0, fail_sig
    lw t0, 0(sp)
    bnez t0, fail_sig

    lla a1, str_sig_ok
    li a2, 13
    jal ra, write_str

    li a0, 0
    li a7, 94
    ecall

sig_handler:
    vsetvli t0, x0, e16, m1, ta, ma
    li t1, 0xBAD
    vmv.v.x v2, t1
    vmv.v.x v3, t1
    lla t2, sig_done
    li t3, 1
    sd t3, 0(t2)
    ret

fail_compute:
    lla a1, str_fail_compute
    li a2, 13
    jal ra, write_str
    li a0, 1
    li a7, 94
    ecall

fail_ctx:
    lla a1, str_fail_ctx
    li a2, 9
    jal ra, write_str
    li a0, 2
    li a7, 94
    ecall

fail_sig:
    lla a1, str_fail_sig
    li a2, 9
    jal ra, write_str
    li a0, 3
    li a7, 94
    ecall

write_str:
    li a0, 1
    li a7, 64
    ecall
    ret

print_nl:
    addi sp, sp, -16
    li t0, '\n'
    sb t0, 0(sp)
    li a0, 1
    mv a1, sp
    li a2, 1
    li a7, 64
    ecall
    addi sp, sp, 16
    ret

print_u64:
    addi sp, sp, -48
    sd ra, 40(sp)
    addi t0, sp, 32
    li t1, 10
    beqz a0, 2f
1:
    remu t2, a0, t1
    divu a0, a0, t1
    addi t2, t2, '0'
    addi t0, t0, -1
    sb t2, 0(t0)
    bnez a0, 1b
    j 3f
2:
    li t2, '0'
    addi t0, t0, -1
    sb t2, 0(t0)
3:
    addi a2, sp, 32
    sub a2, a2, t0
    mv a1, t0
    li a0, 1
    li a7, 64
    ecall
    ld ra, 40(sp)
    addi sp, sp, 48
    ret

.align 3
sig_done:
    .dword 0

str_vlenb_prefix:
    .ascii "VLENB="
str_compute_ok:
    .ascii "COMPUTE=PASS INT=138 FP=42300000\n"
str_ctx_ok:
    .ascii "CTX_SWITCH=PASS:"
str_sig_ok:
    .ascii "SIG_RVV=PASS\n"
str_fail_compute:
    .ascii "COMPUTE=FAIL\n"
str_fail_ctx:
    .ascii "CTX=FAIL\n"
str_fail_sig:
    .ascii "SIG=FAIL\n"
ASM

if [ "$RVV_ASM_MODE" = "llvm" ]; then
    llvm-mc --triple=riscv64 --mattr=+a,+v,+m,+f,+d,-c --filetype=obj \
        "$WORKDIR/rvv_user_test.s" -o "$WORKDIR/rvv_user_test.o"
    if command -v llvm-readelf >/dev/null 2>&1; then
        llvm-readelf -r "$WORKDIR/rvv_user_test.o" | grep -q "There are no relocations"
    fi
    llvm-objcopy -O binary -j .text "$WORKDIR/rvv_user_test.o" "$WORKDIR/rvv_user_test.bin"
else
    "${RISCV_PREFIX}as" -march=rv64imafdv -mno-relax \
        "$WORKDIR/rvv_user_test.s" -o "$WORKDIR/rvv_user_test.o"
    "${RISCV_PREFIX}ld" -Ttext=0x10000 "$WORKDIR/rvv_user_test.o" -o "$WORKDIR/rvv_user_test.linked"
    "${RISCV_PREFIX}objcopy" -O binary -j .text "$WORKDIR/rvv_user_test.linked" "$WORKDIR/rvv_user_test.bin"
fi

python3 - "$WORKDIR/rvv_user_test.bin" "$WORKDIR/rvv_user_test" <<'PY'
import pathlib, struct, sys

payload = pathlib.Path(sys.argv[1]).read_bytes()
ehdr = struct.pack(
    "<16sHHIQQQIHHHHHH",
    b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
    2,        # ET_EXEC
    243,      # EM_RISCV
    1,        # EV_CURRENT
    0x10000,  # e_entry
    64,       # e_phoff
    0,        # e_shoff
    4,        # e_flags (EF_RISCV_FLOAT_ABI_DOUBLE)
    64,       # e_ehsize
    56,       # e_phentsize
    1,        # e_phnum
    0, 0, 0,
)
phdr = struct.pack(
    "<IIQQQQQQ",
    1,                   # PT_LOAD
    7,                   # PF_R | PF_W | PF_X
    0x1000,              # p_offset
    0x10000,             # p_vaddr
    0x10000,             # p_paddr
    len(payload),        # p_filesz
    len(payload) + 4096, # p_memsz
    0x1000,              # p_align
)
elf = ehdr + phdr + b"\x00" * (0x1000 - len(ehdr) - len(phdr)) + payload
pathlib.Path(sys.argv[2]).write_bytes(elf)
PY
chmod +x "$WORKDIR/rvv_user_test"

cat > "$WORKDIR/init_rva23v.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RVA23V-READY ==="
cat /proc/cpuinfo
/bin/rvv_user_test
echo "RVV-USER-RC:$?"
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rva23v.sh" "$WORKDIR/initramfs_rva23v.cpio.gz" "$WORKDIR/rvv_user_test"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23v.dts" "$WORKDIR/rva23v.dtb" "$INITRD_START" "$WORKDIR/initramfs_rva23v.cpio.gz"

run_rva23v_case() {
    local expected_vlenb="$1"
    shift
    local log_path="$1"
    shift
    local t0 t1 cycles
    t0="$(now_ns)"
    "$SIM_BIN" run \
        --raw "$FW_JUMP" --isa rva23-scalar --rvv "$@" --ram-size 128M \
        --dtb "$WORKDIR/rva23v.dtb" --dtb-addr 0x87000000 \
        --kernel "$WORKDIR/Image" \
        --initrd "$WORKDIR/initramfs_rva23v.cpio.gz" --initrd-addr "$INITRD_START" \
        --console --max-cycles 2000000000 < /dev/null > "$log_path"
    t1="$(now_ns)"

    python3 - "$log_path" "$expected_vlenb" <<'PY'
import pathlib, re, sys

log_path, expected_vlenb = sys.argv[1], sys.argv[2]
lines = [line.rstrip("\r") for line in pathlib.Path(log_path).read_text(errors="replace").splitlines()]
assert "Boot HART Base ISA          : rv64imafdcv" in lines, "OpenSBI Boot HART Base ISA mismatch"
assert "Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,v,f,d" in lines, "OpenSBI Boot HART ISA Extensions mismatch"
isa_lines = [l for l in lines if re.match(r"^isa\s*:", l)]
assert isa_lines, "missing /proc/cpuinfo isa line"
for token in ("rv64imafdcv", "zve32f", "zve32x", "zve64d", "zve64f", "zve64x", "sstc"):
    assert token in isa_lines[0], f"missing '{token}' in /proc/cpuinfo isa: {isa_lines[0]}"
assert f"VLENB={expected_vlenb}" in lines, f"missing VLENB={expected_vlenb}"
assert "COMPUTE=PASS INT=138 FP=42300000" in lines, "missing COMPUTE=PASS INT=138 FP=42300000"
ctx_lines = [l for l in lines if l.startswith("CTX_SWITCH=PASS:")]
assert ctx_lines and int(ctx_lines[0].split(":", 1)[1]) >= 4, f"invalid CTX_SWITCH line: {ctx_lines}"
assert "SIG_RVV=PASS" in lines, "missing SIG_RVV=PASS"
assert "RVV-USER-RC:0" in lines, "rvv_user_test did not exit 0"
assert any(l == "Status:     SUCCESS" for l in lines), "simulator did not exit with Status: SUCCESS"
print(f"    VLENB={expected_vlenb} COMPUTE=PASS {ctx_lines[0]} SIG_RVV=PASS")
PY
    cycles="$(grep -E '^Cycles:' "$log_path" | awk '{print $2}')"
    echo "    PASS: RVA23+RVV (VLEN=$((expected_vlenb * 8))) Linux 6.12 userspace verified ($(format_timing "$cycles" "$t0" "$t1"))"
}

run_rva23v_case 16 "$WORKDIR/rva23v_128.log"
run_rva23v_case 32 "$WORKDIR/rva23v_256.log" --vlen 256

# Shared verifier for RVA23U64 / RVA23S64 OpenSBI (DTS-advertised extensions),
# exact /proc/cpuinfo (Sv57 + ISA tokens), BusyBox shell marker, optional RVV
# userspace test, and simulator exit status. Note: OpenSBI prints what the DTS
# advertises; effective simulator `Svade` behavior for `--isa rva23s64` is
# independently verified by `run_svade_probe` below.
verify_rva23_preset_log() {
    local preset="$1"
    local log_path="$2"
    local expect_rvv="$3"
    python3 -E - "$preset" "$log_path" "$expect_rvv" <<'PY'
import pathlib, re, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

preset, log_path, expect_rvv = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
lines = [line.rstrip("\r") for line in pathlib.Path(log_path).read_text(errors="replace").splitlines()]

RVA23U64_EXTS = {
    "zicbom", "zicboz", "zicntr", "zicond", "zicsr", "zifencei",
    "zihintntl", "zihintpause", "zimop", "zawrs", "zfa", "zfhmin",
    "zca", "zcb", "zcd", "zcmop", "zba", "zbb", "zbs",
    "zvbb", "zve32f", "zve32x", "zve64d", "zve64f", "zve64x", "zvfhmin", "zvkb",
    "sstc", "svpbmt",
}
RVA23S64_EXTS = RVA23U64_EXTS | {
    "zihpm", "smstateen", "sscofpmf", "svinval", "svnapot",
}

if preset == "rva23u64":
    expected_base = "rv64imafdcv"
    expected_exts = RVA23U64_EXTS
    require("Boot HART Base ISA          : rv64imafdcv" in lines, "OpenSBI Boot HART Base ISA mismatch for rva23u64")
    require(
        "Boot HART ISA Extensions    : sstc,zicntr,zicboz,zicbom,svpbmt,smnpm,v,f,d" in lines,
        "OpenSBI Boot HART ISA Extensions mismatch for rva23u64",
    )
    require("Boot HART PMP Count         : 0" in lines, "OpenSBI Boot HART PMP Count mismatch for rva23u64")
elif preset == "rva23s64":
    expected_base = "rv64imafdcvh"
    expected_exts = RVA23S64_EXTS
    require("Boot HART Base ISA          : rv64imafdcvh" in lines, "OpenSBI Boot HART Base ISA mismatch for rva23s64")
    require(
        "Boot HART ISA Extensions    : smstateen,sscofpmf,sstc,zicntr,zihpm,zicboz,zicbom,svpbmt,svade,smnpm,ssstateen,v,f,d"
        in lines,
        "OpenSBI Boot HART ISA Extensions mismatch for rva23s64 (DTS must advertise default Svade, no Svadu)",
    )
    require("Boot HART PMP Count         : 16" in lines, "OpenSBI Boot HART PMP Count mismatch for rva23s64")
    require("Boot HART MHPM Info         : 29 (0xfffffff8)" in lines, "OpenSBI Boot HART MHPM Info mismatch for rva23s64")
    require(
        any("riscv-pmu-sbi: 16 firmware and 31 hardware counters" in l for l in lines),
        "missing Sscofpmf/Zihpm 31 hardware counters message",
    )
else:
    raise SystemExit(f"ERROR: unknown preset {preset}")

isa_lines = [l for l in lines if re.match(r"^isa\s*:", l)]
require(bool(isa_lines), f"missing /proc/cpuinfo isa line for {preset}")
isa_val = isa_lines[0].split(":", 1)[1].strip()
tokens = isa_val.split("_")
require(tokens[0] == expected_base, f"expected base ISA {expected_base}, got {tokens[0]} in {isa_val}")
exts = tokens[1:]
require(len(exts) == len(set(exts)), f"duplicate extensions in /proc/cpuinfo isa: {isa_val}")
missing = sorted(expected_exts - set(exts))
extra = sorted(set(exts) - expected_exts)
require(
    not missing and not extra,
    f"/proc/cpuinfo isa mismatch for {preset}: missing={missing}, extra={extra}, full={isa_val}",
)

mmu_lines = [l for l in lines if re.match(r"^mmu\s*:", l)]
require(
    bool(mmu_lines) and mmu_lines[0].split(":", 1)[1].strip() == "sv57",
    f"expected mmu : sv57 for {preset}, got {mmu_lines}",
)

require(f"=== RUSCV-{preset.upper()}-READY ===" in lines, f"missing ready banner for {preset}")
require(f"BUSYBOX-SHELL-OK:{preset}" in lines, f"missing BusyBox shell marker for {preset}")

if expect_rvv:
    require("VLENB=16" in lines, f"missing VLENB=16 for {preset}")
    require("COMPUTE=PASS INT=138 FP=42300000" in lines, f"missing COMPUTE=PASS for {preset}")
    ctx_lines = [l for l in lines if l.startswith("CTX_SWITCH=PASS:")]
    require(bool(ctx_lines) and int(ctx_lines[0].split(":", 1)[1]) >= 4, f"invalid CTX_SWITCH line: {ctx_lines}")
    require("SIG_RVV=PASS" in lines, f"missing SIG_RVV=PASS for {preset}")
    require("RVV-USER-RC:0" in lines, f"rvv_user_test failed for {preset}")

require(any(l == "Status:     SUCCESS" for l in lines), f"{preset} did not exit with Status: SUCCESS")
PY
}

# Build and run a bare-metal Sv39 probe that directly checks effective simulator
# `Svade` semantics (distinct from OpenSBI's DTS-derived ISA extension line):
#   - menvcfg.ADUE resets to 0 and stays 0 when written (no Svadu)
#   - S-mode load to a leaf PTE with A=0 raises load page fault (mcause=13) and leaves A=0
#   - S-mode store to a leaf PTE with D=0 raises store page fault (mcause=15),
#     leaves memory unchanged, and leaves D=0
build_svade_probe() {
    local out_path="$1"
    python3 -E - "$out_path" <<'PY'
import pathlib, struct, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

def addi(rd, rs1, imm):
    return ((imm & 0xFFF) << 20) | (rs1 << 15) | (0 << 12) | (rd << 7) | 0x13

def slli(rd, rs1, shamt):
    return ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13

def and_(rd, rs1, rs2):
    return (0 << 25) | (rs2 << 20) | (rs1 << 15) | (7 << 12) | (rd << 7) | 0x33

def ld(rd, rs1, imm):
    return ((imm & 0xFFF) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03

def sd(rs2, rs1, imm):
    return (((imm >> 5) & 0x7F) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((imm & 0x1F) << 7) | 0x23

def sw(rs2, rs1, imm):
    return (((imm >> 5) & 0x7F) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((imm & 0x1F) << 7) | 0x23

def csrrs(rd, csr, rs1):
    return ((csr & 0xFFF) << 20) | (rs1 << 15) | (2 << 12) | (rd << 7) | 0x73

def csrrw(rd, csr, rs1):
    return ((csr & 0xFFF) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73

def csrr(rd, csr):
    return csrrs(rd, csr, 0)

def csrw(csr, rs1):
    return csrrw(0, csr, rs1)

def branch(funct3, rs1, rs2, off):
    require(off % 2 == 0 and -4096 <= off < 4096, f"branch offset out of range: {off}")
    imm = off & 0x1FFF
    return (
        (((imm >> 12) & 1) << 31)
        | (((imm >> 5) & 0x3F) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (((imm >> 1) & 0xF) << 8)
        | (((imm >> 11) & 1) << 7)
        | 0x63
    )

def beq(rs1, rs2, off):
    return branch(0, rs1, rs2, off)

def bne(rs1, rs2, off):
    return branch(1, rs1, rs2, off)

def mret():
    return 0x30200073

def sfence_vma():
    return 0x12000073

def emit_li64(code, rd, val):
    val &= (1 << 64) - 1
    if val == 0:
        code.append(addi(rd, 0, 0))
        return
    chunks = []
    tmp = val
    while tmp:
        chunks.append(tmp & 0x7FF)
        tmp >>= 11
    code.append(addi(rd, 0, chunks[-1]))
    for c in reversed(chunks[:-1]):
        code.append(slli(rd, rd, 11))
        if c:
            code.append(addi(rd, rd, c))

BASE = 0x8000_0000
SYSCON = 0x0010_0000
ROOT = BASE + 0x3000
DATA_OFF = 0x4000
DATA = BASE + DATA_OFF
TRAP = BASE + 0x200
SMODE = BASE + 0x300

MTVEC = 0x305
MSTATUS = 0x300
MENVCFG = 0x30A
MEPC = 0x341
MCAUSE = 0x342
PMPCFG0 = 0x3A0
PMPADDR0 = 0x3B0
SATP = 0x180

ADUE = 1 << 61
PTE_V, PTE_R, PTE_W, PTE_X, PTE_A, PTE_D = 1, 2, 4, 8, 64, 128

code = []
fail_sites = []

def emit_fail_if_ne(rs1, rs2):
    fail_sites.append(len(code))
    code.append(0)

# M-mode setup: trap handler, full-access PMP entry, ADUE read-only 0 check.
emit_li64(code, 5, TRAP)
code.append(csrw(MTVEC, 5))
emit_li64(code, 5, (1 << 64) - 1)
code.append(csrw(PMPADDR0, 5))
code.append(addi(5, 0, 0x1F))
code.append(csrw(PMPCFG0, 5))
emit_li64(code, 5, ADUE)
code.append(csrr(6, MENVCFG))
emit_fail_if_ne(6, 0)
code.append(csrw(MENVCFG, 5))
code.append(csrr(6, MENVCFG))
emit_fail_if_ne(6, 0)

# Build Sv39 1 GiB leaf PTEs:
#   slot 0 (0x0000_0000): identity R|W|A|D for SiFive Test Finisher (0x0010_0000)
#   slot 1 (0x4000_0000): PA=BASE, R|W|A   (D=0)
#   slot 2 (0x8000_0000): PA=BASE, R|W|X|A|D (identity code/PT/data)
#   slot 3 (0xc000_0000): PA=BASE, R|W     (A=0, D=0)
emit_li64(code, 10, ROOT)
for slot, pa, perm in [
    (0, 0x0000_0000, PTE_R | PTE_W | PTE_A | PTE_D),
    (1, BASE, PTE_R | PTE_W | PTE_A),
    (2, BASE, PTE_R | PTE_W | PTE_X | PTE_A | PTE_D),
    (3, BASE, PTE_R | PTE_W),
]:
    emit_li64(code, 5, ((pa >> 12) << 10) | perm | PTE_V)
    code.append(sd(5, 10, slot * 8))

emit_li64(code, 5, (8 << 60) | (ROOT >> 12))
code.append(csrw(SATP, 5))
code.append(sfence_vma())
emit_li64(code, 5, 1 << 11)  # MPP = S
code.append(csrw(MSTATUS, 5))
emit_li64(code, 5, SMODE)
code.extend([csrw(MEPC, 5), mret()])
require(len(code) * 4 <= 0x200, f"M-mode setup overflowed 0x200 bytes ({len(code) * 4})")

# Reserve trap handler slot at 0x200..0x300; populate once fault and FAIL PCs are known.
trap_idx = 0x200 // 4
code.extend([0] * (0x300 // 4 - len(code)))

# S-mode probe at 0x300.
emit_li64(code, 11, 0xC000_0000 + DATA_OFF)  # A=0, D=0 alias
emit_li64(code, 12, 0x4000_0000 + DATA_OFF)  # A=1, D=0 alias
emit_li64(code, 13, DATA)                    # A=1, D=1 identity
code.extend([
    addi(7, 0, 37),
    sd(7, 13, 0),
    addi(8, 0, 0),
])
load_fault_idx = len(code)
code.extend([
    ld(6, 11, 0),       # Must trap: mcause = 13 (load page fault) under Svade
    addi(9, 0, 13),
])
emit_fail_if_ne(8, 9)
code.extend([
    addi(8, 0, 0),
    ld(6, 12, 0),       # Warm TLB entry with A=1, D=0
    ld(6, 12, 0),
])
emit_fail_if_ne(6, 7)
code.extend([
    addi(7, 0, 59),
])
store_fault_idx = len(code)
code.extend([
    sd(7, 12, 0),       # Must trap: mcause = 15 (store page fault) under Svade
    addi(9, 0, 15),
])
emit_fail_if_ne(8, 9)
code.extend([
    ld(6, 13, 0),       # Memory must remain 37 (store did not commit)
    addi(9, 0, 37),
])
emit_fail_if_ne(6, 9)
for slot, flag in [(1, PTE_D), (3, PTE_A)]:
    code.extend([
        ld(6, 10, slot * 8),
        addi(9, 0, flag),
        and_(6, 6, 9),
    ])
    emit_fail_if_ne(6, 0)

# PASS: write SYSCON_FINISHER_PASS (0x5555) to 0x0010_0000.
emit_li64(code, 14, SYSCON)
emit_li64(code, 15, 0x5555)
code.append(sw(15, 14, 0))
code.append(0x0000006F)  # j .

# FAIL: write (1 << 16) | 0x3333 (exit code 1) to 0x0010_0000.
fail_idx = len(code)
emit_li64(code, 14, SYSCON)
emit_li64(code, 15, (1 << 16) | 0x3333)
code.append(sw(15, 14, 0))
code.append(0x0000006F)  # j .

# Populate trap handler at 0x200: only accept the two expected faulting PCs
# with their exact matching mcause values; route any other trap straight to FAIL.
trap = [csrr(8, MCAUSE), csrr(5, MEPC)]

def trap_fail_if_ne(rs1, rs2):
    trap.append(bne(rs1, rs2, (fail_idx - (trap_idx + len(trap))) * 4))

emit_li64(trap, 16, BASE + load_fault_idx * 4)
load_skip_pos = len(trap)
trap.append(0)
trap.append(addi(17, 0, 13))
load_ok_pos = len(trap)
trap.append(0)

check_store_pos = len(trap)
emit_li64(trap, 16, BASE + store_fault_idx * 4)
trap_fail_if_ne(5, 16)
trap.append(addi(17, 0, 15))
trap_fail_if_ne(8, 17)

accept_pos = len(trap)
trap.extend([
    addi(5, 5, 4),
    csrw(MEPC, 5),
    mret(),
])
trap[load_skip_pos] = bne(5, 16, (check_store_pos - load_skip_pos) * 4)
trap[load_ok_pos] = beq(8, 17, (accept_pos - load_ok_pos) * 4)
require(len(trap) * 4 <= 0x100, f"Trap handler overflowed 0x100 bytes ({len(trap) * 4})")
code[trap_idx : trap_idx + len(trap)] = trap

# Patch all fail branches. We used (6, 0) or (8, 9) or (6, 7) or (6, 9).
fail_pairs = [(6, 0), (6, 0), (8, 9), (6, 7), (8, 9), (6, 9), (6, 0), (6, 0)]
require(len(fail_sites) == len(fail_pairs), "fail_sites/fail_pairs mismatch")
for idx, (rs1, rs2) in zip(fail_sites, fail_pairs):
    code[idx] = bne(rs1, rs2, (fail_idx - idx) * 4)

pathlib.Path(sys.argv[1]).write_bytes(b"".join(struct.pack("<I", insn) for insn in code))
PY
}

run_svade_probe() {
    local label="$1"
    local expect_pass="$2"
    local log_path="$3"
    shift 3
    set +e
    "$SIM_BIN" run \
        --raw "$WORKDIR/svade_probe.bin" --ram-size 128M \
        "$@" --max-cycles 20000 < /dev/null > "$log_path" 2>&1
    local rc=$?
    set -e
    python3 -E - "$label" "$expect_pass" "$rc" "$log_path" <<'PY'
import pathlib, sys

label, expect_pass, rc, log_path = sys.argv[1], sys.argv[2] == "1", int(sys.argv[3]), sys.argv[4]
lines = [line.rstrip("\r") for line in pathlib.Path(log_path).read_text(errors="replace").splitlines()]

if expect_pass:
    if rc != 0 or "Status:     SUCCESS" not in lines:
        raise SystemExit(f"ERROR: Svade probe ({label}) failed (rc={rc}):\n" + "\n".join(lines[-20:]))
else:
    if rc == 0 or "Exit Code:  1" not in lines:
        raise SystemExit(
            f"ERROR: Svade negative control ({label}) did not fail with Exit Code: 1 (rc={rc}):\n"
            + "\n".join(lines[-20:])
        )
PY
}

# ---------------------------------------------------------------------------
# 6. RVA23U64 preset (`--isa rva23u64`) Linux 6.12 LTS + Sv57 + RVV userspace
# ---------------------------------------------------------------------------
echo "==> [6/8] RVA23U64 preset (--isa rva23u64) Linux 6.12 LTS + Sv57 + RVV userspace"
cat > "$WORKDIR/init_rva23u64.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RVA23U64-READY ==="
cat /proc/cpuinfo
/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23u64'
/bin/rvv_user_test
echo "RVV-USER-RC:$?"
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rva23u64.sh" "$WORKDIR/initramfs_rva23u64.cpio.gz" "$WORKDIR/rvv_user_test"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23u64.dts" "$WORKDIR/rva23u64.dtb" "$INITRD_START" "$WORKDIR/initramfs_rva23u64.cpio.gz"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --isa rva23u64 --ram-size 128M \
    --dtb "$WORKDIR/rva23u64.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_rva23u64.cpio.gz" --initrd-addr "$INITRD_START" \
    --console --max-cycles 2000000000 < /dev/null > "$WORKDIR/rva23u64.log"
T1="$(now_ns)"
verify_rva23_preset_log rva23u64 "$WORKDIR/rva23u64.log" 1
RVA23U64_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/rva23u64.log" | awk '{print $2}')"
echo "    PASS: RVA23U64 Linux 6.12 + Sv57 + /proc/cpuinfo + RVV userspace verified ($(format_timing "$RVA23U64_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 7. RVA23S64 preset (`--isa rva23s64`, Svade default) Linux 6.12 LTS + Sv57 + RVV
# ---------------------------------------------------------------------------
echo "==> [7/8] RVA23S64 preset (--isa rva23s64, Svade active) Linux 6.12 LTS + Sv57 + RVV userspace"
RVA23S64_NATIVE_ARGS=(--isa rva23s64)
build_svade_probe "$WORKDIR/svade_probe.bin"
run_svade_probe "rva23s64 native default" 1 "$WORKDIR/svade_probe_native.log" "${RVA23S64_NATIVE_ARGS[@]}"
run_svade_probe "rva23s64 native --svade=false" 0 "$WORKDIR/svade_probe_neg.log" "${RVA23S64_NATIVE_ARGS[@]}" --svade=false
echo "    PASS: Svade behavioral probe passed (default active) and rejected --svade=false negative control"

cat > "$WORKDIR/init_rva23s64.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RVA23S64-READY ==="
cat /proc/cpuinfo
/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23s64'
/bin/rvv_user_test
echo "RVV-USER-RC:$?"
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rva23s64.sh" "$WORKDIR/initramfs_rva23s64.cpio.gz" "$WORKDIR/rvv_user_test"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23s64.dts" "$WORKDIR/rva23s64.dtb" "$INITRD_START" "$WORKDIR/initramfs_rva23s64.cpio.gz"

# Run with preset defaults (Svade active; neither --svadu=true nor --svade=false).
T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" "${RVA23S64_NATIVE_ARGS[@]}" --ram-size 128M \
    --dtb "$WORKDIR/rva23s64.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_rva23s64.cpio.gz" --initrd-addr "$INITRD_START" \
    --console --max-cycles 2000000000 < /dev/null > "$WORKDIR/rva23s64.log"
T1="$(now_ns)"
verify_rva23_preset_log rva23s64 "$WORKDIR/rva23s64.log" 1
RVA23S64_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/rva23s64.log" | awk '{print $2}')"
echo "    PASS: RVA23S64 Linux 6.12 + Sv57 + Svade + /proc/cpuinfo + RVV userspace verified ($(format_timing "$RVA23S64_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 8. RVA23S64 preset (`--isa rva23s64 --transport tlm --dmi`) Linux 6.12 LTS + Sv57
# ---------------------------------------------------------------------------
echo "==> [8/8] RVA23S64 preset (--isa rva23s64 --transport tlm --dmi) Linux 6.12 LTS + Sv57"
RVA23S64_TLM_ARGS=(--isa rva23s64 --transport tlm --dmi)
run_svade_probe "rva23s64 tlm+dmi default" 1 "$WORKDIR/svade_probe_tlm.log" "${RVA23S64_TLM_ARGS[@]}"
echo "    PASS: Svade behavioral probe passed on --transport tlm --dmi"

cat > "$WORKDIR/init_rva23s64_tlm.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-RVA23S64-READY ==="
cat /proc/cpuinfo
/bin/sh -c 'echo BUSYBOX-SHELL-OK:rva23s64'
poweroff -f
EOF
build_initramfs "$WORKDIR/init_rva23s64_tlm.sh" "$WORKDIR/initramfs_rva23s64_tlm.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-rva23s64.dts" "$WORKDIR/rva23s64_tlm.dtb" "$INITRD_START" "$WORKDIR/initramfs_rva23s64_tlm.cpio.gz"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" "${RVA23S64_TLM_ARGS[@]}" --ram-size 128M \
    --dtb "$WORKDIR/rva23s64_tlm.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_rva23s64_tlm.cpio.gz" --initrd-addr "$INITRD_START" \
    --console --max-cycles 2000000000 < /dev/null > "$WORKDIR/rva23s64_tlm.log"
T1="$(now_ns)"
verify_rva23_preset_log rva23s64 "$WORKDIR/rva23s64_tlm.log" 0
RVA23S64_TLM_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/rva23s64_tlm.log" | awk '{print $2}')"
echo "    PASS: RVA23S64 TLM+DMI Linux 6.12 + Sv57 + Svade + /proc/cpuinfo verified ($(format_timing "$RVA23S64_TLM_CYCLES" "$T0" "$T1"))"

echo "Linux OS boot verification: ALL CHECKS PASSED"
