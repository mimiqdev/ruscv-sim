#!/usr/bin/env bash
# Shared helpers sourced by scripts/verify_*.sh.

resolve_sim_bin() {
    local repo_root="$1"
    if [ -n "${RUSCV_SIM_BIN:-}" ]; then
        printf '%s\n' "$RUSCV_SIM_BIN"
        return 0
    fi
    echo "==> Building release ruscv-sim binary" >&2
    cargo build --manifest-path "$repo_root/Cargo.toml" --release --bin ruscv-sim --message-format=json \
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
}

fetch_verified() {
    local url="$1"
    local dst="$2"
    local expected_sha="$3"
    local on_mismatch="${4:-redownload}"
    if [ -f "$dst" ]; then
        local actual
        actual="$(sha256sum "$dst" | awk '{print $1}')"
        if [ "$actual" = "$expected_sha" ]; then
            return 0
        fi
        if [ "$on_mismatch" = "fail" ]; then
            echo "error: cached $dst checksum mismatch ($actual != $expected_sha)" >&2
            exit 1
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

run_dtc() {
    local src_dts="$1"
    local out_dtb="$2"
    local label="${3:-$src_dts}"
    local dtc_err=""
    local dtc_rc=0
    dtc_err="$(dtc -I dts -O dtb -o "$out_dtb" "$src_dts" 2>&1)" || dtc_rc=$?
    if [ "$dtc_rc" -ne 0 ] || [ -n "$dtc_err" ]; then
        echo "error: dtc failed or emitted warnings for $label (exit $dtc_rc):" >&2
        if [ -n "$dtc_err" ]; then
            echo "$dtc_err" >&2
        fi
        if [ "$dtc_rc" -ne 0 ]; then
            return "$dtc_rc"
        fi
        return 1
    fi
}

compile_dtb() {
    local workdir="$1"
    local src_dts="$2"
    local out_dtb="$3"
    local initrd_start="${4:-}"
    local initrd_file="${5:-}"
    local tmp_dts="$workdir/$(basename "$out_dtb").dts"
    cp "$src_dts" "$tmp_dts"
    if [ -n "$initrd_start" ] && [ -n "$initrd_file" ]; then
        local size end_hex
        size="$(stat -c %s "$initrd_file")"
        end_hex="$(printf "0x%x" $((initrd_start + size)))"
        python3 -E - "$tmp_dts" "$initrd_start" "$end_hex" <<'PY'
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
    run_dtc "$tmp_dts" "$out_dtb" "$src_dts"
}
