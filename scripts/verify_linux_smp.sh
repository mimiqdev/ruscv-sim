#!/usr/bin/env bash
# Milestone 7-C end-to-end 4-hart SMP real-OS verification for ruscv-sim:
#   1. OpenSBI v1.9 fw_dynamic.bin 4-hart handoff (`--cpus 4 --fw-dynamic-info`)
#   2. 4-hart Alpine linux-lts-6.12.120-r0 (`--isa rva23s64 --cpus 4`):
#      - /proc/cpuinfo confirms Harts 0..3 online with `mmu : sv57`
#      - /proc/interrupts shows non-zero per-CPU timer & IPI counts on Harts 0..3
#      - PLIC external IRQ (`virtio0`) delivery & `/proc/irq/<irq>/smp_affinity`
#        migration onto secondary CPUs (verifying counts increment on CPU1 & CPU2)
#      - Parallel multi-process userspace stress (subshells, pipes, concurrent
#        RVV 1.0 context switches across CPUs, and virtio-blk ext4 R/W/fsync)
#      - Linux CPU hotplug offline/online via OpenSBI HSM (cpu1, cpu2, cpu3)
#      - Clean syscon-poweroff (exit code 0)
#   3. Deterministic 4-hart interactive input record & replay across repeated runs
#      (bit-identical stdout, exit code, and cycle count)
#
# Reuses exact already-pinned artifacts in RUSCV_LINUX_BOOT_CACHE (no pin changes).
# All temporary work stays inside TMPDIR (defaults to target/tmp, never /tmp).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE_DIR="${RUSCV_LINUX_BOOT_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-boot}"
export TMPDIR="${TMPDIR:-$REPO_ROOT/target/tmp}"
mkdir -p "$TMPDIR" "$CACHE_DIR"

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
else
    echo "error: mkfs.ext4 is required for SMP ext4 + virtio-blk affinity verification" >&2
    exit 1
fi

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
    echo "error: need llvm-mc + llvm-objcopy or riscv64-{linux-gnu,unknown-elf}-{as,ld,objcopy}" >&2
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

OPENSBI_TAR="$CACHE_DIR/opensbi-1.9-rv-bin.tar.xz"
BUSYBOX_APK="$CACHE_DIR/busybox-static-1.37.0-r15.apk"
LINUX_APK="$CACHE_DIR/linux-lts-6.12.120-r0.apk"

fetch_verified "$OPENSBI_URL" "$OPENSBI_TAR" "$OPENSBI_SHA"
fetch_verified "$BUSYBOX_URL" "$BUSYBOX_APK" "$BUSYBOX_SHA"
fetch_verified "$LINUX_URL" "$LINUX_APK" "$LINUX_SHA"

WORKDIR="$(mktemp -d "$TMPDIR/ruscv-smp.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "==> Extracting pinned OpenSBI v1.9, Alpine linux-lts-6.12.120-r0, and BusyBox"
tar -xf "$OPENSBI_TAR" -C "$WORKDIR"
FW_JUMP="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_jump.bin"
FW_DYNAMIC="$WORKDIR/opensbi-1.9-rv-bin/share/opensbi/lp64/generic/firmware/fw_dynamic.bin"

mkdir -p "$WORKDIR/busybox_pkg" "$WORKDIR/linux_pkg"
tar -xzf "$BUSYBOX_APK" -C "$WORKDIR/busybox_pkg" 2>/dev/null || true
tar -xzf "$LINUX_APK" -C "$WORKDIR/linux_pkg" 2>/dev/null || true
BUSYBOX_BIN="$WORKDIR/busybox_pkg/bin/busybox.static"
gzip -dc "$WORKDIR/linux_pkg/boot/vmlinuz-lts" > "$WORKDIR/Image"
MODBASE="$(echo "$WORKDIR"/linux_pkg/lib/modules/*/kernel/drivers)"

# Reuse exact rvv_user_test.s from scripts/verify_linux_boot.sh.
python3 - "$REPO_ROOT/scripts/verify_linux_boot.sh" "$WORKDIR/rvv_user_test.s" <<'PY'
import pathlib, re, sys
text = pathlib.Path(sys.argv[1]).read_text()
m = re.search(r"cat > \"\$WORKDIR/rvv_user_test\.s\" <<'ASM'\n(.*?)\nASM\n", text, re.S)
assert m, "could not locate rvv_user_test.s in verify_linux_boot.sh"
pathlib.Path(sys.argv[2]).write_text(m.group(1) + "\n")
PY

if [ "$RVV_ASM_MODE" = "llvm" ]; then
    llvm-mc --triple=riscv64 --mattr=+a,+v,+m,+f,+d,-c --filetype=obj \
        "$WORKDIR/rvv_user_test.s" -o "$WORKDIR/rvv_user_test.o"
    llvm-objcopy -O binary -j .text "$WORKDIR/rvv_user_test.o" "$WORKDIR/rvv_user_test.bin"
else
    "${RISCV_PREFIX}as" -march=rv64imafdv -mno-relax "$WORKDIR/rvv_user_test.s" -o "$WORKDIR/rvv_user_test.o"
    "${RISCV_PREFIX}ld" -Ttext=0x10000 "$WORKDIR/rvv_user_test.o" -o "$WORKDIR/rvv_user_test.linked"
    "${RISCV_PREFIX}objcopy" -O binary -j .text "$WORKDIR/rvv_user_test.linked" "$WORKDIR/rvv_user_test.bin"
fi

python3 - "$WORKDIR/rvv_user_test.bin" "$WORKDIR/rvv_user_test" <<'PY'
import pathlib, struct, sys
payload = pathlib.Path(sys.argv[1]).read_bytes()
ehdr = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01" + b"\x00" * 9, 2, 243, 1, 0x10000, 64, 0, 4, 64, 56, 1, 0, 0, 0)
phdr = struct.pack("<IIQQQQQQ", 1, 7, 0x1000, 0x10000, 0x10000, len(payload), len(payload) + 4096, 0x1000)
pathlib.Path(sys.argv[2]).write_bytes(ehdr + phdr + b"\x00" * (0x1000 - len(ehdr) - len(phdr)) + payload)
PY
chmod +x "$WORKDIR/rvv_user_test"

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
rep = (
    needle
    + f'\n\t\tlinux,initrd-start = <0x0 {start}>;'
    + f'\n\t\tlinux,initrd-end = <0x0 {end}>;'
)
assert needle in text
p.write_text(text.replace(needle, rep, 1))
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
    local init_script="$1" out_cpio="$2" extra_bin="${3:-}"
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod ls cat dd sync uname dmesg poweroff echo head mkdir sleep true grep awk wc sed tr cut; do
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

now_ns() {
    python3 -c 'import time; print(time.monotonic_ns())'
}

format_timing() {
    python3 - "$1" "$2" "$3" <<'PY'
import sys
cycles, t0, t1 = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
elapsed = max((t1 - t0) / 1e9, 1e-6)
print(f"{cycles} turns in {elapsed:.2f}s ({cycles / elapsed / 1e6:.2f}M turns/s)")
PY
}

# ---------------------------------------------------------------------------
# 1. OpenSBI v1.9 fw_dynamic.bin 4-hart handoff (`--cpus 4 --fw-dynamic-info`)
# ---------------------------------------------------------------------------
echo "==> [1/3] OpenSBI v1.9 fw_dynamic.bin 4-hart handoff"
python3 - "$WORKDIR/tiny_shutdown.bin" <<'PY'
import pathlib, struct, sys
insns = [
    0x535258b7,  # lui a7, 0x53525
    0x35488893,  # addi a7, a7, 0x354 (SRST)
    0x00000813,  # addi a6, x0, 0
    0x00000513,  # addi a0, x0, 0
    0x00000593,  # addi a1, x0, 0
    0x00000073,  # ecall
]
pathlib.Path(sys.argv[1]).write_bytes(b"".join(struct.pack("<I", i) for i in insns))
PY
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu.dts" "$WORKDIR/opensbi_4cpu.dtb"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_DYNAMIC" --cpus 4 --isa rva23s64 --ram-size 128M \
    --dtb "$WORKDIR/opensbi_4cpu.dtb" \
    --kernel "$WORKDIR/tiny_shutdown.bin" --fw-dynamic-info \
    --console --max-cycles 50000000 < /dev/null > "$WORKDIR/opensbi_fwdyn.log"
T1="$(now_ns)"

grep -q "OpenSBI v1.9" "$WORKDIR/opensbi_fwdyn.log"
grep -q "Platform HART Count         : 4" "$WORKDIR/opensbi_fwdyn.log"
grep -q "Status:     SUCCESS" "$WORKDIR/opensbi_fwdyn.log"
FWDYN_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/opensbi_fwdyn.log" | awk '{print $2}')"
echo "    PASS: fw_dynamic.bin 4-hart handoff ($(format_timing "$FWDYN_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 2. Full 4-hart Alpine linux-lts-6.12.120-r0 SMP + affinity + stress + hotplug
# ---------------------------------------------------------------------------
echo "==> [2/3] 4-hart Alpine Linux 6.12.120 SMP (fw_jump + affinity + RVV + ext4 + hotplug)"
INITRD_START="0x85000000"
dd if=/dev/zero of="$WORKDIR/smp_ext4.img" bs=1M count=4 2>/dev/null
"$MKFS_EXT4" -q -F "$WORKDIR/smp_ext4.img"

cat > "$WORKDIR/init_smp.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev

echo "=== RUSCV-SMP-READY ==="
uname -a
echo "=== CPUINFO-BEGIN ==="
cat /proc/cpuinfo
echo "=== CPUINFO-END ==="

insmod /lib/modules/virtio_ring.ko
insmod /lib/modules/virtio.ko
insmod /lib/modules/virtio_mmio.ko
insmod /lib/modules/virtio_blk.ko
mount -t ext4 /dev/vda /mnt

echo "=== IRQ-BEFORE ==="
cat /proc/interrupts

VBLK_IRQ="$(awk '/virtio0/ {sub(":", "", $1); print $1}' /proc/interrupts)"
echo "VBLK_IRQ=$VBLK_IRQ"

# Migrate virtio0 PLIC IRQ onto CPU 1 (mask 0x2) and perform ext4 write/fsync/read
echo 2 > "/proc/irq/$VBLK_IRQ/smp_affinity"
echo "SMP_AFFINITY_CPU1=$(cat /proc/irq/$VBLK_IRQ/smp_affinity)"
dd if=/dev/zero of=/mnt/cpu1_io.bin bs=4096 count=16 conv=fsync 2>/dev/null
echo "cpu1-ext4-ok" > /mnt/cpu1_marker
sync
dd if=/mnt/cpu1_io.bin of=/dev/null bs=4096 count=16 2>/dev/null
echo "=== IRQ-AFTER-CPU1 ==="
cat /proc/interrupts

# Migrate virtio0 PLIC IRQ onto CPU 2 (mask 0x4) and perform ext4 write/fsync/read
echo 4 > "/proc/irq/$VBLK_IRQ/smp_affinity"
echo "SMP_AFFINITY_CPU2=$(cat /proc/irq/$VBLK_IRQ/smp_affinity)"
dd if=/dev/zero of=/mnt/cpu2_io.bin bs=4096 count=16 conv=fsync 2>/dev/null
echo "cpu2-ext4-ok" > /mnt/cpu2_marker
sync
dd if=/mnt/cpu2_io.bin of=/dev/null bs=4096 count=16 2>/dev/null
echo "=== IRQ-AFTER-CPU2 ==="
cat /proc/interrupts

echo "EXT4-CHECK:$(cat /mnt/cpu1_marker):$(cat /mnt/cpu2_marker)"
umount /mnt

# Parallel multi-process userspace stress (pipes, subshells, concurrent RVV)
echo "=== PARALLEL-STRESS-BEGIN ==="
pipe_worker() {
    id="$1"
    seq_sum="$( (i=1; sum=0; while [ "$i" -le 40 ]; do sum=$((sum + i)); i=$((i + 1)); done; echo "$sum") | cat )"
    echo "WORKER_${id}_SUM=$seq_sum"
}
pipe_worker 0 > /tmp/w0.out & p0=$!
pipe_worker 1 > /tmp/w1.out & p1=$!
pipe_worker 2 > /tmp/w2.out & p2=$!
pipe_worker 3 > /tmp/w3.out & p3=$!
/bin/rvv_user_test > /tmp/rvv0.out & r0=$!
/bin/rvv_user_test > /tmp/rvv1.out & r1=$!
wait $p0; rc0=$?
wait $p1; rc1=$?
wait $p2; rc2=$?
wait $p3; rc3=$?
wait $r0; rrc0=$?
wait $r1; rrc1=$?
cat /tmp/w0.out /tmp/w1.out /tmp/w2.out /tmp/w3.out
echo "=== RVV0 ==="
cat /tmp/rvv0.out
echo "=== RVV1 ==="
cat /tmp/rvv1.out
echo "PARALLEL_RC=$rc0:$rc1:$rc2:$rc3:$rrc0:$rrc1"

# CPU hotplug offline/online via OpenSBI HSM (hart_stop / hart_start)
echo "=== HOTPLUG-BEGIN ==="
for cpu in 1 2 3; do
    echo 0 > "/sys/devices/system/cpu/cpu${cpu}/online"
    off_state="$(cat /sys/devices/system/cpu/cpu${cpu}/online)"
    echo "CPU${cpu}_OFFLINE=$off_state"
    echo 1 > "/sys/devices/system/cpu/cpu${cpu}/online"
    on_state="$(cat /sys/devices/system/cpu/cpu${cpu}/online)"
    echo "CPU${cpu}_ONLINE=$on_state"
done

echo "=== IRQ-FINAL ==="
cat /proc/interrupts
echo "=== RUSCV-SMP-DONE ==="
poweroff -f
EOF

build_initramfs "$WORKDIR/init_smp.sh" "$WORKDIR/initramfs_smp.cpio.gz" "$WORKDIR/rvv_user_test"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu.dts" "$WORKDIR/linux_4cpu.dtb" "$INITRD_START" "$WORKDIR/initramfs_smp.cpio.gz"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --cpus 4 --isa rva23s64 --ram-size 128M \
    --dtb "$WORKDIR/linux_4cpu.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_smp.cpio.gz" --initrd-addr "$INITRD_START" \
    --disk "$WORKDIR/smp_ext4.img" --console \
    --max-cycles 6000000000 < /dev/null > "$WORKDIR/linux_smp.log"
T1="$(now_ns)"

python3 - "$WORKDIR/linux_smp.log" <<'PY'
import pathlib, re, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

text = pathlib.Path(sys.argv[1]).read_text(errors="replace").replace("\r", "")
lines = text.splitlines()

require("=== RUSCV-SMP-READY ===" in lines, "missing SMP ready marker")
require("=== RUSCV-SMP-DONE ===" in lines, "missing SMP done marker")
require("Status:     SUCCESS" in lines, "simulator did not exit with Status: SUCCESS")
require("EXT4-CHECK:cpu1-ext4-ok:cpu2-ext4-ok" in lines, "ext4 check failed")
require("PARALLEL_RC=0:0:0:0:0:0" in lines, "parallel stress workers/RVV failed")
for i in range(4):
    require(f"WORKER_{i}_SUM=820" in lines, f"worker {i} pipe sum mismatch")
for cpu in (1, 2, 3):
    require(f"CPU{cpu}_OFFLINE=0" in lines, f"cpu{cpu} failed to offline")
    require(f"CPU{cpu}_ONLINE=1" in lines, f"cpu{cpu} failed to come back online")

# Check /proc/cpuinfo has Harts 0..3 with mmu : sv57
c0 = lines.index("=== CPUINFO-BEGIN ===")
c1 = lines.index("=== CPUINFO-END ===")
cpuinfo = "\n".join(lines[c0:c1])
procs = re.findall(r"^processor\s*:\s*(\d+)$", cpuinfo, re.M)
mmus = re.findall(r"^mmu\s*:\s*(\S+)$", cpuinfo, re.M)
require(procs == ["0", "1", "2", "3"], f"expected 4 processors 0..3, got {procs}")
require(mmus == ["sv57"] * 4, f"expected sv57 on all 4 CPUs, got {mmus}")

# Check both concurrent RVV runs passed
for tag in ("=== RVV0 ===", "=== RVV1 ==="):
    idx = lines.index(tag)
    block = lines[idx:idx + 8]
    require("VLENB=16" in block, f"{tag} missing VLENB=16: {block}")
    require("COMPUTE=PASS INT=138 FP=42300000" in block, f"{tag} compute failed: {block}")
    require(any(l.startswith("CTX_SWITCH=PASS:") for l in block), f"{tag} ctx switch failed: {block}")
    require("SIG_RVV=PASS" in block, f"{tag} sig restore failed: {block}")

def parse_irqs(start_marker: str, end_prefix: str | None) -> dict[str, list[int]]:
    s = lines.index(start_marker) + 1
    if end_prefix is None:
        e = len(lines)
    else:
        e = next(i for i in range(s, len(lines)) if lines[i].startswith(end_prefix))
    out: dict[str, list[int]] = {}
    for l in lines[s:e]:
        if re.match(r"^\s*(\d+|IPI\d+):", l):
            parts = l.split()
            counts = [int(x) for x in parts[1:5]]
            out[l.strip()] = counts
    return out

irq_before = parse_irqs("=== IRQ-BEFORE ===", "VBLK_IRQ=")
irq_cpu1 = parse_irqs("=== IRQ-AFTER-CPU1 ===", "SMP_AFFINITY_CPU2=")
irq_cpu2 = parse_irqs("=== IRQ-AFTER-CPU2 ===", "EXT4-CHECK:")
irq_final = parse_irqs("=== IRQ-FINAL ===", "=== RUSCV-SMP-DONE ===")

def find_row(table: dict[str, list[int]], needle: str) -> list[int]:
    for k, v in table.items():
        if needle in k:
            return v
    raise SystemExit(f"ERROR: IRQ row matching {needle!r} not found in {list(table)}")

vblk_before = find_row(irq_before, "virtio0")
vblk_cpu1 = find_row(irq_cpu1, "virtio0")
vblk_cpu2 = find_row(irq_cpu2, "virtio0")
require(
    vblk_cpu1[1] > vblk_before[1],
    f"virtio0 IRQ did not increment on CPU1 after smp_affinity=2: before={vblk_before} after={vblk_cpu1}",
)
require(
    vblk_cpu2[2] > vblk_cpu1[2],
    f"virtio0 IRQ did not increment on CPU2 after smp_affinity=4: before={vblk_cpu1} after={vblk_cpu2}",
)

timer_final = find_row(irq_final, "riscv-timer")
require(all(c > 0 for c in timer_final), f"expected non-zero riscv-timer on all 4 CPUs: {timer_final}")
ipi_resched = find_row(irq_final, "Rescheduling interrupts")
ipi_call = find_row(irq_final, "Function call interrupts")
require(
    all(a + b > 0 for a, b in zip(ipi_resched, ipi_call)),
    f"expected non-zero IPIs across all 4 CPUs: resched={ipi_resched} call={ipi_call}",
)
print(f"    /proc/cpuinfo: processors={procs} mmu={mmus}")
print(f"    riscv-timer:   {timer_final}")
print(f"    IPI resched:   {ipi_resched}")
print(f"    IPI call:      {ipi_call}")
print(f"    virtio0 bef:   {vblk_before}")
print(f"    virtio0 cpu1:  {vblk_cpu1}")
print(f"    virtio0 cpu2:  {vblk_cpu2}")
PY

SMP_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/linux_smp.log" | awk '{print $2}')"
echo "    PASS: 4-hart Linux 6.12.120 SMP ($(format_timing "$SMP_CYCLES" "$T0" "$T1"))"

# ---------------------------------------------------------------------------
# 3. Deterministic 4-hart interactive input record & replay (bit-identical x2)
# ---------------------------------------------------------------------------
echo "==> [3/3] Deterministic 4-hart interactive record & replay parity"
cat > "$WORKDIR/init_replay.sh" <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "=== SMP-REPLAY-PROMPT ==="
read -r CMD
echo "GOT:[$CMD]"
eval "$CMD"
poweroff -f
EOF
build_initramfs "$WORKDIR/init_replay.sh" "$WORKDIR/initramfs_replay.cpio.gz"
compile_dtb "$REPO_ROOT/docs/platforms/ruscv-virt-4cpu.dts" "$WORKDIR/replay_4cpu.dtb" "$INITRD_START" "$WORKDIR/initramfs_replay.cpio.gz"

REPLAY_LOG="$WORKDIR/smp_inputs.jsonl"
python3 - "$SIM_BIN" "$FW_JUMP" "$WORKDIR/replay_4cpu.dtb" "$WORKDIR/Image" "$WORKDIR/initramfs_replay.cpio.gz" "$INITRD_START" "$REPLAY_LOG" "$WORKDIR/replay_rec.log" <<'PY'
import pathlib, subprocess, sys
sim_bin, fw_jump, dtb, kernel, initrd, initrd_start, rec_path, log_path = sys.argv[1:]
cmd = [
    sim_bin, "run",
    "--raw", fw_jump,
    "--cpus", "4", "--smp-slice", "64",
    "--isa", "rva23s64", "--ram-size", "128M",
    "--dtb", dtb, "--dtb-addr", "0x87000000",
    "--kernel", kernel,
    "--initrd", initrd, "--initrd-addr", initrd_start,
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
    if not sent and b"=== SMP-REPLAY-PROMPT ===" in buf:
        p.stdin.write(b"echo REPLAY-OK && grep -c '^processor' /proc/cpuinfo\n")
        p.stdin.flush()
        sent = True
p.wait()
pathlib.Path(log_path).write_bytes(bytes(buf))
assert p.returncode == 0, f"record run failed rc={p.returncode}"
assert sent, "never saw interactive replay prompt"
PY

for pass in 1 2; do
    "$SIM_BIN" run \
        --raw "$FW_JUMP" --cpus 4 --smp-slice 64 \
        --isa rva23s64 --ram-size 128M \
        --dtb "$WORKDIR/replay_4cpu.dtb" --dtb-addr 0x87000000 \
        --kernel "$WORKDIR/Image" \
        --initrd "$WORKDIR/initramfs_replay.cpio.gz" --initrd-addr "$INITRD_START" \
        --console --replay-inputs "$REPLAY_LOG" \
        --max-cycles 4000000000 < /dev/null > "$WORKDIR/replay_pass${pass}.log"
    cmp "$WORKDIR/replay_rec.log" "$WORKDIR/replay_pass${pass}.log"
done

grep -q "REPLAY-OK" "$WORKDIR/replay_rec.log"
grep -q "Status:     SUCCESS" "$WORKDIR/replay_rec.log"
REC_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/replay_rec.log" | awk '{print $2}')"
EVENTS_COUNT="$(python3 -c 'import pathlib, sys; print(sum(1 for l in pathlib.Path(sys.argv[1]).read_text().splitlines() if "\"event\"" in l))' "$REPLAY_LOG")"
echo "    PASS: 4-hart record == replay1 == replay2 (byte-identical, $REC_CYCLES turns, $EVENTS_COUNT recorded UART RX events)"
echo "==> ALL 4-HART LINUX SMP CHECKS PASSED"
