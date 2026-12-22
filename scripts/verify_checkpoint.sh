#!/usr/bin/env bash
# Milestone 9-B real-OS checkpoint/restore verification (ADR-0007 §10 Real OS):
#   1. 4-hart Linux 6.12.120 on ruscv-virt (OpenSBI v1.9 fw_jump.bin + ext4/VirtIO)
#   2. 4-hart Linux 6.12.120 on ruscv-ref-soc (BootROM -> OpenSBI v1.9 fw_dynamic
#      + out-of-tree ruscv_ref_dma.ko DMA/IRQ workload)
#   3. Linux 6.12.120 KVM guest checkpointed while V = 1 is active
#   4. 4-hart Linux 6.12.120 on ruscv-virt in AIA aplic-imsic mode (APLIC MSI
#      delivery to IMSIC; device and IPI work after the checkpoint)
#   5. Linux 6.12.120 KVM guest on AIA hardware guest files checkpointed while
#      V = 1 is active (optional M10-C proof)
#
# For each case the harness runs the workload uninterrupted, checkpoints at a
# deterministic trigger (UART TX marker for Linux cases; virtual_time inside the
# V = 1 guest phase for KVM), restores into a fresh process, and compares
# ADR-0007 §8.1: UART TX after the checkpoint point (concatenation), exit code,
# final turn counts, and final virtual time. It records checkpoint size and the
# boot-to-shell wall time saved. Reuses only existing pinned artifacts/builders;
# no pin changes.
#
# Usage: scripts/verify_checkpoint.sh [--case all|virt|ref-soc|kvm|aia|kvm-aia]

set -euo pipefail

CASE_FILTER="all"
while (($# > 0)); do
    case "$1" in
        --case)
            CASE_FILTER="${2:?--case requires all|virt|ref-soc|kvm|aia|kvm-aia}"
            shift 2
            ;;
        -h|--help)
            sed -n '2,22p' "$0"
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done
case "$CASE_FILTER" in
    all|virt|ref-soc|kvm|aia|kvm-aia) ;;
    *) echo "error: --case must be all, virt, ref-soc, kvm, aia, or kvm-aia" >&2; exit 2 ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BOOT_CACHE="${RUSCV_LINUX_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot}"
KVM_CACHE="${RUSCV_LINUX_KVM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm}"
DOCKER_IMAGE="${RUSCV_REF_SOC_DOCKER_IMAGE:-ruscv-sim-kvm-builder:local}"
export TMPDIR="${TMPDIR:-$REPO_ROOT/target/tmp}"
OUT_DIR="${RUSCV_CHECKPOINT_OUT:-$REPO_ROOT/target/checkpoint/out}"
BUILD_DIR="$REPO_ROOT/target/checkpoint/build"
mkdir -p "$TMPDIR" "$BOOT_CACHE" "$KVM_CACHE" "$OUT_DIR" "$BUILD_DIR"

OPENSBI_URL="https://github.com/riscv-software-src/opensbi/releases/download/v1.9/opensbi-1.9-rv-bin.tar.xz"
OPENSBI_SHA="7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b"
BUSYBOX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/busybox-static-1.37.0-r15.apk"
BUSYBOX_SHA="c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224"
LINUX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/linux-lts-6.12.120-r0.apk"
LINUX_SHA="c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce"
LINUX_VER="6.12.120"
LINUX_SRC_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${LINUX_VER}.tar.xz"
LINUX_SRC_SHA="00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24"
ISA="rva23s64"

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
elif [ "$CASE_FILTER" = "all" ] || [ "$CASE_FILTER" = "virt" ] || [ "$CASE_FILTER" = "aia" ]; then
    echo "error: mkfs.ext4 is required for the ruscv-virt checkpoint case" >&2
    exit 1
fi

fetch_verified() {
    local url="$1" dst="$2" expected_sha="$3"
    if [ -f "$dst" ]; then
        local actual
        actual="$(sha256sum "$dst" | awk '{print $1}')"
        if [ "$actual" = "$expected_sha" ]; then
            return 0
        fi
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

need_virt=0; need_ref=0; need_kvm=0; need_aia=0; need_kvm_aia=0
case "$CASE_FILTER" in
    virt) need_virt=1 ;;
    ref-soc) need_ref=1 ;;
    kvm) need_kvm=1 ;;
    aia) need_aia=1 ;;
    kvm-aia) need_kvm_aia=1 ;;
    all) need_virt=1; need_ref=1; need_kvm=1; need_aia=1; need_kvm_aia=1 ;;
esac

OPENSBI_TAR="$BOOT_CACHE/opensbi-1.9-rv-bin.tar.xz"
BUSYBOX_APK="$BOOT_CACHE/busybox-static-1.37.0-r15.apk"
LINUX_APK="$BOOT_CACHE/linux-lts-6.12.120-r0.apk"
LINUX_SRC_TAR="$KVM_CACHE/src/linux-${LINUX_VER}.tar.xz"
mkdir -p "$KVM_CACHE/src"

fetch_verified "$OPENSBI_URL" "$OPENSBI_TAR" "$OPENSBI_SHA"
fetch_verified "$BUSYBOX_URL" "$BUSYBOX_APK" "$BUSYBOX_SHA"
fetch_verified "$LINUX_URL" "$LINUX_APK" "$LINUX_SHA"
if [ "$need_ref" -eq 1 ]; then
    fetch_verified "$LINUX_SRC_URL" "$LINUX_SRC_TAR" "$LINUX_SRC_SHA"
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

if [ "$need_kvm" -eq 1 ] || [ "$need_kvm_aia" -eq 1 ]; then
    KVM_IMAGE="$KVM_CACHE/out/Image"
    KVM_LKVM="$KVM_CACHE/out/lkvm"
    KVM_STAMP="$KVM_CACHE/out/build.stamp"
    if [ ! -f "$KVM_IMAGE" ] || [ ! -x "$KVM_LKVM" ] || [ ! -f "$KVM_STAMP" ]; then
        echo "==> KVM artifacts missing; running scripts/kvm/build_kvm_artifacts.sh"
        RUSCV_LINUX_KVM_CACHE="$KVM_CACHE" "$REPO_ROOT/scripts/kvm/build_kvm_artifacts.sh"
    fi
    "$REPO_ROOT/scripts/kvm/build_kvm_artifacts.sh" --print-source-stamp > "$BUILD_DIR/expected-kvm.stamp"
    python3 - "$KVM_STAMP" "$BUILD_DIR/expected-kvm.stamp" <<'PY'
import pathlib, sys

def parse(path):
    out = {}
    for raw in pathlib.Path(path).read_text(errors="replace").splitlines():
        line = raw.strip()
        if not line:
            continue
        if "=" not in line:
            raise SystemExit(f"ERROR: malformed stamp line: {raw!r}")
        k, v = line.split("=", 1)
        out[k.strip()] = v.strip()
    return out

actual = parse(sys.argv[1])
expected = parse(sys.argv[2])
required = {"linux_version", "linux_sha256", "kvmtool_sha", "config_sha256"}
if set(expected) != required:
    raise SystemExit("ERROR: unexpected expected KVM stamp keys")
for key in sorted(required):
    if actual.get(key) != expected[key]:
        raise SystemExit(
            f"ERROR: stale KVM stamp {key}: cached {actual.get(key)!r} != expected {expected[key]!r}"
        )
PY
fi

WORKDIR="$(mktemp -d "$TMPDIR/ruscv-checkpoint.XXXXXX")"
cleanup() {
    if [ "${RUSCV_CHECKPOINT_KEEP_WORK:-0}" = "1" ]; then
        echo "    kept work directory: $WORKDIR"
    else
        rm -rf "$WORKDIR"
    fi
}
trap cleanup EXIT

echo "==> Extracting pinned OpenSBI v1.9, BusyBox 1.37.0-r15, and Linux 6.12.120"
tar -xf "$OPENSBI_TAR" -C "$WORKDIR"
FW_JUMP="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"
FW_DYNAMIC="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_dynamic.bin"
mkdir -p "$WORKDIR/busybox_pkg" "$WORKDIR/linux_pkg"
tar -xzf "$BUSYBOX_APK" -C "$WORKDIR/busybox_pkg" 2>/dev/null || true
tar -xzf "$LINUX_APK" -C "$WORKDIR/linux_pkg" 2>/dev/null || true
BUSYBOX_BIN="$WORKDIR/busybox_pkg/bin/busybox.static"
gzip -dc "$WORKDIR/linux_pkg/boot/vmlinuz-lts" > "$WORKDIR/Image"
MODBASE="$(echo "$WORKDIR"/linux_pkg/lib/modules/*/kernel/drivers)"

compile_dtb() {
    local src_dts="$1" out_dtb="$2" initrd_start="${3:-}" initrd_file="${4:-}"
    local tmp_dts="$WORKDIR/$(basename "$out_dtb").dts"
    cp "$src_dts" "$tmp_dts"
    if [ -n "$initrd_start" ] && [ -n "$initrd_file" ]; then
        local size end_hex
        size="$(stat -c %s "$initrd_file")"
        end_hex="$(printf "0x%x" $((initrd_start + size)))"
        python3 - "$tmp_dts" "$initrd_start" "$end_hex" <<'PY'
import pathlib, sys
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

build_initramfs() {
    local init_script="$1" out_cpio="$2" mode="$3"
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod rmmod ls cat dd sync uname dmesg poweroff reboot \
        echo head mkdir sleep true grep awk wc sed tr cut cmp printf sha256sum; do
        ln -sf busybox "$root/bin/$app"
    done
    case "$mode" in
        virt)
            gzip -dc "$MODBASE/virtio/virtio_ring.ko.gz" > "$root/lib/modules/virtio_ring.ko"
            gzip -dc "$MODBASE/virtio/virtio.ko.gz" > "$root/lib/modules/virtio.ko"
            gzip -dc "$MODBASE/virtio/virtio_mmio.ko.gz" > "$root/lib/modules/virtio_mmio.ko"
            gzip -dc "$MODBASE/block/virtio_blk.ko.gz" > "$root/lib/modules/virtio_blk.ko"
            ;;
        ref-soc)
            cp "$REF_MMIO_HELPER" "$root/bin/ref_soc_mmio"
            chmod +x "$root/bin/ref_soc_mmio"
            cp "$REF_DMA_KO" "$root/lib/modules/ruscv_ref_dma.ko"
            ;;
        kvm-guest) ;;
    esac
    cp "$init_script" "$root/init"
    chmod +x "$root/init"
    (cd "$root" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$out_cpio"
}

# ---------------------------------------------------------------------------
# Reference SoC builders: BootROM, static ref_soc_mmio, ruscv_ref_dma.ko
# (same pinned kernel config/build recipe as scripts/verify_ref_soc.sh)
# ---------------------------------------------------------------------------
if [ "$need_ref" -eq 1 ]; then
    echo "==> Building ruscv-ref-soc BootROM, ref_soc_mmio, and ruscv_ref_dma.ko"
    ALPINE_CONFIG="$WORKDIR/linux_pkg/boot/config-6.12.120-0-lts"
    REF_KO_GZ="$(find "$WORKDIR/linux_pkg/lib/modules/6.12.120-0-lts" -name '*.ko.gz' | sort | awk 'NR==1{p=$0} END{if (p != "") print p}')"
    if [ -z "$REF_KO_GZ" ]; then
        echo "error: no reference .ko.gz found in Alpine linux-lts APK" >&2
        exit 1
    fi
    REF_VERMAGIC="$(python3 - "$REF_KO_GZ" <<'PY'
import gzip, re, sys
data = gzip.decompress(open(sys.argv[1], "rb").read())
m = re.search(rb"vermagic=([^\x00]+)", data)
if not m:
    raise SystemExit("error: no vermagic in reference module")
print("vermagic=" + m.group(1).decode("ascii", errors="replace"))
PY
)"
    echo "    reference $REF_VERMAGIC"
    run_cross() {
        local script="$1"
        if command -v riscv64-linux-gnu-gcc >/dev/null 2>&1 \
            && command -v bc >/dev/null 2>&1 \
            && command -v bison >/dev/null 2>&1 \
            && command -v flex >/dev/null 2>&1; then
            env \
                "REPO_ROOT=$REPO_ROOT" \
                "BUILD_DIR=$BUILD_DIR" \
                "WORKDIR=$WORKDIR" \
                "KVM_CACHE=$KVM_CACHE" \
                "LINUX_VER=$LINUX_VER" \
                "LINUX_SRC_TAR=$LINUX_SRC_TAR" \
                "LINUX_SRC_SHA=$LINUX_SRC_SHA" \
                "ALPINE_CONFIG=$ALPINE_CONFIG" \
                bash -euo pipefail -c "$script"
        else
            docker run --rm \
                -u "$(id -u):$(id -g)" \
                -v "$REPO_ROOT:$REPO_ROOT" \
                -v "$KVM_CACHE:$KVM_CACHE:ro" \
                -v "$WORKDIR:$WORKDIR" \
                -v "$BUILD_DIR:$BUILD_DIR" \
                -w "$REPO_ROOT" \
                -e "REPO_ROOT=$REPO_ROOT" \
                -e "BUILD_DIR=$BUILD_DIR" \
                -e "WORKDIR=$WORKDIR" \
                -e "KVM_CACHE=$KVM_CACHE" \
                -e "LINUX_VER=$LINUX_VER" \
                -e "LINUX_SRC_TAR=$LINUX_SRC_TAR" \
                -e "LINUX_SRC_SHA=$LINUX_SRC_SHA" \
                -e "ALPINE_CONFIG=$ALPINE_CONFIG" \
                -e "HOME=$BUILD_DIR" \
                "$DOCKER_IMAGE" \
                bash -euo pipefail -c "$script"
        fi
    }
    run_cross '
set -euo pipefail
mkdir -p "$BUILD_DIR/kobj" "$BUILD_DIR/kmod" "$BUILD_DIR/out"
riscv64-linux-gnu-gcc -march=rv64imac_zicsr_zifencei -mabi=lp64 \
    -nostdlib -ffreestanding -fno-pie -no-pie -mcmodel=medany -O2 -Wall -Wextra -Werror \
    -Wl,--build-id=none \
    -T "$REPO_ROOT/scripts/ref_soc/bootrom.ld" \
    "$REPO_ROOT/scripts/ref_soc/bootrom.S" \
    -o "$BUILD_DIR/out/bootrom.elf"
riscv64-linux-gnu-objcopy -O binary "$BUILD_DIR/out/bootrom.elf" "$BUILD_DIR/out/bootrom.bin"
riscv64-linux-gnu-gcc -static -O2 -Wall -Wextra -Werror \
    "$REPO_ROOT/scripts/ref_soc/ref_soc_mmio.c" \
    -o "$BUILD_DIR/out/ref_soc_mmio"
KVM_LINUX_SRC="$KVM_CACHE/build/linux-${LINUX_VER}"
KVM_LINUX_STAMP="$KVM_CACHE/build/linux-${LINUX_VER}.extract.sha256"
LOCAL_LINUX_SRC="$BUILD_DIR/linux-${LINUX_VER}"
LOCAL_LINUX_STAMP="$BUILD_DIR/linux-${LINUX_VER}.extract.sha256"
if [ -f "$KVM_LINUX_SRC/Makefile" ] \
    && [ -f "$KVM_LINUX_STAMP" ] \
    && [ "$(cat "$KVM_LINUX_STAMP")" = "$LINUX_SRC_SHA" ]; then
    LINUX_SRC="$KVM_LINUX_SRC"
elif [ -f "$LOCAL_LINUX_SRC/Makefile" ] \
    && [ -f "$LOCAL_LINUX_STAMP" ] \
    && [ "$(cat "$LOCAL_LINUX_STAMP")" = "$LINUX_SRC_SHA" ]; then
    LINUX_SRC="$LOCAL_LINUX_SRC"
else
    rm -f "$LOCAL_LINUX_STAMP"
    EXTRACT_TMP="$(mktemp -d "$BUILD_DIR/linux-extract.tmp.XXXXXX")"
    tar -xJf "$LINUX_SRC_TAR" -C "$EXTRACT_TMP"
    if [ ! -f "$EXTRACT_TMP/linux-${LINUX_VER}/Makefile" ]; then
        rm -rf "$EXTRACT_TMP"
        echo "error: extracted tarball missing linux-${LINUX_VER}/Makefile" >&2
        exit 1
    fi
    rm -rf "$LOCAL_LINUX_SRC"
    mv "$EXTRACT_TMP/linux-${LINUX_VER}" "$LOCAL_LINUX_SRC"
    rm -rf "$EXTRACT_TMP"
    printf "%s\n" "$LINUX_SRC_SHA" > "${LOCAL_LINUX_STAMP}.tmp.$$"
    mv -f "${LOCAL_LINUX_STAMP}.tmp.$$" "$LOCAL_LINUX_STAMP"
    LINUX_SRC="$LOCAL_LINUX_SRC"
fi
CFG_STAMP="$BUILD_DIR/kobj/.prepare.stamp"
CFG_SHA="$(sha256sum "$ALPINE_CONFIG" | awk "{print \$1}")"
WANT_STAMP="$(printf "linux_src_sha256=%s\nlinux_src=%s\nalpine_config_sha256=%s\n" "$LINUX_SRC_SHA" "$LINUX_SRC" "$CFG_SHA")"
if [ ! -f "$CFG_STAMP" ] || [ "$(cat "$CFG_STAMP")" != "$WANT_STAMP" ] || [ ! -f "$BUILD_DIR/kobj/Module.symvers" ]; then
    cp "$ALPINE_CONFIG" "$BUILD_DIR/kobj/.config"
    sed -i \
        -e "s/^CONFIG_MODULE_SIG_ALL=y/# CONFIG_MODULE_SIG_ALL is not set/" \
        -e "s/^CONFIG_MODULE_SIG_KEY=.*/CONFIG_MODULE_SIG_KEY=\"\"/" \
        "$BUILD_DIR/kobj/.config"
    make -C "$LINUX_SRC" O="$BUILD_DIR/kobj" ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- \
        KERNELRELEASE="6.12.120-0-lts" olddefconfig >/dev/null
    make -C "$LINUX_SRC" O="$BUILD_DIR/kobj" ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- \
        KERNELRELEASE="6.12.120-0-lts" -j"$(nproc)" modules_prepare >/dev/null
    : > "$BUILD_DIR/kobj/Module.symvers"
    printf "%s\n" "$WANT_STAMP" > "$CFG_STAMP"
fi
cp -f "$REPO_ROOT/scripts/ref_soc/kmod/ruscv_ref_dma.c" "$BUILD_DIR/kmod/"
cp -f "$REPO_ROOT/scripts/ref_soc/kmod/Makefile" "$BUILD_DIR/kmod/"
rm -f "$BUILD_DIR/kmod/ruscv_ref_dma.ko"
make -C "$BUILD_DIR/kmod" \
    KDIR="$BUILD_DIR/kobj" \
    ARCH=riscv \
    CROSS_COMPILE=riscv64-linux-gnu- \
    KERNELRELEASE="6.12.120-0-lts" \
    KBUILD_MODPOST_WARN=1
cp -f "$BUILD_DIR/kmod/ruscv_ref_dma.ko" "$BUILD_DIR/out/ruscv_ref_dma.ko"
'
    BOOTROM_BIN="$BUILD_DIR/out/bootrom.bin"
    REF_MMIO_HELPER="$BUILD_DIR/out/ref_soc_mmio"
    REF_DMA_KO="$BUILD_DIR/out/ruscv_ref_dma.ko"
    BOOTROM_SIZE="$(stat -c %s "$BOOTROM_BIN")"
    if [ "$BOOTROM_SIZE" -gt 65536 ]; then
        echo "error: bootrom.bin ($BOOTROM_SIZE bytes) exceeds 64 KiB" >&2
        exit 1
    fi
    BUILT_VERMAGIC="$(python3 - "$REF_DMA_KO" <<'PY'
import re, sys
data = open(sys.argv[1], "rb").read()
m = re.search(rb"vermagic=([^\x00]+)", data)
if not m:
    raise SystemExit("error: no vermagic in built module")
print("vermagic=" + m.group(1).decode("ascii", errors="replace"))
PY
)"
    if [ "$BUILT_VERMAGIC" != "$REF_VERMAGIC" ]; then
        echo "error: vermagic mismatch (built='$BUILT_VERMAGIC' != reference='$REF_VERMAGIC')" >&2
        exit 1
    fi
fi

# ---------------------------------------------------------------------------
# Case 1: 4-hart Linux 6.12 on ruscv-virt
# ---------------------------------------------------------------------------
if [ "$need_virt" -eq 1 ]; then
    echo "==> Preparing 4-hart Linux 6.12 ruscv-virt checkpoint case"
    cat > "$WORKDIR/init_virt.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
fail() { echo "CHECKPOINT_FAIL: $1"; poweroff -f; exit 1; }
echo "===CHECKPOINT-9B-READY==="
echo "===V_WORKLOAD_BEGIN==="
echo "KERNEL=$(uname -r)"
echo "CPU_COUNT=$(grep -c '^processor' /proc/cpuinfo)"
cat /proc/cpuinfo
echo "===CPUINFO_END==="
insmod /lib/modules/virtio_ring.ko || fail "insmod virtio_ring"
insmod /lib/modules/virtio.ko || fail "insmod virtio"
insmod /lib/modules/virtio_mmio.ko || fail "insmod virtio_mmio"
insmod /lib/modules/virtio_blk.ko || fail "insmod virtio_blk"
mount -t ext4 /dev/vda /mnt || fail "mount ext4"
i=0
: > /tmp/payload
while [ "$i" -lt 128 ]; do
    printf "RUSCV-CKPT-%03d-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n" "$i" >> /tmp/payload
    i=$((i + 1))
done
dd if=/tmp/payload of=/mnt/ckpt.bin bs=4096 conv=fsync 2>&1 || fail "dd write"
sync || fail "sync"
dd if=/mnt/ckpt.bin of=/tmp/ckpt_rb.bin bs=4096 2>&1 || fail "dd read"
cmp /tmp/payload /tmp/ckpt_rb.bin || fail "cmp payload"
echo "PAYLOAD_SHA256=$(sha256sum /tmp/ckpt_rb.bin | awk '{print $1}')"
awk 'BEGIN{s=0; for(i=1;i<=20000;i++) s=(s+i*7)%1000003; printf "ARITH=%d\n", s}'
umount /mnt || fail "umount"
cat /proc/interrupts
echo "===V_WORKLOAD_DONE==="
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_virt.sh" "$WORKDIR/initramfs_virt.cpio.gz" virt
    compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu.dts" "$WORKDIR/virt_4cpu.dtb" \
        0x85000000 "$WORKDIR/initramfs_virt.cpio.gz"
    dd if=/dev/zero of="$WORKDIR/base_ext4.img" bs=1M count=8 2>/dev/null
    "$MKFS_EXT4" -q -F "$WORKDIR/base_ext4.img"
    python3 "$REPO_ROOT/scripts/checkpoint/verify_case.py" \
        --name "virt-4hart-linux612" \
        --sim "$SIM_BIN" \
        --out-dir "$OUT_DIR/virt-4hart" \
        --syscon-filter "sifive-test-syscon" \
        --trigger uart \
        --trigger-value '===CHECKPOINT-9B-READY===' \
        --max-cycles 6000000000 \
        --disk-template "$WORKDIR/base_ext4.img" \
        -- \
        --raw "$FW_JUMP" --cpus 4 --smp-slice 64 --isa "$ISA" --ram-size 128M \
        --dtb "$WORKDIR/virt_4cpu.dtb" --dtb-addr 0x87000000 \
        --kernel "$WORKDIR/Image" \
        --initrd "$WORKDIR/initramfs_virt.cpio.gz" --initrd-addr 0x85000000 \
        --disk '{disk}'
fi

# ---------------------------------------------------------------------------
# Case 4: 4-hart Linux 6.12 on ruscv-virt with AIA aplic-imsic
# ---------------------------------------------------------------------------
if [ "$need_aia" -eq 1 ]; then
    echo "==> Preparing 4-hart Linux 6.12 AIA aplic-imsic checkpoint case"
    cat > "$WORKDIR/init_aia.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
fail() { echo "CHECKPOINT_FAIL: $1"; poweroff -f; exit 1; }
echo "===CHECKPOINT-10C-AIA-READY==="
echo "===AIA_WORKLOAD_BEGIN==="
echo "KERNEL=$(uname -r)"
echo "CPU_COUNT=$(grep -c '^processor' /proc/cpuinfo)"
cat /proc/cpuinfo
echo "===CPUINFO_END==="
insmod /lib/modules/virtio_ring.ko || fail "insmod virtio_ring"
insmod /lib/modules/virtio.ko || fail "insmod virtio"
insmod /lib/modules/virtio_mmio.ko || fail "insmod virtio_mmio"
insmod /lib/modules/virtio_blk.ko || fail "insmod virtio_blk"
mount -t ext4 /dev/vda /mnt || fail "mount ext4"
i=0
: > /tmp/payload
while [ "$i" -lt 128 ]; do
    printf "RUSCV-AIA-CKPT-%03d-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n" "$i" >> /tmp/payload
    i=$((i + 1))
done
dd if=/tmp/payload of=/mnt/ckpt.bin bs=4096 conv=fsync 2>&1 || fail "dd write"
sync || fail "sync"
dd if=/mnt/ckpt.bin of=/tmp/ckpt_rb.bin bs=4096 2>&1 || fail "dd read"
cmp /tmp/payload /tmp/ckpt_rb.bin || fail "cmp payload"
echo "PAYLOAD_SHA256=$(sha256sum /tmp/ckpt_rb.bin | awk '{print $1}')"
echo "===WORKERS-BEGIN==="
for w in 1 2 3 4; do
    awk -v w="$w" 'BEGIN{s=0; for(i=1;i<=4000;i++) s=(s+i*7+w)%1000003; printf "AIA_WORKER_%d=%d\n", w, s}' > "/tmp/w${w}.out" &
done
wait
echo "===WORKERS-DONE==="
cat /tmp/w1.out /tmp/w2.out /tmp/w3.out /tmp/w4.out
awk 'BEGIN{s=0; for(i=1;i<=20000;i++) s=(s+i*7)%1000003; printf "ARITH=%d\n", s}'
umount /mnt || fail "umount"
cat /proc/interrupts
echo "===AIA_WORKLOAD_DONE==="
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_aia.sh" "$WORKDIR/initramfs_aia.cpio.gz" virt
    compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts" "$WORKDIR/aia_4cpu.dtb" \
        0x85000000 "$WORKDIR/initramfs_aia.cpio.gz"
    dd if=/dev/zero of="$WORKDIR/base_ext4_aia.img" bs=1M count=8 2>/dev/null
    "$MKFS_EXT4" -q -F "$WORKDIR/base_ext4_aia.img"
    python3 "$REPO_ROOT/scripts/checkpoint/verify_case.py" \
        --name "aia-4hart-linux612" \
        --sim "$SIM_BIN" \
        --out-dir "$OUT_DIR/aia-4hart" \
        --syscon-filter "sifive-test-syscon" \
        --trace-filter all \
        --trigger uart \
        --trigger-value '===CHECKPOINT-10C-AIA-READY===' \
        --max-cycles 6000000000 \
        --disk-template "$WORKDIR/base_ext4_aia.img" \
        --require-aia --aia-guests 0 \
        --require-aia-restore-work \
        -- \
        --raw "$FW_JUMP" --cpus 4 --smp-slice 64 --isa "$ISA" --ram-size 128M \
        --aia aplic-imsic \
        --dtb "$WORKDIR/aia_4cpu.dtb" --dtb-addr 0x87000000 \
        --kernel "$WORKDIR/Image" \
        --initrd "$WORKDIR/initramfs_aia.cpio.gz" --initrd-addr 0x85000000 \
        --disk '{disk}'
fi

# ---------------------------------------------------------------------------
# Case 2: 4-hart Linux 6.12 on ruscv-ref-soc
# ---------------------------------------------------------------------------
if [ "$need_ref" -eq 1 ]; then
    echo "==> Preparing 4-hart Linux 6.12 ruscv-ref-soc checkpoint case"
    cat > "$WORKDIR/init_ref_soc.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
fail() { echo "CHECKPOINT_FAIL: $1"; poweroff -f; exit 1; }
echo "===CHECKPOINT-9B-READY==="
echo "===R_WORKLOAD_BEGIN==="
echo "KERNEL=$(uname -r)"
echo "CPU_COUNT=$(grep -c '^processor' /proc/cpuinfo)"
cat /proc/cpuinfo
echo "===CPUINFO_END==="
echo "RESET_CAUSE=$(ref_soc_mmio r32 0x0010000c)"
insmod /lib/modules/ruscv_ref_dma.ko || fail "insmod ruscv_ref_dma"
dmesg | grep ruscv_ref_dma || fail "no ruscv_ref_dma dmesg lines"
cat /proc/interrupts
awk 'BEGIN{s=0; for(i=1;i<=20000;i++) s=(s+i*7)%1000003; printf "ARITH=%d\n", s}'
echo "===R_WORKLOAD_DONE==="
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_ref_soc.sh" "$WORKDIR/initramfs_ref_soc.cpio.gz" ref-soc
    compile_dtb "$REPO_ROOT/docs/platforms/ruscv-ref-soc-4cpu.dts" "$WORKDIR/ref_soc_4cpu.dtb" \
        0x85000000 "$WORKDIR/initramfs_ref_soc.cpio.gz"
    python3 "$REPO_ROOT/scripts/ref_soc/pack_bootflash.py" \
        --opensbi "$FW_DYNAMIC" \
        --dtb "$WORKDIR/ref_soc_4cpu.dtb" \
        --kernel "$WORKDIR/Image" \
        --initrd "$WORKDIR/initramfs_ref_soc.cpio.gz" \
        --output "$WORKDIR/bootflash_ref_soc.bin"
    python3 "$REPO_ROOT/scripts/checkpoint/verify_case.py" \
        --name "ref-soc-4hart-linux612" \
        --sim "$SIM_BIN" \
        --out-dir "$OUT_DIR/ref-soc-4hart" \
        --syscon-filter "crg-syscon" \
        --trigger uart \
        --trigger-value '===CHECKPOINT-9B-READY===' \
        --max-cycles 6000000000 \
        -- \
        --board ruscv-ref-soc \
        --bootrom "$BOOTROM_BIN" \
        --boot-flash "$WORKDIR/bootflash_ref_soc.bin" \
        --boot-straps 0x4 \
        --cpus 4 --smp-slice 64 --isa "$ISA" --ram-size 128M
fi

# ---------------------------------------------------------------------------
# Case 3: KVM guest checkpointed while V = 1 is active
# ---------------------------------------------------------------------------
if [ "$need_kvm" -eq 1 ]; then
    echo "==> Preparing KVM guest V=1 checkpoint case"
    cat > "$WORKDIR/init_kvm_guest.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "===KVM_GUEST_READY==="
echo "KERNEL=$(uname -r)"
cat /proc/cpuinfo
awk 'BEGIN{s=0; for(i=1;i<=20000;i++) s=(s+i*7)%1000003; printf "GUEST_ARITH=%d\n", s}'
echo "===KVM_GUEST_DONE==="
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_kvm_guest.sh" "$WORKDIR/kvm_guest_initramfs.cpio.gz" kvm-guest
    KVM_HOST_ROOT="$WORKDIR/kvm_host_root"
    mkdir -p "$KVM_HOST_ROOT"/{bin,sbin,dev,proc,sys,tmp,run,guest}
    cp "$BUSYBOX_BIN" "$KVM_HOST_ROOT/bin/busybox"
    chmod +x "$KVM_HOST_ROOT/bin/busybox"
    for app in sh mount ls cat echo uname poweroff mkdir true; do
        ln -sf busybox "$KVM_HOST_ROOT/bin/$app"
    done
    cp "$KVM_LKVM" "$KVM_HOST_ROOT/bin/lkvm"
    chmod +x "$KVM_HOST_ROOT/bin/lkvm"
    cp "$KVM_IMAGE" "$KVM_HOST_ROOT/guest/Image"
    cp "$WORKDIR/kvm_guest_initramfs.cpio.gz" "$KVM_HOST_ROOT/guest/initramfs.cpio.gz"
    cat > "$KVM_HOST_ROOT/init" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
export HOME=/tmp
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /dev/shm /tmp /run
mount -t tmpfs tmpfs /tmp
echo "===KVM_HOST_READY==="
if [ ! -c /dev/kvm ]; then
    echo "HOST-DEV-KVM:MISSING"
    poweroff -f
fi
echo "HOST-DEV-KVM:OK"
echo "===LAUNCHING-LKVM==="
/bin/lkvm run \
    -c 1 \
    -m 64 \
    -k /guest/Image \
    -i /guest/initramfs.cpio.gz \
    --console serial \
    --network mode=none \
    --name ruscv-guest \
    -p "console=ttyS0 earlycon=sbi rdinit=/init"
LKVM_RC=$?
echo "LKVM-EXIT-RC:$LKVM_RC"
echo "===KVM_HOST_AFTER_GUEST==="
poweroff -f
EOF
    chmod +x "$KVM_HOST_ROOT/init"
    (cd "$KVM_HOST_ROOT" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) \
        > "$WORKDIR/kvm_host_initramfs.cpio.gz"
    KVM_DTB_ADDR="0x8f000000"
    KVM_INITRD_START="0x85000000"
    KVM_INITRD_SIZE="$(stat -c %s "$WORKDIR/kvm_host_initramfs.cpio.gz")"
    KVM_INITRD_END="$(printf "0x%x" $((KVM_INITRD_START + KVM_INITRD_SIZE)))"
    python3 - "$REPO_ROOT/docs/platforms/ruscv-virt-rva23s64.dts" "$WORKDIR/kvm_host.dts" \
        "$KVM_INITRD_START" "$KVM_INITRD_END" <<'PY'
import pathlib, sys
src, dst, start, end = sys.argv[1:]
text = pathlib.Path(src).read_text()
mem_old = "reg = <0x0 0x80000000 0x0 0x08000000>;"
mem_new = "reg = <0x0 0x80000000 0x0 0x10000000>;"
if mem_old not in text:
    raise SystemExit("ERROR: memory reg anchor missing in ruscv-virt-rva23s64.dts")
text = text.replace(mem_old, mem_new, 1)
stdout_old = 'stdout-path = "/soc/serial@10000000";'
stdout_new = (
    stdout_old
    + f"\n\t\tlinux,initrd-start = <0x0 {start}>;"
    + f"\n\t\tlinux,initrd-end = <0x0 {end}>;"
)
if stdout_old not in text:
    raise SystemExit("ERROR: stdout-path anchor missing in ruscv-virt-rva23s64.dts")
text = text.replace(stdout_old, stdout_new, 1)
pathlib.Path(dst).write_text(text)
PY
    DTC_ERR="$(dtc -I dts -O dtb -o "$WORKDIR/kvm_host.dtb" "$WORKDIR/kvm_host.dts" 2>&1)"
    if [ -n "$DTC_ERR" ]; then
        echo "error: dtc emitted warnings/errors:" >&2
        echo "$DTC_ERR" >&2
        exit 1
    fi
    KVM_CHECKPOINT_VTIME="${RUSCV_KVM_CHECKPOINT_VTIME:-310000000}"
    python3 "$REPO_ROOT/scripts/checkpoint/verify_case.py" \
        --name "kvm-guest-v1-linux612" \
        --sim "$SIM_BIN" \
        --out-dir "$OUT_DIR/kvm-guest-v1" \
        --syscon-filter "sifive-test-syscon" \
        --trigger vtime \
        --trigger-value "$KVM_CHECKPOINT_VTIME" \
        --max-cycles 4000000000 \
        --require-checkpoint-virtualized \
        -- \
        --raw "$FW_JUMP" --isa "$ISA" --ram-size 256M \
        --dtb "$WORKDIR/kvm_host.dtb" --dtb-addr "$KVM_DTB_ADDR" \
        --kernel "$KVM_IMAGE" \
        --initrd "$WORKDIR/kvm_host_initramfs.cpio.gz" --initrd-addr "$KVM_INITRD_START"
fi

# ---------------------------------------------------------------------------
# Case 5: KVM guest on AIA hardware guest files checkpointed while V = 1
# ---------------------------------------------------------------------------
if [ "$need_kvm_aia" -eq 1 ]; then
    echo "==> Preparing KVM guest on AIA hardware guest files V=1 checkpoint case"
    cat > "$WORKDIR/init_kvm_aia_guest.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "===KVM_AIA_GUEST_READY==="
echo "KERNEL=$(uname -r)"
cat /proc/cpuinfo
awk 'BEGIN{s=0; for(i=1;i<=20000;i++) s=(s+i*7)%1000003; printf "GUEST_ARITH=%d\n", s}'
echo "===KVM_AIA_GUEST_DONE==="
poweroff -f
EOF
    build_initramfs "$WORKDIR/init_kvm_aia_guest.sh" "$WORKDIR/kvm_aia_guest_initramfs.cpio.gz" kvm-guest
    KVM_AIA_HOST_ROOT="$WORKDIR/kvm_aia_host_root"
    mkdir -p "$KVM_AIA_HOST_ROOT"/{bin,sbin,dev,proc,sys,tmp,run,guest}
    cp "$BUSYBOX_BIN" "$KVM_AIA_HOST_ROOT/bin/busybox"
    chmod +x "$KVM_AIA_HOST_ROOT/bin/busybox"
    for app in sh mount ls cat echo uname poweroff mkdir true; do
        ln -sf busybox "$KVM_AIA_HOST_ROOT/bin/$app"
    done
    cp "$KVM_LKVM" "$KVM_AIA_HOST_ROOT/bin/lkvm"
    chmod +x "$KVM_AIA_HOST_ROOT/bin/lkvm"
    cp "$KVM_IMAGE" "$KVM_AIA_HOST_ROOT/guest/Image"
    cp "$WORKDIR/kvm_aia_guest_initramfs.cpio.gz" "$KVM_AIA_HOST_ROOT/guest/initramfs.cpio.gz"
    cat > "$KVM_AIA_HOST_ROOT/init" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
export HOME=/tmp
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /dev/shm /tmp /run
mount -t tmpfs tmpfs /tmp
echo "===KVM_AIA_HOST_READY==="
if [ ! -c /dev/kvm ]; then
    echo "HOST-DEV-KVM:MISSING"
    poweroff -f
fi
echo "HOST-DEV-KVM:OK"
echo "===LAUNCHING-LKVM==="
/bin/lkvm run \
    -c 1 \
    -m 64 \
    -k /guest/Image \
    -i /guest/initramfs.cpio.gz \
    --console serial \
    --network mode=none \
    --name ruscv-guest \
    -p "console=ttyS0 earlycon=sbi rdinit=/init"
LKVM_RC=$?
echo "LKVM-EXIT-RC:$LKVM_RC"
echo "===KVM_AIA_HOST_AFTER_GUEST==="
poweroff -f
EOF
    chmod +x "$KVM_AIA_HOST_ROOT/init"
    (cd "$KVM_AIA_HOST_ROOT" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) \
        > "$WORKDIR/kvm_aia_host_initramfs.cpio.gz"
    KVM_AIA_DTB_ADDR="0x8f000000"
    KVM_AIA_INITRD_START="0x85000000"
    KVM_AIA_INITRD_SIZE="$(stat -c %s "$WORKDIR/kvm_aia_host_initramfs.cpio.gz")"
    KVM_AIA_INITRD_END="$(printf "0x%x" $((KVM_AIA_INITRD_START + KVM_AIA_INITRD_SIZE)))"
    python3 - "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts" "$WORKDIR/kvm_aia_host.dts" \
        "$KVM_AIA_INITRD_START" "$KVM_AIA_INITRD_END" <<'PY'
import pathlib, sys
src, dst, start, end = sys.argv[1:]
text = pathlib.Path(src).read_text()
for n in (1, 2, 3):
    marker = f"\n\t\tcpu{n}: cpu@{n} {{"
    if marker not in text:
        raise SystemExit(f"ERROR: cpu{n} node anchor missing in 4-Hart AIA DTS")
    start_idx = text.index(marker)
    brace = text.index("{", start_idx)
    depth = 0
    k = brace
    while k < len(text):
        if text[k] == "{":
            depth += 1
        elif text[k] == "}":
            depth -= 1
            if depth == 0:
                break
        k += 1
    if k + 1 >= len(text) or text[k + 1] != ";":
        raise SystemExit(f"ERROR: malformed cpu{n} node in AIA DTS")
    remove_end = k + 2
    if text[remove_end : remove_end + 1] == "\n":
        remove_end += 1
    text = text[:start_idx] + text[remove_end:]
if any(f"cpu{n}: cpu@{n}" in text for n in (1, 2, 3)):
    raise SystemExit("ERROR: failed to remove secondary CPU nodes from AIA DTS")
for old, new in [
    (
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 3>, <&cpu0_intc 7>,\n\t\t\t\t<&cpu1_intc 3>, <&cpu1_intc 7>,\n\t\t\t\t<&cpu2_intc 3>, <&cpu2_intc 7>,\n\t\t\t\t<&cpu3_intc 3>, <&cpu3_intc 7>;",
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 3>, <&cpu0_intc 7>;",
    ),
    (
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 11>, <&cpu1_intc 11>,\n\t\t\t\t<&cpu2_intc 11>, <&cpu3_intc 11>;",
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 11>;",
    ),
    (
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 9>, <&cpu1_intc 9>,\n\t\t\t\t<&cpu2_intc 9>, <&cpu3_intc 9>;",
        "interrupts-extended =\n\t\t\t\t<&cpu0_intc 9>;",
    ),
]:
    if old not in text:
        raise SystemExit(f"ERROR: CPU interrupt-list anchor missing in AIA DTS: {old!r}")
    text = text.replace(old, new, 1)
for old, new in [
    ("reg = <0x0 0x24000000 0x0 0x4000>;", "reg = <0x0 0x24000000 0x0 0x1000>;"),
    ("reg = <0x0 0x28000000 0x0 0x20000>;", "reg = <0x0 0x28000000 0x0 0x8000>;"),
]:
    if old not in text:
        raise SystemExit(f"ERROR: IMSIC reg anchor missing in AIA DTS: {old!r}")
    text = text.replace(old, new, 1)
if text.count("riscv,hart-index-bits = <2>;") != 2:
    raise SystemExit("ERROR: expected two hart-index-bits=2 fields in AIA DTS")
text = text.replace("riscv,hart-index-bits = <2>;", "riscv,hart-index-bits = <0>;")
text = text.replace("-4cpu-aplic-imsic\";", "-aplic-imsic\";", 1)
if "riscv,guest-index-bits = <3>;" not in text:
    raise SystemExit("ERROR: guest-index-bits=3 missing after single-Hart AIA DTS derivation")
mem_old = "reg = <0x0 0x80000000 0x0 0x08000000>;"
mem_new = "reg = <0x0 0x80000000 0x0 0x10000000>;"
if mem_old not in text:
    raise SystemExit("ERROR: memory reg anchor missing in AIA host DTS")
text = text.replace(mem_old, mem_new, 1)
stdout_old = 'stdout-path = "/soc/serial@10000000";'
stdout_new = (
    stdout_old
    + f"\n\t\tlinux,initrd-start = <0x0 {start}>;"
    + f"\n\t\tlinux,initrd-end = <0x0 {end}>;"
)
if stdout_old not in text:
    raise SystemExit("ERROR: stdout-path anchor missing in AIA host DTS")
text = text.replace(stdout_old, stdout_new, 1)
pathlib.Path(dst).write_text(text)
PY
    DTC_ERR="$(dtc -I dts -O dtb -o "$WORKDIR/kvm_aia_host.dtb" "$WORKDIR/kvm_aia_host.dts" 2>&1)"
    if [ -n "$DTC_ERR" ]; then
        echo "error: dtc emitted warnings/errors:" >&2
        echo "$DTC_ERR" >&2
        exit 1
    fi
    # Inside the guest run, after the guest file has taken interrupts and with
    # more to come. verify_case.py checks both sides.
    KVM_AIA_CHECKPOINT_VTIME="${RUSCV_KVM_AIA_CHECKPOINT_VTIME:-480000000}"
    python3 "$REPO_ROOT/scripts/checkpoint/verify_case.py" \
        --name "kvm-aia-guest-v1-linux612" \
        --sim "$SIM_BIN" \
        --out-dir "$OUT_DIR/kvm-aia-guest-v1" \
        --syscon-filter "sifive-test-syscon" \
        --trace-filter all \
        --trigger vtime \
        --trigger-value "$KVM_AIA_CHECKPOINT_VTIME" \
        --max-cycles 4000000000 \
        --require-checkpoint-virtualized \
        --require-aia --aia-guests 1 \
        --require-guest-file-trace 1 \
        -- \
        --raw "$FW_JUMP" --isa "$ISA" --ram-size 256M \
        --aia aplic-imsic --aia-guests 1 \
        --dtb "$WORKDIR/kvm_aia_host.dtb" --dtb-addr "$KVM_AIA_DTB_ADDR" \
        --kernel "$KVM_IMAGE" \
        --initrd "$WORKDIR/kvm_aia_host_initramfs.cpio.gz" --initrd-addr "$KVM_AIA_INITRD_START"
fi

echo "==> ALL MILESTONE 9-B CHECKPOINT CASES PASSED"
