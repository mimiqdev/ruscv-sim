#!/usr/bin/env bash
# End-to-end Milestone 5-D Linux KVM guest verification on `ruscv-sim`:
#   - Boots the SHA-pinned Linux 6.12.120 (`CONFIG_KVM=y`) host kernel under
#     `--isa rva23s64` (default `Svade` active; never weakened).
#   - Verifies the host initializes KVM with the RISC-V hypervisor extension.
#   - Runs static `kvmtool` (`lkvm run -c 1`) to boot a single-vCPU Linux guest
#     to a unique guest console marker.
#   - Captures and validates the guest `/proc/cpuinfo`.
#   - Verifies clean guest exit (`LKVM-EXIT-RC:0`), post-guest host shell
#     continuation, and clean host shutdown (`Status:     SUCCESS`).
#   - Records host cycles and wall time as observation only (no perf claim).
#
# Reuses pinned OpenSBI v1.9 and BusyBox 1.37.0 static packages from
# RUSCV_LINUX_BOOT_CACHE (same SHA-256 pins as scripts/verify_linux_boot.sh).
# Reads built `Image` and static `lkvm` from RUSCV_LINUX_KVM_CACHE/out/.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BOOT_CACHE_DIR="${RUSCV_LINUX_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot}"
KVM_CACHE_DIR="${RUSCV_LINUX_KVM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm}"
VERIFY_LOG=""
KEEP_LOG=""
MAX_CYCLES="${RUSCV_KVM_MAX_CYCLES:-4000000000}"

while (($# > 0)); do
    case "$1" in
        --verify-log)
            VERIFY_LOG="${2:?--verify-log requires a file path}"
            shift 2
            ;;
        --keep-log)
            KEEP_LOG="${2:?--keep-log requires a file path}"
            shift 2
            ;;
        -h|--help)
            cat <<'USAGE'
Usage: scripts/verify_kvm_guest.sh [--verify-log FILE] [--keep-log FILE]

Environment variables:
  RUSCV_LINUX_BOOT_CACHE  Cache for pinned OpenSBI v1.9 & BusyBox 1.37.0
                          (default: ${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot)
  RUSCV_LINUX_KVM_CACHE   Cache for pinned Linux 6.12.120 KVM Image & static lkvm
                          (default: ${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm)
  RUSCV_SIM_BIN           Prebuilt ruscv-sim release binary
                          (default: builds target/release/ruscv-sim)
  RUSCV_KVM_MAX_CYCLES    Simulator cycle budget (default: 4000000000)
USAGE
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

verify_kvm_log() {
    local log_path="$1"
    python3 -E - "$log_path" <<'PY'
import pathlib, re, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

log_path = pathlib.Path(sys.argv[1])
require(log_path.is_file(), f"log file not found: {log_path}")
raw = log_path.read_text(errors="replace")
# Normalize CRLF line endings produced by UART consoles.
lines = [l.rstrip("\r") for l in raw.splitlines()]

def find_index(pred, msg: str) -> int:
    for i, line in enumerate(lines):
        if pred(line):
            return i
    raise SystemExit(f"ERROR: {msg}")

def find_exact_index(text: str, msg: str) -> int:
    return find_index(lambda l: l == text, msg)

# 1. OpenSBI + H extension visible to host.
require(any("OpenSBI v1.9" in l for l in lines), "missing OpenSBI v1.9 banner")
isa_hdr = [l for l in lines if l.startswith("Boot HART Base ISA          :")]
require(bool(isa_hdr), "missing OpenSBI Boot HART Base ISA line")
base_isa = isa_hdr[0].split(":", 1)[1].strip().split("_")[0]
require("h" in base_isa, f"host Boot HART Base ISA missing H: {isa_hdr[0]}")

# 2. Host kernel KVM initialization with hypervisor extension.
kvm_init_idx = find_index(
    lambda l: bool(re.search(r"kvm \[\d+\]: hypervisor extension available", l)),
    "missing host KVM 'hypervisor extension available' log line",
)
gstage_idx = find_index(
    lambda l: bool(re.search(r"kvm \[\d+\]: using Sv\d+x4 G-stage page table format", l)),
    "missing host KVM G-stage page table format log line",
)
vmid_idx = find_index(
    lambda l: bool(re.search(r"kvm \[\d+\]: VMID \d+ bits available", l)),
    "missing host KVM VMID log line",
)
dev_kvm_idx = find_exact_index("HOST-DEV-KVM:OK", "missing HOST-DEV-KVM:OK marker (/dev/kvm missing)")
require(kvm_init_idx < gstage_idx < vmid_idx < dev_kvm_idx, "unexpected ordering of host KVM init / /dev/kvm check")

launch_idx = find_exact_index("=== LAUNCHING-LKVM ===", "missing === LAUNCHING-LKVM === marker")
require(dev_kvm_idx < launch_idx, "=== LAUNCHING-LKVM === appeared before HOST-DEV-KVM:OK")

# 3. Guest kernel booted under KVM (SBI impl ID 0x3 = KVM), single-vCPU /proc/cpuinfo.
guest_ready_idx = find_exact_index("=== RUSCV-KVM-GUEST-READY ===", "missing guest console marker === RUSCV-KVM-GUEST-READY ===")
require(launch_idx < guest_ready_idx, "guest ready marker appeared before lkvm launch")
guest_boot_lines = lines[launch_idx:guest_ready_idx]
require(
    any(re.search(r"SBI implementation ID=0x3\b", l) for l in guest_boot_lines),
    "missing KVM SBI implementation ID=0x3 in guest boot log",
)
require(
    any(re.search(r"kvm \[\d+\]: hypervisor extension not available", l) for l in guest_boot_lines),
    "missing non-nested guest 'hypervisor extension not available' line",
)

cpu_begin_idx = find_exact_index("=== GUEST-CPUINFO-BEGIN ===", "missing === GUEST-CPUINFO-BEGIN ===")
cpu_end_idx = find_exact_index("=== GUEST-CPUINFO-END ===", "missing === GUEST-CPUINFO-END ===")
require(guest_ready_idx < cpu_begin_idx < cpu_end_idx, "malformed guest /proc/cpuinfo marker ordering")

cpuinfo = lines[cpu_begin_idx + 1 : cpu_end_idx]
require(bool(cpuinfo), "captured guest /proc/cpuinfo is empty")
proc_lines = [l for l in cpuinfo if re.match(r"^processor\s*:", l)]
require(len(proc_lines) == 1, f"expected single vCPU (1 processor entry) in guest /proc/cpuinfo, got {len(proc_lines)}: {proc_lines}")
require(proc_lines[0].split(":", 1)[1].strip() == "0", f"expected guest processor : 0, got {proc_lines[0]}")
guest_isa_lines = [l for l in cpuinfo if re.match(r"^isa\s*:", l)]
require(bool(guest_isa_lines), "missing isa line in guest /proc/cpuinfo")
guest_isa = guest_isa_lines[0].split(":", 1)[1].strip()
require(guest_isa.startswith("rv64"), f"expected rv64 guest ISA, got {guest_isa}")
guest_mmu_lines = [l for l in cpuinfo if re.match(r"^mmu\s*:", l)]
require(bool(guest_mmu_lines) and guest_mmu_lines[0].split(":", 1)[1].strip().startswith("sv"), f"missing/invalid mmu line in guest /proc/cpuinfo: {guest_mmu_lines}")

# 4. Clean guest exit, lkvm exit code 0, and host continuation.
kvm_exit_ok_idx = find_index(
    lambda l: "Info: KVM session ended normally." in l,
    "missing 'Info: KVM session ended normally.' from lkvm",
)
lkvm_rc_idx = find_exact_index("LKVM-EXIT-RC:0", "missing LKVM-EXIT-RC:0 (lkvm did not exit cleanly with 0)")
host_after_idx = find_exact_index("=== RUSCV-KVM-HOST-AFTER-GUEST ===", "missing post-guest host marker === RUSCV-KVM-HOST-AFTER-GUEST ===")
require(cpu_end_idx < kvm_exit_ok_idx < lkvm_rc_idx < host_after_idx, "unexpected ordering of guest exit / lkvm rc / host continuation")

# 5. Clean host shutdown.
status_idx = find_exact_index("Status:     SUCCESS", "host run did not end with 'Status:     SUCCESS'")
require(host_after_idx < status_idx, "Status: SUCCESS appeared before post-guest host marker")

cycles_lines = [l for l in lines if l.startswith("Cycles:")]
require(bool(cycles_lines), "missing simulator Cycles: summary line")

print("VERIFIED KVM LOG:")
print(f"  Host Base ISA: {base_isa}")
print(f"  KVM init: {lines[kvm_init_idx]}")
print(f"  G-stage:  {lines[gstage_idx]}")
print(f"  VMID:     {lines[vmid_idx]}")
print(f"  Guest ISA: {guest_isa}")
print(f"  Guest MMU: {guest_mmu_lines[0].split(':', 1)[1].strip()}")
print(f"  Guest vCPUs: {len(proc_lines)}")
print(f"  Host {cycles_lines[-1]}")
PY
}

if [ -n "$VERIFY_LOG" ]; then
    verify_kvm_log "$VERIFY_LOG"
    exit 0
fi

for tool in dtc cpio gzip tar xz curl sha256sum python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required host tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

# Same pinned OpenSBI v1.9 & BusyBox 1.37.0 as scripts/verify_linux_boot.sh.
OPENSBI_URL="https://github.com/riscv-software-src/opensbi/releases/download/v1.9/opensbi-1.9-rv-bin.tar.xz"
OPENSBI_SHA="7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b"

BUSYBOX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/busybox-static-1.37.0-r15.apk"
BUSYBOX_SHA="c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224"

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
        echo "error: cached $dst checksum mismatch ($actual != $expected_sha)" >&2
        exit 1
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

mkdir -p "$BOOT_CACHE_DIR"
OPENSBI_TAR="$BOOT_CACHE_DIR/opensbi-1.9-rv-bin.tar.xz"
BUSYBOX_APK="$BOOT_CACHE_DIR/busybox-static-1.37.0-r15.apk"
fetch_verified "$OPENSBI_URL" "$OPENSBI_TAR" "$OPENSBI_SHA"
fetch_verified "$BUSYBOX_URL" "$BUSYBOX_APK" "$BUSYBOX_SHA"

KVM_IMAGE="$KVM_CACHE_DIR/out/Image"
KVM_LKVM="$KVM_CACHE_DIR/out/lkvm"
if [ ! -f "$KVM_IMAGE" ] || [ ! -x "$KVM_LKVM" ]; then
    echo "==> KVM artifacts missing in $KVM_CACHE_DIR/out; running scripts/kvm/build_kvm_artifacts.sh"
    "$REPO_ROOT/scripts/kvm/build_kvm_artifacts.sh"
fi

# OpenSBI fw_jump.bin relocates the DTB to 0x8220_0000; kernel at 0x8020_0000 must fit below it.
IMAGE_SIZE="$(stat -c %s "$KVM_IMAGE")"
MAX_IMAGE_SIZE=$((0x02000000))
if ((IMAGE_SIZE >= MAX_IMAGE_SIZE)); then
    echo "error: KVM Image ($IMAGE_SIZE bytes) exceeds 32 MiB OpenSBI gap (0x8020_0000..0x8220_0000)" >&2
    exit 1
fi

if [ -n "${RUSCV_SIM_BIN:-}" ]; then
    SIM_BIN="$RUSCV_SIM_BIN"
else
    echo "==> Building release ruscv-sim binary"
    SIM_BIN="$(
        cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --release --bin ruscv-sim --message-format=json \
            | python3 -E -c '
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
    raise SystemExit("error: cargo build did not report ruscv-sim executable path")
print(exe)
'
    )"
fi

if [ -n "${TMPDIR:-}" ]; then
    mkdir -p "$TMPDIR"
fi
WORKDIR="$(mktemp -d)"
trap 'rm -rf "$WORKDIR"' EXIT

tar -xf "$OPENSBI_TAR" -C "$WORKDIR"
FW_JUMP="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"

mkdir -p "$WORKDIR/busybox_pkg"
tar -xzf "$BUSYBOX_APK" -C "$WORKDIR/busybox_pkg" 2>/dev/null || true
BUSYBOX_BIN="$WORKDIR/busybox_pkg/bin/busybox.static"

# Build guest initramfs (single-vCPU guest prints marker + /proc/cpuinfo and powers off cleanly).
GUEST_ROOT="$WORKDIR/guest_initramfs"
mkdir -p "$GUEST_ROOT"/{bin,sbin,dev,proc,sys,tmp}
cp "$BUSYBOX_BIN" "$GUEST_ROOT/bin/busybox"
chmod +x "$GUEST_ROOT/bin/busybox"
for app in sh mount cat echo uname poweroff true; do
    ln -sf busybox "$GUEST_ROOT/bin/$app"
done
cat > "$GUEST_ROOT/init" <<'INIT_EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== RUSCV-KVM-GUEST-READY ==="
uname -a
echo "=== GUEST-CPUINFO-BEGIN ==="
cat /proc/cpuinfo
echo "=== GUEST-CPUINFO-END ==="
poweroff -f
INIT_EOF
chmod +x "$GUEST_ROOT/init"
(cd "$GUEST_ROOT" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$WORKDIR/guest_initramfs.cpio.gz"

# Build host initramfs containing BusyBox, static lkvm, guest Image, and guest initramfs.
HOST_ROOT="$WORKDIR/host_initramfs"
mkdir -p "$HOST_ROOT"/{bin,sbin,dev,proc,sys,tmp,run,guest}
cp "$BUSYBOX_BIN" "$HOST_ROOT/bin/busybox"
chmod +x "$HOST_ROOT/bin/busybox"
for app in sh mount ls cat echo uname poweroff mkdir true; do
    ln -sf busybox "$HOST_ROOT/bin/$app"
done
cp "$KVM_LKVM" "$HOST_ROOT/bin/lkvm"
chmod +x "$HOST_ROOT/bin/lkvm"
cp "$KVM_IMAGE" "$HOST_ROOT/guest/Image"
cp "$WORKDIR/guest_initramfs.cpio.gz" "$HOST_ROOT/guest/initramfs.cpio.gz"

cat > "$HOST_ROOT/init" <<'INIT_EOF'
#!/bin/sh
export PATH=/bin:/sbin
export HOME=/tmp
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /dev/shm /tmp /run
mount -t tmpfs tmpfs /tmp
echo "=== RUSCV-KVM-HOST-READY ==="
uname -a
if [ ! -c /dev/kvm ]; then
    echo "HOST-DEV-KVM:MISSING"
    ls -la /dev
    poweroff -f
fi
echo "HOST-DEV-KVM:OK"
echo "=== LAUNCHING-LKVM ==="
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
echo "=== RUSCV-KVM-HOST-AFTER-GUEST ==="
poweroff -f
INIT_EOF
chmod +x "$HOST_ROOT/init"
(cd "$HOST_ROOT" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$WORKDIR/host_initramfs.cpio.gz"

# Compile 256 MiB host DTB from canonical rva23s64 DTS (without modifying M5-C's 128 MiB DTS).
INITRD_START="0x85000000"
DTB_ADDR="0x8f000000"
INITRD_SIZE="$(stat -c %s "$WORKDIR/host_initramfs.cpio.gz")"
INITRD_END="$(printf "0x%x" $((INITRD_START + INITRD_SIZE)))"

python3 -E - "$REPO_ROOT/docs/platforms/ruscv-virt-rva23s64.dts" "$WORKDIR/kvm_host.dts" "$INITRD_START" "$INITRD_END" <<'PY'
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

LOG_PATH="$WORKDIR/kvm_guest.log"
echo "==> Booting Linux 6.12.120 KVM host + single-vCPU kvmtool guest under --isa rva23s64 (256M RAM)"
T0="$(python3 -E -c 'import time; print(time.monotonic_ns())')"
"$SIM_BIN" run \
    --raw "$FW_JUMP" \
    --isa rva23s64 \
    --ram-size 256M \
    --dtb "$WORKDIR/kvm_host.dtb" --dtb-addr "$DTB_ADDR" \
    --kernel "$KVM_IMAGE" \
    --initrd "$WORKDIR/host_initramfs.cpio.gz" --initrd-addr "$INITRD_START" \
    --console --max-cycles "$MAX_CYCLES" < /dev/null > "$LOG_PATH" 2>&1
T1="$(python3 -E -c 'import time; print(time.monotonic_ns())')"

if [ -n "$KEEP_LOG" ]; then
    mkdir -p "$(dirname "$KEEP_LOG")"
    cp "$LOG_PATH" "$KEEP_LOG"
fi

CYCLES="$(grep -E '^Cycles:' "$LOG_PATH" | tail -n 1 | awk '{print $2}')"
python3 -E - "${CYCLES:-0}" "$T0" "$T1" <<'PY'
import sys
cycles, t0, t1 = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
elapsed = max((t1 - t0) / 1e9, 1e-6)
print(f"    Observation only (no performance claim): {cycles} cycles, {elapsed:.2f}s wall time")
PY

verify_kvm_log "$LOG_PATH"
echo "    PASS: M5-D Linux KVM guest verified end-to-end under --isa rva23s64"
