#!/usr/bin/env bash
# Milestone 8-B end-to-end verification for `ruscv-ref-soc`:
#   Session 1 (one continuous run across 3 full resets):
#     1. Cold POR boot at 0x0001_0000 -> BootROM -> OpenSBI v1.9 fw_dynamic ->
#        4-hart Alpine linux-lts-6.12.120-r0 SMP (4 online sv57 CPUs, timers/IPIs),
#        out-of-tree ruscv_ref_dma.ko (vermagic matching Alpine APK reference .ko)
#        executing COPY / XOR_KEY / CRC32_COPY DMA transfers with verified PLIC
#        IRQ 16 increments (>= 3) in /proc/interrupts, then warm reboot -f.
#     2. Warm SW_RESET re-entry: BootROM prints reset_cause=SW_RESET & mtime reset,
#        Linux verifies RESET_CAUSE == 0x2, arms CrgSyscon hardware watchdog, and
#        spins until WDT expires.
#     3. Watchdog WDT_RESET re-entry: BootROM prints reset_cause=WDT_RESET & mtime
#        reset, Linux verifies RESET_CAUSE == 0x3, and performs clean poweroff -f
#        (exit code 0).
#   Session 2 (deterministic interactive input record & replay on ruscv-ref-soc):
#     Records a UART command session checking RESET_CAUSE, loading ruscv_ref_dma.ko,
#     and reading /proc/interrupts, replays twice with --replay-inputs, and asserts
#     record == replay1 == replay2 byte-identical.
#
# Supports `--validate-log <path>` to run only the strict log validator
# (for negative testing against synthetic failing logs).
#
# Reuses ONLY already-pinned artifacts (zero new pin changes).
# All build/temp state stays under $PWD/target/ (never /tmp).

set -euo pipefail

validate_ref_soc_log() {
    python3 - "$1" <<'PY'
import pathlib, re, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

text = pathlib.Path(sys.argv[1]).read_text(errors="replace").replace("\r", "")
lines = text.splitlines()

for bad in (
    "REF_SOC_FAIL",
    "BootROM] ERROR:",
    "Kernel panic",
    "Oops:",
    "BUG:",
    "CRC32 mismatch",
    "dst mismatch",
    "DMA completion timeout",
    "unexpected DMA status",
    "unexpected DEV_ID",
    "src buffer corrupted",
    "disagrees about version",
    "Invalid module format",
    "Exec format error",
):
    hits = [l for l in lines if bad in l]
    require(not hits, f"log contains failure marker {bad!r}: {hits[:3]}")

require("Status:     SUCCESS" in lines, "simulator did not exit with Status: SUCCESS")

# 1. Parse BootROM banners across POR -> SW_RESET -> WDT_RESET
banner_re = re.compile(
    r"^\[BootROM\] ruscv-ref-soc reset_cause=(POR|SW_RESET|WDT_RESET) \((0x[0-9a-f]+)\) straps=(0x[0-9a-f]+) mtime=(0x[0-9a-f]+)$"
)
banners = [m for l in lines if (m := banner_re.match(l))]
require(
    len(banners) == 3,
    f"expected exactly 3 BootROM banners (POR, SW_RESET, WDT_RESET), got {len(banners)}: {[b.group(0) for b in banners]}",
)
causes = [b.group(1) for b in banners]
require(causes == ["POR", "SW_RESET", "WDT_RESET"], f"unexpected reset cause sequence: {causes}")
straps = [int(b.group(3), 16) for b in banners]
require(all(s == 0x4 for s in straps), f"expected straps=0x4 on all 3 boots, got {[hex(s) for s in straps]}")
rom_mtimes = [int(b.group(4), 16) for b in banners]
require(rom_mtimes[0] < 1_000_000, f"POR BootROM mtime unexpectedly high: {rom_mtimes[0]}")

# Check OpenSBI banners for all 3 boots
opensbi_count = sum(1 for l in lines if "OpenSBI v1.9" in l)
require(opensbi_count == 3, f"expected 3 OpenSBI v1.9 banners across 3 boots, got {opensbi_count}")
hart4_count = sum(1 for l in lines if "Platform HART Count         : 4" in l)
require(hart4_count == 3, f"expected 3 'Platform HART Count : 4' lines, got {hart4_count}")

# 2. Boot 1 (POR) checks
require("=== REF-SOC-BOOT1-POR ===" in lines, "missing Boot 1 POR marker")
require("BOOT1_RESET_CAUSE=0x00000001" in lines, "Boot 1 RESET_CAUSE != 0x00000001 (POR)")
m_b1_mt = [m for l in lines if (m := re.fullmatch(r"BOOT1_MTIME=(0x[0-9a-f]+)", l))]
require(len(m_b1_mt) == 1, f"expected 1 BOOT1_MTIME line, got {len(m_b1_mt)}")
boot1_linux_mtime = int(m_b1_mt[0].group(1), 16)
require(boot1_linux_mtime > rom_mtimes[0], f"Boot 1 mtime did not advance ({boot1_linux_mtime} <= {rom_mtimes[0]})")

# /proc/cpuinfo (4 online sv57 CPUs)
require("=== CPUINFO-BEGIN ===" in lines and "=== CPUINFO-END ===" in lines, "missing CPUINFO delimiters")
c0 = lines.index("=== CPUINFO-BEGIN ===")
c1 = lines.index("=== CPUINFO-END ===")
require(c0 < c1, "CPUINFO delimiters out of order")
cpuinfo = "\n".join(lines[c0 + 1:c1])
procs = re.findall(r"^processor\s*:\s*(\d+)$", cpuinfo, re.M)
mmus = re.findall(r"^mmu\s*:\s*(\S+)$", cpuinfo, re.M)
require(procs == ["0", "1", "2", "3"], f"expected 4 processors 0..3, got {procs}")
require(mmus == ["sv57"] * 4, f"expected sv57 on all 4 CPUs, got {mmus}")

# DMA kmod self-test
require("=== DMA-DMESG-BEGIN ===" in lines and "=== DMA-DMESG-END ===" in lines, "missing DMA-DMESG delimiters")
d0 = lines.index("=== DMA-DMESG-BEGIN ===")
d1 = lines.index("=== DMA-DMESG-END ===")
require(d0 < d1, "DMA-DMESG delimiters out of order")
dma_block = "\n".join(lines[d0 + 1:d1])
selftest_m = re.search(
    r"ruscv_ref_dma: SELFTEST PASS dev_id=0x5256444d version=0x00010000 transfers=3 xfer_count=(\d+) irqs=(\d+) virq=(\d+) crc_copy=(0x[0-9a-f]+) crc_xor=(0x[0-9a-f]+) crc32=(0x[0-9a-f]+)",
    dma_block,
)
require(selftest_m is not None, f"missing ruscv_ref_dma SELFTEST PASS line in:\n{dma_block}")
xfer_count = int(selftest_m.group(1))
irq_count = int(selftest_m.group(2))
dma_virq = int(selftest_m.group(3))
require(xfer_count >= 3, f"expected xfer_count >= 3, got {xfer_count}")
require(irq_count >= 3, f"expected irqs >= 3, got {irq_count}")

# /proc/interrupts: timers, IPIs, and ruscv-ref-dma (hwirq 16)
require("=== IRQ-BOOT1-BEGIN ===" in lines and "=== IRQ-BOOT1-END ===" in lines, "missing IRQ-BOOT1 delimiters")
i0 = lines.index("=== IRQ-BOOT1-BEGIN ===")
i1 = lines.index("=== IRQ-BOOT1-END ===")
require(i0 < i1, "IRQ-BOOT1 delimiters out of order")
irq_rows = {}
for l in lines[i0 + 1:i1]:
    if re.match(r"^\s*(\d+|IPI\d+):", l):
        parts = l.split()
        irq_rows[l.strip()] = [int(x) for x in parts[1:5]]

def find_row(needle: str) -> tuple[str, list[int]]:
    for k, v in irq_rows.items():
        if needle in k:
            return k, v
    raise SystemExit(f"ERROR: IRQ row matching {needle!r} not found in {list(irq_rows)}")

_, timer_counts = find_row("riscv-timer")
require(all(c > 0 for c in timer_counts), f"expected non-zero riscv-timer on all 4 CPUs: {timer_counts}")
_, ipi_resched = find_row("Rescheduling interrupts")
_, ipi_call = find_row("Function call interrupts")
require(
    all(a + b > 0 for a, b in zip(ipi_resched, ipi_call)),
    f"expected non-zero IPIs on all 4 CPUs: resched={ipi_resched} call={ipi_call}",
)
dma_row_text, dma_irq_counts = find_row("ruscv-ref-dma")
require(sum(dma_irq_counts) >= 3, f"expected ruscv-ref-dma IRQ count >= 3, got {dma_irq_counts}")
require(f" {dma_virq} " in dma_row_text or dma_row_text.startswith(f"{dma_virq}:"), f"DMA virq mismatch: {dma_row_text}")
require(re.search(r"PLIC\s+16\b", dma_row_text) is not None, f"expected PLIC hwirq 16 in row: {dma_row_text}")

# 3. Boot 2 (SW_RESET) checks
require("=== REF-SOC-BOOT2-SW-RESET ===" in lines, "missing Boot 2 SW_RESET marker")
require("BOOT2_RESET_CAUSE=0x00000002" in lines, "Boot 2 RESET_CAUSE != 0x00000002 (SW_RESET)")
require("BOOT2_WDT_ARMED=1" in lines, "missing BOOT2_WDT_ARMED=1 marker")
m_b2_mt = [m for l in lines if (m := re.fullmatch(r"BOOT2_MTIME=(0x[0-9a-f]+)", l))]
require(len(m_b2_mt) == 1, f"expected 1 BOOT2_MTIME line, got {len(m_b2_mt)}")
boot2_linux_mtime = int(m_b2_mt[0].group(1), 16)
require(
    rom_mtimes[1] < boot1_linux_mtime,
    f"CLINT.mtime did not reset across SW_RESET (boot2_rom={rom_mtimes[1]} >= boot1_linux={boot1_linux_mtime})",
)

# 4. Boot 3 (WDT_RESET) checks
require("=== REF-SOC-BOOT3-WDT-RESET ===" in lines, "missing Boot 3 WDT_RESET marker")
require("BOOT3_RESET_CAUSE=0x00000003" in lines, "Boot 3 RESET_CAUSE != 0x00000003 (WDT_RESET)")
require("=== REF-SOC-POWEROFF ===" in lines, "missing REF-SOC-POWEROFF marker")
m_b3_mt = [m for l in lines if (m := re.fullmatch(r"BOOT3_MTIME=(0x[0-9a-f]+)", l))]
require(len(m_b3_mt) == 1, f"expected 1 BOOT3_MTIME line, got {len(m_b3_mt)}")
boot3_linux_mtime = int(m_b3_mt[0].group(1), 16)
require(
    rom_mtimes[2] < boot2_linux_mtime,
    f"CLINT.mtime did not reset across WDT_RESET (boot3_rom={rom_mtimes[2]} >= boot2_linux={boot2_linux_mtime})",
)

print(f"    BootROM banners:  {causes} (straps={[hex(s) for s in straps]}, rom_mtimes={[hex(m) for m in rom_mtimes]})")
print(f"    Linux mtimes:     boot1={hex(boot1_linux_mtime)} boot2={hex(boot2_linux_mtime)} boot3={hex(boot3_linux_mtime)}")
print(f"    /proc/cpuinfo:    processors={procs} mmu={mmus}")
print(f"    riscv-timer:      {timer_counts}")
print(f"    IPI resched/call: {ipi_resched} / {ipi_call}")
print(f"    ruscv_ref_dma:    xfers={xfer_count} irqs={irq_count} virq={dma_virq} crcs=({selftest_m.group(4)}, {selftest_m.group(5)}, {selftest_m.group(6)})")
print(f"    /proc/interrupts: {dma_row_text}")
PY
}

if [ "${1:-}" = "--validate-log" ]; then
    if [ $# -ne 2 ]; then
        echo "usage: $0 --validate-log <path>" >&2
        exit 2
    fi
    validate_ref_soc_log "$2"
    exit 0
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BOOT_CACHE="${RUSCV_LINUX_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot}"
KVM_CACHE="${RUSCV_LINUX_KVM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm}"
DOCKER_IMAGE="${RUSCV_REF_SOC_DOCKER_IMAGE:-ruscv-sim-kvm-builder:local}"
export TMPDIR="${TMPDIR:-$REPO_ROOT/target/tmp}"
BUILD_DIR="$REPO_ROOT/target/ref-soc"
mkdir -p "$TMPDIR" "$BUILD_DIR" "$BOOT_CACHE" "$KVM_CACHE"

# Already-pinned upstream artifacts (zero pin changes from verify_linux_smp.sh & build_kvm_artifacts.sh).
OPENSBI_URL="https://github.com/riscv-software-src/opensbi/releases/download/v1.9/opensbi-1.9-rv-bin.tar.xz"
OPENSBI_SHA="7deb9e0ca589aa365b8588cae310f615dea68ba18b63917dd059b39577a59e9b"

BUSYBOX_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/busybox-static-1.37.0-r15.apk"
BUSYBOX_SHA="c64680d39584a16cb579dc79fdfd9b729ec9b0d8c9620054335420dcdee97224"

LINUX_APK_URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/main/riscv64/linux-lts-6.12.120-r0.apk"
LINUX_APK_SHA="c18bd127aaa17067569026708175e37b8a03b5cfc8a94c034b6aa82ed2f32dce"

LINUX_VER="6.12.120"
LINUX_SRC_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${LINUX_VER}.tar.xz"
LINUX_SRC_SHA="00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24"

for tool in dtc cpio gzip tar xz curl sha256sum python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required host tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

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

OPENSBI_TAR="$BOOT_CACHE/opensbi-1.9-rv-bin.tar.xz"
BUSYBOX_APK="$BOOT_CACHE/busybox-static-1.37.0-r15.apk"
LINUX_APK="$BOOT_CACHE/linux-lts-6.12.120-r0.apk"
LINUX_SRC_TAR="$KVM_CACHE/src/linux-${LINUX_VER}.tar.xz"

mkdir -p "$KVM_CACHE/src"
fetch_verified "$OPENSBI_URL" "$OPENSBI_TAR" "$OPENSBI_SHA"
fetch_verified "$BUSYBOX_URL" "$BUSYBOX_APK" "$BUSYBOX_SHA"
fetch_verified "$LINUX_APK_URL" "$LINUX_APK" "$LINUX_APK_SHA"
fetch_verified "$LINUX_SRC_URL" "$LINUX_SRC_TAR" "$LINUX_SRC_SHA"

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

WORKDIR="$(mktemp -d "$TMPDIR/ruscv-ref-soc.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "==> Extracting pinned OpenSBI v1.9, Alpine linux-lts-6.12.120-r0, and BusyBox"
tar -xf "$OPENSBI_TAR" -C "$WORKDIR"
FW_DYNAMIC="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_dynamic.bin"

mkdir -p "$WORKDIR/busybox_pkg" "$WORKDIR/linux_pkg"
tar -xzf "$BUSYBOX_APK" -C "$WORKDIR/busybox_pkg" 2>/dev/null || true
tar -xzf "$LINUX_APK" -C "$WORKDIR/linux_pkg" 2>/dev/null || true
BUSYBOX_BIN="$WORKDIR/busybox_pkg/bin/busybox.static"
gzip -dc "$WORKDIR/linux_pkg/boot/vmlinuz-lts" > "$WORKDIR/Image"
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
echo "    reference vermagic ($(basename "$REF_KO_GZ")): $REF_VERMAGIC"

# Helper to execute cross-compilation either directly or inside ruscv-sim-kvm-builder:local.
run_cross() {
    local script="$1"
    if command -v riscv64-linux-gnu-gcc >/dev/null 2>&1 \
        && command -v bc >/dev/null 2>&1 \
        && command -v bison >/dev/null 2>&1 \
        && command -v flex >/dev/null 2>&1; then
        bash -euo pipefail -c "$script"
    else
        docker run --rm \
            -u "$(id -u):$(id -g)" \
            -v "$REPO_ROOT:$REPO_ROOT" \
            -v "$KVM_CACHE:$KVM_CACHE:ro" \
            -v "$WORKDIR:$WORKDIR" \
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

echo "==> Building bare-metal BootROM, ref_soc_mmio, and out-of-tree ruscv_ref_dma.ko"
run_cross '
set -euo pipefail
mkdir -p "$BUILD_DIR/kobj" "$BUILD_DIR/kmod" "$BUILD_DIR/out"

# 1. Pure RV64 bare-metal BootROM (<= 64 KiB)
riscv64-linux-gnu-gcc -march=rv64imac_zicsr_zifencei -mabi=lp64 \
    -nostdlib -ffreestanding -fno-pie -no-pie -mcmodel=medany -O2 -Wall -Wextra -Werror \
    -Wl,--build-id=none \
    -T "$REPO_ROOT/scripts/ref_soc/bootrom.ld" \
    "$REPO_ROOT/scripts/ref_soc/bootrom.S" \
    -o "$BUILD_DIR/out/bootrom.elf"
riscv64-linux-gnu-objcopy -O binary "$BUILD_DIR/out/bootrom.elf" "$BUILD_DIR/out/bootrom.bin"

# 2. Static /dev/mem helper for guest userspace
riscv64-linux-gnu-gcc -static -O2 -Wall -Wextra -Werror \
    "$REPO_ROOT/scripts/ref_soc/ref_soc_mmio.c" \
    -o "$BUILD_DIR/out/ref_soc_mmio"

# 3. Extract pinned Linux 6.12.120 source if not already available in read-only KVM cache
LINUX_SRC="$KVM_CACHE/build/linux-${LINUX_VER}"
if [ ! -f "$LINUX_SRC/Makefile" ]; then
    LINUX_SRC="$BUILD_DIR/linux-${LINUX_VER}"
    if [ ! -f "$LINUX_SRC/Makefile" ]; then
        mkdir -p "$BUILD_DIR/linux-extract"
        tar -xJf "$LINUX_SRC_TAR" -C "$BUILD_DIR/linux-extract"
        rm -rf "$LINUX_SRC"
        mv "$BUILD_DIR/linux-extract/linux-${LINUX_VER}" "$LINUX_SRC"
        rmdir "$BUILD_DIR/linux-extract"
    fi
fi

# 4. Prepare Linux 6.12.120 build tree with Alpine linux-lts-6.12.120-r0 config
CFG_STAMP="$BUILD_DIR/kobj/.alpine-config.sha256"
WANT_SHA="$(sha256sum "$ALPINE_CONFIG" | awk "{print \$1}")"
if [ ! -f "$CFG_STAMP" ] || [ "$(cat "$CFG_STAMP")" != "$WANT_SHA" ] || [ ! -f "$BUILD_DIR/kobj/Module.symvers" ]; then
    cp "$ALPINE_CONFIG" "$BUILD_DIR/kobj/.config"
    # Disable Alpine build-time signing key generation (MODULE_SIG_FORCE is already off).
    sed -i \
        -e "s/^CONFIG_MODULE_SIG_ALL=y/# CONFIG_MODULE_SIG_ALL is not set/" \
        -e "s/^CONFIG_MODULE_SIG_KEY=.*/CONFIG_MODULE_SIG_KEY=\"\"/" \
        "$BUILD_DIR/kobj/.config"
    make -C "$LINUX_SRC" O="$BUILD_DIR/kobj" ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- \
        KERNELRELEASE="6.12.120-0-lts" olddefconfig >/dev/null
    make -C "$LINUX_SRC" O="$BUILD_DIR/kobj" ARCH=riscv CROSS_COMPILE=riscv64-linux-gnu- \
        KERNELRELEASE="6.12.120-0-lts" -j"$(nproc)" modules_prepare >/dev/null
    # Ensure Module.symvers exists (empty is fine when MODVERSIONS=n, external module uses only core symbols).
    : > "$BUILD_DIR/kobj/Module.symvers"
    printf "%s\n" "$WANT_SHA" > "$CFG_STAMP"
fi

# 5. Copy module source to writable build dir and cross-compile out-of-tree .ko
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
MMIO_HELPER="$BUILD_DIR/out/ref_soc_mmio"
DMA_KO="$BUILD_DIR/out/ruscv_ref_dma.ko"

BOOTROM_SIZE="$(stat -c %s "$BOOTROM_BIN")"
if [ "$BOOTROM_SIZE" -gt 65536 ]; then
    echo "error: bootrom.bin ($BOOTROM_SIZE bytes) exceeds 64 KiB limit" >&2
    exit 1
fi
echo "    bootrom.bin: $BOOTROM_SIZE bytes"

BUILT_VERMAGIC="$(python3 - "$DMA_KO" <<'PY'
import re, sys
data = open(sys.argv[1], "rb").read()
m = re.search(rb"vermagic=([^\x00]+)", data)
if not m:
    raise SystemExit("error: no vermagic in built module")
print("vermagic=" + m.group(1).decode("ascii", errors="replace"))
PY
)"
echo "    built vermagic (ruscv_ref_dma.ko): $BUILT_VERMAGIC"
if [ "$BUILT_VERMAGIC" != "$REF_VERMAGIC" ]; then
    echo "error: vermagic mismatch (built='$BUILT_VERMAGIC' != reference='$REF_VERMAGIC')" >&2
    exit 1
fi

compile_dtb() {
    local src_dts="$1" out_dtb="$2" initrd_start="$3" initrd_file="$4"
    local tmp_dts="$WORKDIR/$(basename "$out_dtb").dts"
    cp "$src_dts" "$tmp_dts"
    local size end_hex
    size="$(stat -c %s "$initrd_file")"
    end_hex="$(printf "0x%x" $((initrd_start + size)))"
    python3 - "$tmp_dts" "$initrd_start" "$end_hex" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
start, end = sys.argv[2], sys.argv[3]
text = p.read_text()
needle = 'stdout-path = "/soc/serial@10000000";'
rep = (
    needle
    + f'\n\t\tlinux,initrd-start = <0x0 {start}>;'
    + f'\n\t\tlinux,initrd-end = <0x0 {end}>;'
)
assert needle in text
p.write_text(text.replace(needle, rep, 1))
PY
    local dtc_err
    dtc_err="$(dtc -I dts -O dtb -o "$out_dtb" "$tmp_dts" 2>&1)"
    if [ -n "$dtc_err" ]; then
        echo "error: dtc emitted warnings/errors for $src_dts:" >&2
        echo "$dtc_err" >&2
        exit 1
    fi
}

build_initramfs() {
    local init_script="$1" out_cpio="$2"
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod rmmod ls cat dd sync uname dmesg poweroff reboot echo head mkdir sleep true grep awk wc sed tr cut cmp printf; do
        ln -sf busybox "$root/bin/$app"
    done
    cp "$MMIO_HELPER" "$root/bin/ref_soc_mmio"
    chmod +x "$root/bin/ref_soc_mmio"
    cp "$DMA_KO" "$root/lib/modules/ruscv_ref_dma.ko"
    cp "$init_script" "$root/init"
    chmod +x "$root/init"
    (cd "$root" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$out_cpio"
}

INITRD_START="0x85000000"

# ---------------------------------------------------------------------------
# Session 1: Continuous POR -> DMA/IRQ 16 -> SW_RESET -> WDT_RESET -> poweroff
# ---------------------------------------------------------------------------
echo "==> [1/2] Continuous ruscv-ref-soc lifecycle (POR -> DMA/IRQ16 -> SW_RESET -> WDT_RESET -> poweroff)"
cat > "$WORKDIR/init_lifecycle.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev

fail() {
    echo "$1"
    poweroff -f
    exit 1
}

CAUSE="$(ref_soc_mmio r32 0x0010000c)" || fail "REF_SOC_FAIL: read RESET_CAUSE failed"
MTIME="$(ref_soc_mmio rdtime)" || fail "REF_SOC_FAIL: read rdtime failed"

case "$CAUSE" in
    0x00000001)
        echo "=== REF-SOC-BOOT1-POR ==="
        echo "BOOT1_RESET_CAUSE=$CAUSE"
        echo "BOOT1_MTIME=$MTIME"
        uname -a
        echo "=== CPUINFO-BEGIN ==="
        cat /proc/cpuinfo
        echo "=== CPUINFO-END ==="
        insmod /lib/modules/ruscv_ref_dma.ko || fail "REF_SOC_FAIL: insmod ruscv_ref_dma.ko failed"
        echo "=== DMA-DMESG-BEGIN ==="
        dmesg | grep ruscv_ref_dma || fail "REF_SOC_FAIL: no ruscv_ref_dma lines in dmesg"
        echo "=== DMA-DMESG-END ==="
        echo "=== IRQ-BOOT1-BEGIN ==="
        cat /proc/interrupts
        echo "=== IRQ-BOOT1-END ==="
        sync
        reboot -f
        ;;
    0x00000002)
        echo "=== REF-SOC-BOOT2-SW-RESET ==="
        echo "BOOT2_RESET_CAUSE=$CAUSE"
        echo "BOOT2_MTIME=$MTIME"
        echo "BOOT2_WDT_ARMED=1"
        sync
        ref_soc_mmio w64 0x00100028 10000000 || fail "REF_SOC_FAIL: write WDT_LOAD failed"
        ref_soc_mmio w32 0x00100020 1 || fail "REF_SOC_FAIL: write WDT_CTRL failed"
        while :; do :; done
        ;;
    0x00000003)
        echo "=== REF-SOC-BOOT3-WDT-RESET ==="
        echo "BOOT3_RESET_CAUSE=$CAUSE"
        echo "BOOT3_MTIME=$MTIME"
        echo "=== REF-SOC-POWEROFF ==="
        sync
        poweroff -f
        ;;
    *)
        fail "REF_SOC_FAIL: unexpected RESET_CAUSE=$CAUSE"
        ;;
esac
EOF

build_initramfs "$WORKDIR/init_lifecycle.sh" "$WORKDIR/initramfs_lifecycle.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-ref-soc-4cpu.dts" "$WORKDIR/ref_soc_lifecycle.dtb" "$INITRD_START" "$WORKDIR/initramfs_lifecycle.cpio.gz"
python3 "$REPO_ROOT/scripts/ref_soc/pack_bootflash.py" \
    --opensbi "$FW_DYNAMIC" \
    --dtb "$WORKDIR/ref_soc_lifecycle.dtb" \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_lifecycle.cpio.gz" \
    --output "$WORKDIR/bootflash_lifecycle.bin"

"$SIM_BIN" run \
    --board ruscv-ref-soc \
    --bootrom "$BOOTROM_BIN" \
    --boot-flash "$WORKDIR/bootflash_lifecycle.bin" \
    --boot-straps 0x4 \
    --cpus 4 --isa rva23s64 --ram-size 128M \
    --console --max-cycles 12000000000 < /dev/null > "$WORKDIR/ref_soc_lifecycle.log"

validate_ref_soc_log "$WORKDIR/ref_soc_lifecycle.log"
echo "    PASS: continuous 3-boot POR -> SW_RESET -> WDT_RESET -> poweroff lifecycle verified"

# ---------------------------------------------------------------------------
# Session 2: Deterministic 4-hart interactive record & replay on ruscv-ref-soc
# ---------------------------------------------------------------------------
echo "==> [2/2] Deterministic 4-hart interactive record & replay on ruscv-ref-soc"
cat > "$WORKDIR/init_replay.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== REF-SOC-REPLAY-PROMPT ==="
read -r CMD
echo "GOT:[$CMD]"
eval "$CMD"
poweroff -f
EOF

build_initramfs "$WORKDIR/init_replay.sh" "$WORKDIR/initramfs_replay.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-ref-soc-4cpu.dts" "$WORKDIR/ref_soc_replay.dtb" "$INITRD_START" "$WORKDIR/initramfs_replay.cpio.gz"
python3 "$REPO_ROOT/scripts/ref_soc/pack_bootflash.py" \
    --opensbi "$FW_DYNAMIC" \
    --dtb "$WORKDIR/ref_soc_replay.dtb" \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_replay.cpio.gz" \
    --output "$WORKDIR/bootflash_replay.bin"

REPLAY_LOG="$WORKDIR/ref_soc_inputs.jsonl"
python3 - "$SIM_BIN" "$BOOTROM_BIN" "$WORKDIR/bootflash_replay.bin" "$REPLAY_LOG" "$WORKDIR/replay_rec.log" <<'PY'
import pathlib, subprocess, sys
sim_bin, bootrom, flash, rec_path, log_path = sys.argv[1:]
cmd = [
    sim_bin, "run",
    "--board", "ruscv-ref-soc",
    "--bootrom", bootrom,
    "--boot-flash", flash,
    "--boot-straps", "0x4",
    "--cpus", "4", "--smp-slice", "64",
    "--isa", "rva23s64", "--ram-size", "128M",
    "--console",
    "--record-inputs", rec_path,
    "--max-cycles", "4000000000",
]
p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, bufsize=0)
buf = bytearray()
sent = False
while True:
    chunk = p.stdout.read(256)
    if not chunk:
        break
    buf.extend(chunk)
    if not sent and b"=== REF-SOC-REPLAY-PROMPT ===" in buf:
        p.stdin.write(b"echo REPLAY-OK && ref_soc_mmio r32 0x0010000c && insmod /lib/modules/ruscv_ref_dma.ko && grep ruscv-ref-dma /proc/interrupts\n")
        p.stdin.flush()
        sent = True
p.wait()
pathlib.Path(log_path).write_bytes(bytes(buf))
assert p.returncode == 0, f"record run failed rc={p.returncode}"
assert sent, "never saw interactive replay prompt"
PY

for pass in 1 2; do
    "$SIM_BIN" run \
        --board ruscv-ref-soc \
        --bootrom "$BOOTROM_BIN" \
        --boot-flash "$WORKDIR/bootflash_replay.bin" \
        --boot-straps 0x4 \
        --cpus 4 --smp-slice 64 \
        --isa rva23s64 --ram-size 128M \
        --console --replay-inputs "$REPLAY_LOG" \
        --max-cycles 4000000000 < /dev/null > "$WORKDIR/replay_pass${pass}.log"
    cmp "$WORKDIR/replay_rec.log" "$WORKDIR/replay_pass${pass}.log"
done

grep -q "REPLAY-OK" "$WORKDIR/replay_rec.log"
grep -q "0x00000001" "$WORKDIR/replay_rec.log"
grep -q "ruscv_ref_dma: SELFTEST PASS" "$WORKDIR/replay_rec.log"
grep -q "ruscv-ref-dma" "$WORKDIR/replay_rec.log"
grep -q "Status:     SUCCESS" "$WORKDIR/replay_rec.log"
REC_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/replay_rec.log" | awk '{print $2}')"
EVENTS_COUNT="$(python3 -c 'import pathlib, sys; print(sum(1 for l in pathlib.Path(sys.argv[1]).read_text().splitlines() if "\"event\"" in l))' "$REPLAY_LOG")"
echo "    PASS: record == replay1 == replay2 (byte-identical, $REC_CYCLES turns, $EVENTS_COUNT recorded UART RX events)"

# Preserve last verified logs under target/ref-soc/ for documentation inspection.
cp -f "$WORKDIR/ref_soc_lifecycle.log" "$BUILD_DIR/out/last-lifecycle.log"
cp -f "$WORKDIR/replay_rec.log" "$BUILD_DIR/out/last-replay.log"
echo "==> ALL RUSCV-REF-SOC M8-B CHECKS PASSED"
