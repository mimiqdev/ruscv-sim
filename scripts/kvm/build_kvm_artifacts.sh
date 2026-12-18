#!/usr/bin/env bash
# Reproducibly fetch (SHA-pinned) and cross-compile Linux 6.12 LTS (`CONFIG_KVM=y`)
# and static `kvmtool` (`lkvm`) for riscv64, caching sources and outputs outside
# the checkout under RUSCV_LINUX_KVM_CACHE.
#
# Also builds static `libfdt.a` directly from the pinned Linux tarball's
# `scripts/dtc/libfdt/` so no Debian multiarch `libfdt-dev:riscv64` package is
# required.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CACHE_DIR="${RUSCV_LINUX_KVM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm}"
CONFIG_FRAG="${REPO_ROOT}/scripts/kvm/linux-6.12-kvm.config"
CROSS_COMPILE="${CROSS_COMPILE:-riscv64-linux-gnu-}"
JOBS="${JOBS:-$(nproc)}"
FORCE_REBUILD=0

while (($# > 0)); do
    case "$1" in
        --force)
            FORCE_REBUILD=1
            shift
            ;;
        -h|--help)
            cat <<'USAGE'
Usage: scripts/kvm/build_kvm_artifacts.sh [--force]

Environment variables:
  RUSCV_LINUX_KVM_CACHE  Cache directory outside checkout
                         (default: ${XDG_CACHE_HOME:-$HOME/.cache}/ruscv-sim/linux-kvm)
  CROSS_COMPILE          riscv64 Linux cross-compiler prefix
                         (default: riscv64-linux-gnu-)
  JOBS                   Parallel make jobs (default: nproc)
USAGE
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

# Pinned upstream sources (fail closed on any mismatch).
LINUX_VER="6.12.120"
LINUX_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${LINUX_VER}.tar.xz"
LINUX_SHA256="00cef364529fbbb19aa0b69b28292af615d60d395caff411c76c753e3292ac24"

KVMTOOL_REPO="https://git.kernel.org/pub/scm/linux/kernel/git/will/kvmtool.git"
KVMTOOL_COMMIT="9d878d91b34fd091339ef2b3f5166ead6dd93593"

for tool in curl git make tar xz sha256sum "${CROSS_COMPILE}gcc" "${CROSS_COMPILE}ar" bc bison flex; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required build tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

CONFIG_SHA="$(sha256sum "$CONFIG_FRAG" | awk '{print $1}')"
BUILD_STAMP="linux=${LINUX_VER}:${LINUX_SHA256} kvmtool=${KVMTOOL_COMMIT} config=${CONFIG_SHA} cc=$("${CROSS_COMPILE}gcc" -dumpversion)"

SRC_DIR="$CACHE_DIR/src"
BUILD_DIR="$CACHE_DIR/build"
OUT_DIR="$CACHE_DIR/out"
STAMP_FILE="$OUT_DIR/build.stamp"

mkdir -p "$SRC_DIR" "$BUILD_DIR" "$OUT_DIR"

if [ "$FORCE_REBUILD" -eq 0 ] \
    && [ -f "$OUT_DIR/Image" ] \
    && [ -x "$OUT_DIR/lkvm" ] \
    && [ -f "$STAMP_FILE" ] \
    && [ "$(cat "$STAMP_FILE")" = "$BUILD_STAMP" ]; then
    echo "==> Using cached KVM artifacts in $OUT_DIR (stamp matches)"
    exit 0
fi

# 1. Fetch & verify Linux 6.12 LTS tarball.
LINUX_TAR="$SRC_DIR/linux-${LINUX_VER}.tar.xz"
if [ -f "$LINUX_TAR" ]; then
    ACTUAL_SHA="$(sha256sum "$LINUX_TAR" | awk '{print $1}')"
    if [ "$ACTUAL_SHA" != "$LINUX_SHA256" ]; then
        echo "error: cached $LINUX_TAR SHA-256 mismatch ($ACTUAL_SHA != $LINUX_SHA256)" >&2
        exit 1
    fi
else
    echo "==> Downloading linux-${LINUX_VER}.tar.xz"
    TMP_TAR="${LINUX_TAR}.part.$$"
    curl -fsSL -o "$TMP_TAR" "$LINUX_URL"
    ACTUAL_SHA="$(sha256sum "$TMP_TAR" | awk '{print $1}')"
    if [ "$ACTUAL_SHA" != "$LINUX_SHA256" ]; then
        rm -f "$TMP_TAR"
        echo "error: SHA-256 mismatch for $LINUX_URL ($ACTUAL_SHA != $LINUX_SHA256)" >&2
        exit 1
    fi
    mv -f "$TMP_TAR" "$LINUX_TAR"
fi

# 2. Fetch & verify kvmtool at exact 40-char commit SHA.
KVMTOOL_SRC="$SRC_DIR/kvmtool"
if [ -d "$KVMTOOL_SRC/.git" ]; then
    HEAD_SHA="$(git -C "$KVMTOOL_SRC" rev-parse HEAD)"
    if [ "$HEAD_SHA" != "$KVMTOOL_COMMIT" ]; then
        echo "==> Updating kvmtool cache to $KVMTOOL_COMMIT"
        git -C "$KVMTOOL_SRC" fetch --depth 1 origin "$KVMTOOL_COMMIT"
        git -C "$KVMTOOL_SRC" checkout --detach FETCH_HEAD
    fi
else
    echo "==> Fetching kvmtool @ $KVMTOOL_COMMIT"
    rm -rf "$KVMTOOL_SRC"
    git init "$KVMTOOL_SRC"
    git -C "$KVMTOOL_SRC" remote add origin "$KVMTOOL_REPO"
    git -C "$KVMTOOL_SRC" fetch --depth 1 origin "$KVMTOOL_COMMIT"
    git -C "$KVMTOOL_SRC" checkout --detach FETCH_HEAD
fi
ACTUAL_KVMTOOL="$(git -C "$KVMTOOL_SRC" rev-parse HEAD)"
if [ "$ACTUAL_KVMTOOL" != "$KVMTOOL_COMMIT" ]; then
    echo "error: kvmtool HEAD mismatch ($ACTUAL_KVMTOOL != $KVMTOOL_COMMIT)" >&2
    exit 1
fi

# 3. Extract Linux source (fresh build tree).
LINUX_SRC="$BUILD_DIR/linux-${LINUX_VER}"
LINUX_OBJ="$BUILD_DIR/linux-obj"
if [ ! -f "$LINUX_SRC/Makefile" ]; then
    echo "==> Extracting linux-${LINUX_VER}.tar.xz"
    rm -rf "$LINUX_SRC"
    tar -xJf "$LINUX_TAR" -C "$BUILD_DIR"
fi

# 4. Build Linux 6.12 LTS (riscv64) with CONFIG_KVM=y.
echo "==> Configuring Linux ${LINUX_VER} (riscv64 + KVM)"
rm -rf "$LINUX_OBJ"
mkdir -p "$LINUX_OBJ"
KCONFIG_ALLCONFIG="$CONFIG_FRAG" \
    make -C "$LINUX_SRC" O="$LINUX_OBJ" ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" \
    allnoconfig >/dev/null
make -C "$LINUX_SRC" O="$LINUX_OBJ" ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" \
    olddefconfig >/dev/null

# Verify critical config options survived Kconfig resolution.
for opt in \
    CONFIG_KVM=y \
    CONFIG_VIRTUALIZATION=y \
    CONFIG_RISCV_SBI=y \
    CONFIG_SERIAL_8250=y \
    CONFIG_SERIAL_8250_CONSOLE=y \
    CONFIG_SERIAL_OF_PLATFORM=y \
    CONFIG_SIFIVE_PLIC=y \
    CONFIG_RISCV_TIMER=y \
    CONFIG_DEVTMPFS=y \
    CONFIG_BLK_DEV_INITRD=y \
    CONFIG_RD_GZIP=y \
    CONFIG_POWER_RESET_SYSCON_POWEROFF=y \
    CONFIG_NET=y \
    CONFIG_UNIX=y; do
    if ! grep -qx "$opt" "$LINUX_OBJ/.config"; then
        echo "error: resolved kernel .config missing required option: $opt" >&2
        exit 1
    fi
done

echo "==> Building Linux ${LINUX_VER} Image (-j${JOBS})"
make -C "$LINUX_SRC" O="$LINUX_OBJ" ARCH=riscv CROSS_COMPILE="$CROSS_COMPILE" \
    -j"$JOBS" Image

# 5. Build static libfdt.a from pinned Linux scripts/dtc/libfdt/.
echo "==> Building static libfdt.a for riscv64"
LIBFDT_BUILD="$BUILD_DIR/libfdt"
rm -rf "$LIBFDT_BUILD"
mkdir -p "$LIBFDT_BUILD"
cp "$LINUX_SRC"/scripts/dtc/libfdt/*.{c,h} "$LIBFDT_BUILD/"
for f in "$LIBFDT_BUILD"/*.c; do
    "${CROSS_COMPILE}gcc" -O2 -Wall -I"$LIBFDT_BUILD" -c "$f" -o "${f%.c}.o"
done
"${CROSS_COMPILE}ar" rcs "$LIBFDT_BUILD/libfdt.a" "$LIBFDT_BUILD"/*.o

# 6. Build static lkvm (kvmtool) for riscv64.
echo "==> Building static lkvm (kvmtool @ ${KVMTOOL_COMMIT:0:12})"
KVMTOOL_BUILD="$BUILD_DIR/kvmtool"
rm -rf "$KVMTOOL_BUILD"
mkdir -p "$KVMTOOL_BUILD"
git -C "$KVMTOOL_SRC" archive "$KVMTOOL_COMMIT" | tar -x -C "$KVMTOOL_BUILD"
make -C "$KVMTOOL_BUILD" \
    ARCH=riscv \
    CROSS_COMPILE="$CROSS_COMPILE" \
    LIBFDT_DIR="$LIBFDT_BUILD" \
    LDFLAGS="-static" \
    WERROR=0 \
    -j"$JOBS" \
    lkvm

# Verify lkvm is a static RISC-V ELF executable.
file_out="$(file "$KVMTOOL_BUILD/lkvm" 2>/dev/null || true)"
if [ -n "$file_out" ]; then
    echo "    lkvm: $file_out"
fi
if command -v "${CROSS_COMPILE}readelf" >/dev/null 2>&1; then
    if grep -q 'NEEDED' < <("${CROSS_COMPILE}readelf" -d "$KVMTOOL_BUILD/lkvm" 2>/dev/null); then
        echo "error: lkvm is dynamically linked; expected static binary" >&2
        exit 1
    fi
fi

# 7. Install outputs and stamp atomically.
cp "$LINUX_OBJ/arch/riscv/boot/Image" "$OUT_DIR/Image.tmp"
cp "$LINUX_OBJ/.config" "$OUT_DIR/kernel.config"
cp "$KVMTOOL_BUILD/lkvm" "$OUT_DIR/lkvm.tmp"
chmod +x "$OUT_DIR/lkvm.tmp"
mv -f "$OUT_DIR/Image.tmp" "$OUT_DIR/Image"
mv -f "$OUT_DIR/lkvm.tmp" "$OUT_DIR/lkvm"
printf '%s\n' "$BUILD_STAMP" > "$STAMP_FILE"

echo "==> Built KVM artifacts in $OUT_DIR"
ls -lh "$OUT_DIR/Image" "$OUT_DIR/lkvm"
