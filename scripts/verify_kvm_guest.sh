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
VALIDATE_TRACE=""
SELF_TEST=0
AIA_MODE="none"
AIA_GUESTS=""
MAX_CYCLES="${RUSCV_KVM_MAX_CYCLES:-4000000000}"

while (($# > 0)); do
    case "$1" in
        --verify-log)
            VERIFY_LOG="${2:?--verify-log requires a file path}"
            shift 2
            ;;
        --validate-trace)
            VALIDATE_TRACE="${2:?--validate-trace requires a trace file path}"
            shift 2
            ;;
        --keep-log)
            KEEP_LOG="${2:?--keep-log requires a file path}"
            shift 2
            ;;
        --aia)
            AIA_MODE="${2:?--aia requires none or aplic-imsic}"
            shift 2
            ;;
        --aia-guests)
            AIA_GUESTS="${2:?--aia-guests requires a count 0..=7}"
            shift 2
            ;;
        --self-test)
            SELF_TEST=1
            shift
            ;;
        -h|--help)
            cat <<'USAGE'
Usage: scripts/verify_kvm_guest.sh [--aia none|aplic-imsic] [--aia-guests N]
                                  [--verify-log FILE [--validate-trace FILE]]
                                  [--keep-log FILE] [--self-test]

  --aia none          Default: PLIC 1.0.0 host/guest AIA off (unchanged).
  --aia aplic-imsic   Opt-in AIA mode: KVM host on APLIC + IMSIC with hardware
                      guest interrupt files (--aia-guests N, default 1).
                      N=0 is a real negative run the validator must reject.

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

case "$AIA_MODE" in
    none|aplic-imsic) ;;
    *)
        echo "error: --aia must be none or aplic-imsic (got '$AIA_MODE')" >&2
        exit 2
        ;;
esac
if [ "$AIA_MODE" = "aplic-imsic" ] && [ -z "$AIA_GUESTS" ]; then
    AIA_GUESTS=1
fi
if [ -n "$AIA_GUESTS" ]; then
    if ! [[ "$AIA_GUESTS" =~ ^[0-7]$ ]]; then
        echo "error: --aia-guests must be an integer 0..=7 (got '$AIA_GUESTS')" >&2
        exit 2
    fi
    if [ "$AIA_MODE" != "aplic-imsic" ]; then
        echo "error: --aia-guests requires --aia aplic-imsic" >&2
        exit 2
    fi
fi
if [ "$AIA_MODE" = "none" ] && [ -n "$VALIDATE_TRACE" ]; then
    echo "error: --validate-trace requires --aia aplic-imsic" >&2
    exit 2
fi
AIA_GUESTS_EXPECTED="${AIA_GUESTS:-0}"

get_expected_source_stamp() {
    "$REPO_ROOT/scripts/kvm/build_kvm_artifacts.sh" --print-source-stamp
}

get_expected_linux_ver() {
    get_expected_source_stamp | awk -F= '$1=="linux_version"{print $2}'
}

verify_kvm_stamp() {
    local stamp_file="$1"
    local expected_stamp="$2"
    python3 -E - "$stamp_file" "$expected_stamp" <<'PY'
import pathlib, sys

def parse_kv(text: str, label: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if "=" not in line:
            raise SystemExit(f"ERROR: malformed line in {label}: {raw!r}")
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if not key or not val:
            raise SystemExit(f"ERROR: empty key/value in {label}: {raw!r}")
        if key in out:
            raise SystemExit(f"ERROR: duplicate key {key!r} in {label}")
        out[key] = val
    return out

stamp_path = pathlib.Path(sys.argv[1])
if not stamp_path.is_file():
    raise SystemExit(f"ERROR: missing build stamp: {stamp_path}")

expected = parse_kv(sys.argv[2], "expected source stamp")
actual = parse_kv(stamp_path.read_text(errors="replace"), str(stamp_path))

required_keys = {"linux_version", "linux_sha256", "kvmtool_sha", "config_sha256"}
allowed_keys = required_keys | {"compiler_version"}

if set(expected.keys()) != required_keys:
    raise SystemExit(f"ERROR: unexpected expected stamp keys: {sorted(expected.keys())}")

unknown = sorted(set(actual.keys()) - allowed_keys)
if unknown:
    raise SystemExit(f"ERROR: unknown keys in {stamp_path}: {unknown}")

missing = sorted(required_keys - set(actual.keys()))
if missing:
    raise SystemExit(f"ERROR: missing keys in {stamp_path}: {missing}")

for key in sorted(required_keys):
    if actual[key] != expected[key]:
        raise SystemExit(
            f"ERROR: stale build stamp for {key}: cached {actual[key]!r} != expected {expected[key]!r}"
        )
PY
}

run_log_verifier() {
    local mode="$1"
    local arg="$2"
    local aia_mode="${3:-none}"
    local aia_guests="${4:-0}"
    local trace_path="${5:-}"
    local expected_linux_ver
    expected_linux_ver="$(get_expected_linux_ver)"
    if [ -z "$expected_linux_ver" ]; then
        echo "error: failed to read expected linux_version from build_kvm_artifacts.sh --print-source-stamp" >&2
        exit 1
    fi
    python3 -E - "$mode" "$arg" "$expected_linux_ver" "$aia_mode" "$aia_guests" "$trace_path" <<'PY'
import json, pathlib, re, shlex, sys

class VerifyError(Exception):
    pass

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise VerifyError(msg)

def verify_aia_trace(trace_path: str | None, aia_guests: int) -> tuple[int, int, int, int]:
    require(aia_guests >= 1, f"AIA KVM guest-file count {aia_guests} is not a hardware guest-file configuration (need 1..=7; 0 is KVM software/swfile fallback)")
    require(bool(trace_path), "AIA KVM validation requires --validate-trace <trace.jsonl>")
    path = pathlib.Path(trace_path)
    require(path.is_file(), f"trace file not found: {trace_path}")
    recs: list[dict] = []
    last_seq = -1
    for lineno, raw in enumerate(path.read_text(errors="replace").splitlines(), 1):
        if not raw.strip():
            continue
        try:
            rec = json.loads(raw)
        except ValueError as exc:
            raise VerifyError(f"invalid JSON in trace line {lineno}: {exc}") from exc
        require(isinstance(rec, dict), f"trace line {lineno} is not an object")
        seq = rec.get("seq")
        require(isinstance(seq, int) and seq > last_seq, f"trace seq not strictly increasing at line {lineno}")
        last_seq = seq
        recs.append(rec)
    require(bool(recs), "MMIO trace is empty")
    uart = []
    for r in recs:
        if (
            r.get("device") == "uart16550"
            and r.get("access") == "Write"
            and r.get("offset") == "0x0"
            and r.get("width") == 1
            and r.get("status") == "Ok"
        ):
            uart.append((r["seq"], int(str(r["value"]), 16) & 0xFF))
    stream = bytes(b for _, b in uart)
    launch_marker = b"=== LAUNCHING-LKVM ==="
    ready_marker = b"=== RUSCV-KVM-GUEST-READY ==="
    exit_marker = b"LKVM-EXIT-RC:"
    for marker in (launch_marker, ready_marker, exit_marker):
        require(
            stream.count(marker) == 1,
            f"expected exactly one {marker!r} UART marker in trace, got {stream.count(marker)}",
        )
    launch_seq = uart[stream.index(launch_marker) + len(launch_marker) - 1][0]
    ready_seq = uart[stream.index(ready_marker) + len(ready_marker) - 1][0]
    exit_seq = uart[stream.index(exit_marker)][0]
    require(launch_seq < ready_seq < exit_seq, "guest launch/ready/exit UART markers out of order in trace")
    guest_file_writes = 0
    after_ready_writes = 0
    for r in recs:
        if r.get("device") != "imsic-s" or r.get("access") != "Write":
            continue
        try:
            paddr = int(str(r.get("paddr")), 16)
        except ValueError:
            continue
        if not (0x2800_0000 <= paddr < 0x2800_8000):
            continue
        off = paddr - 0x2800_0000
        page = off // 0x1000
        if page == 0:
            continue  # S-level supervisor file, not a guest interrupt file
        require(
            r.get("status") == "Ok" and r.get("width") == 4 and r.get("offset") == "0x0",
            f"guest IMSIC file page access is not a successful 32-bit seteipnum_le write: {r}",
        )
        if page > aia_guests:
            continue  # ignored write to an unimplemented guest-file page
        value = int(str(r.get("value")), 16)
        require(1 <= value <= 255, f"guest file MSI identity out of range: {r}")
        require(
            r.get("hart_id") == 0 and r.get("privilege") == "Supervisor" and isinstance(r.get("pc"), str),
            f"guest file MSI write missing Hart-origin supervisor/pc provenance: {r}",
        )
        seq = r["seq"]
        require(
            launch_seq < seq < exit_seq,
            f"guest file page MSI write occurred outside the guest run (launch seq={launch_seq}, exit seq={exit_seq}): {r}",
        )
        guest_file_writes += 1
        if seq > ready_seq:
            after_ready_writes += 1
    require(
        guest_file_writes >= 1,
        "trace has no successful MSI writes to an implemented guest interrupt-file page (KVM software/swfile fallback or missing hardware guest file)",
    )
    require(
        after_ready_writes >= 1,
        "trace has no guest interrupt-file MSI write after the guest-ready console marker",
    )
    return (len(recs), guest_file_writes, after_ready_writes, launch_seq)

def verify_lines(
    lines: list[str],
    expected_linux_ver: str,
    aia_mode: str = "none",
    aia_guests: int = 0,
    trace_path: str | None = None,
) -> list[str]:
    def find_unique_index(pred, msg: str, start: int = 0, end: int | None = None) -> int:
        if end is None:
            end = len(lines)
        matches = [i for i in range(start, end) if pred(lines[i])]
        require(len(matches) == 1, f"{msg} (expected exactly 1 match, got {len(matches)})")
        return matches[0]

    def find_unique_exact(text: str, msg: str, start: int = 0, end: int | None = None) -> int:
        return find_unique_index(lambda l: l == text, msg, start, end)

    linux_banner_re = re.compile(rf"^Linux version {re.escape(expected_linux_ver)}\b")

    # Reject explicit contradiction / failure markers anywhere in the transcript.
    require(
        not any(re.search(r"\bStatus:\s+FAILED\b", l) for l in lines),
        "found contradictory 'Status: FAILED' marker in log",
    )
    require(
        not any("HOST-DEV-KVM:MISSING" in l for l in lines),
        "found contradictory 'HOST-DEV-KVM:MISSING' marker in log",
    )
    require(
        not any(re.search(r"Kernel panic", l, re.IGNORECASE) for l in lines),
        "found 'Kernel panic' in log",
    )

    # 1. OpenSBI + H extension visible to host (unique).
    opensbi_idx = find_unique_index(
        lambda l: "OpenSBI v1.9" in l,
        "missing or duplicate OpenSBI v1.9 banner",
    )
    boot_isa_idx = find_unique_index(
        lambda l: l.startswith("Boot HART Base ISA"),
        "missing or duplicate OpenSBI Boot HART Base ISA line",
    )
    base_isa_raw = lines[boot_isa_idx].split(":", 1)[1].strip() if ":" in lines[boot_isa_idx] else ""
    base_isa = base_isa_raw.split("_")[0]
    require("h" in base_isa, f"host Boot HART Base ISA missing H: {lines[boot_isa_idx]}")

    # 2. Host kernel boot & KVM initialization with hypervisor extension.
    kvm_init_idx = find_unique_index(
        lambda l: bool(re.search(r"kvm \[\d+\]: hypervisor extension available", l)),
        "missing or duplicate host KVM 'hypervisor extension available' log line",
    )
    gstage_idx = find_unique_index(
        lambda l: bool(re.search(r"kvm \[\d+\]: using Sv\d+x4 G-stage page table format", l)),
        "missing or duplicate host KVM G-stage page table format log line",
    )
    vmid_idx = find_unique_index(
        lambda l: bool(re.search(r"kvm \[\d+\]: VMID \d+ bits available", l)),
        "missing or duplicate host KVM VMID log line",
    )
    host_ready_idx = find_unique_exact(
        "=== RUSCV-KVM-HOST-READY ===",
        "missing or duplicate === RUSCV-KVM-HOST-READY === marker",
    )
    dev_kvm_idx = find_unique_exact(
        "HOST-DEV-KVM:OK",
        "missing or duplicate HOST-DEV-KVM:OK marker",
    )
    launch_idx = find_unique_exact(
        "=== LAUNCHING-LKVM ===",
        "missing or duplicate === LAUNCHING-LKVM === marker",
    )
    lkvm_cmd_idx = find_unique_index(
        lambda l: bool(re.match(r"^\s*Info:\s*#\s*lkvm run\b", l)),
        "missing or duplicate lkvm run launch banner",
    )
    cmd_match = re.match(r"^\s*Info:\s*#\s*(lkvm\s+run(?:\s+.*)?)$", lines[lkvm_cmd_idx])
    require(bool(cmd_match), f"malformed lkvm run launch banner: {lines[lkvm_cmd_idx]!r}")
    try:
        lkvm_tokens = shlex.split(cmd_match.group(1))
    except ValueError as exc:
        raise VerifyError(f"failed to parse lkvm run command line: {exc}") from exc
    require(
        len(lkvm_tokens) >= 2 and lkvm_tokens[0] == "lkvm" and lkvm_tokens[1] == "run",
        f"unexpected lkvm run command tokens: {lkvm_tokens!r}",
    )
    lkvm_args = lkvm_tokens[2:]
    cpu_values: list[str] = []
    arg_idx = 0
    while arg_idx < len(lkvm_args):
        tok = lkvm_args[arg_idx]
        if tok == "--":
            break
        if tok == "-c":
            require(
                arg_idx + 1 < len(lkvm_args),
                f"missing value for lkvm -c flag in: {lines[lkvm_cmd_idx]}",
            )
            cpu_values.append(lkvm_args[arg_idx + 1])
            arg_idx += 2
        elif tok.startswith("-c"):
            cpu_values.append(tok[2:])
            arg_idx += 1
        elif tok == "--cpus":
            require(
                arg_idx + 1 < len(lkvm_args),
                f"missing value for lkvm --cpus flag in: {lines[lkvm_cmd_idx]}",
            )
            cpu_values.append(lkvm_args[arg_idx + 1])
            arg_idx += 2
        elif tok.startswith("--cpus="):
            cpu_values.append(tok.split("=", 1)[1])
            arg_idx += 1
        else:
            arg_idx += 1
    require(
        len(cpu_values) == 1,
        f"expected exactly one lkvm CPU-count flag (-c/--cpus), got {len(cpu_values)} ({cpu_values!r}) in: {lines[lkvm_cmd_idx]}",
    )
    require(
        cpu_values[0] == "1",
        f"expected single-vCPU lkvm launch (-c 1), got {cpu_values[0]!r} in: {lines[lkvm_cmd_idx]}",
    )

    # Require exact global count == 2 for both Linux boot banners and SBI identity lines.
    linux_banner_indices = [i for i, l in enumerate(lines) if "Linux version " in l]
    require(
        len(linux_banner_indices) == 2
        and all(lines[i].count("Linux version ") == 1 for i in linux_banner_indices),
        f"expected exactly 2 'Linux version ' banners across entire log (host + guest), got {len(linux_banner_indices)} (lines {linux_banner_indices})",
    )
    host_linux_idx, guest_linux_idx = linux_banner_indices
    require(
        bool(linux_banner_re.match(lines[host_linux_idx])),
        f"host Linux banner does not match pinned version {expected_linux_ver}: {lines[host_linux_idx]!r}",
    )
    require(
        bool(linux_banner_re.match(lines[guest_linux_idx])),
        f"guest Linux banner does not match pinned version {expected_linux_ver}: {lines[guest_linux_idx]!r}",
    )

    sbi_id_indices = [i for i, l in enumerate(lines) if "SBI implementation ID=" in l]
    require(
        len(sbi_id_indices) == 2
        and all(lines[i].count("SBI implementation ID=") == 1 for i in sbi_id_indices),
        f"expected exactly 2 'SBI implementation ID=' lines across entire log (host OpenSBI + guest KVM), got {len(sbi_id_indices)} (lines {sbi_id_indices})",
    )
    host_sbi_idx, guest_sbi_idx = sbi_id_indices
    require(
        bool(re.search(r"\bSBI implementation ID=0x1\b", lines[host_sbi_idx])),
        f"host SBI implementation ID is not OpenSBI 0x1: {lines[host_sbi_idx]!r}",
    )
    require(
        bool(re.search(r"\bSBI implementation ID=0x3\b", lines[guest_sbi_idx])),
        f"guest SBI implementation ID is not KVM 0x3: {lines[guest_sbi_idx]!r}",
    )

    require(
        opensbi_idx
        < boot_isa_idx
        < host_linux_idx
        < host_sbi_idx
        < kvm_init_idx
        < gstage_idx
        < vmid_idx
        < host_ready_idx
        < dev_kvm_idx
        < launch_idx
        < lkvm_cmd_idx,
        "unexpected ordering of host OpenSBI / Linux / SBI identity / KVM init / lkvm launch",
    )

    aia_host_idx = None
    if aia_mode == "aplic-imsic":
        require(
            aia_guests >= 1,
            f"AIA KVM verification requires hardware guest files (--aia-guests 1..=7), got {aia_guests}; 0 is KVM software/swfile fallback",
        )
        aia_host_idx = find_unique_index(
            lambda l: bool(re.fullmatch(r"kvm \[\d+\]: AIA available with \d+ guest external interrupts", l)),
            "missing or duplicate host KVM 'AIA available with N guest external interrupts' line",
        )
        aia_count_match = re.fullmatch(r"kvm \[\d+\]: AIA available with (\d+) guest external interrupts", lines[aia_host_idx])
        require(bool(aia_count_match), f"malformed host KVM AIA line: {lines[aia_host_idx]!r}")
        reported = int(aia_count_match.group(1))
        require(
            reported == aia_guests,
            f"host KVM reports {reported} hardware guest external interrupts, expected --aia-guests {aia_guests}",
        )
        require(vmid_idx < aia_host_idx < host_ready_idx, "host KVM AIA line is out of order with KVM init / host-ready")

    # 3. Guest kernel boot, non-nested KVM identity, and single-vCPU /proc/cpuinfo.
    guest_ready_idx = find_unique_exact(
        "=== RUSCV-KVM-GUEST-READY ===",
        "missing or duplicate guest console marker === RUSCV-KVM-GUEST-READY ===",
    )
    cpu_begin_idx = find_unique_exact(
        "=== GUEST-CPUINFO-BEGIN ===",
        "missing or duplicate === GUEST-CPUINFO-BEGIN ===",
    )
    cpu_end_idx = find_unique_exact(
        "=== GUEST-CPUINFO-END ===",
        "missing or duplicate === GUEST-CPUINFO-END ===",
    )
    kvm_exit_ok_idx = find_unique_index(
        lambda l: l.strip() == "Info: KVM session ended normally.",
        "missing or duplicate 'Info: KVM session ended normally.' from lkvm",
    )
    require(
        lkvm_cmd_idx < guest_ready_idx < cpu_begin_idx < cpu_end_idx < kvm_exit_ok_idx,
        "unexpected ordering of guest launch / ready / cpuinfo / exit markers",
    )

    # Require global uniqueness for non-nested guest line as well as guest-section placement.
    guest_no_h_idx = find_unique_index(
        lambda l: bool(re.search(r"kvm \[\d+\]: hypervisor extension not available", l)),
        "missing or duplicate non-nested guest 'hypervisor extension not available' line",
    )
    require(
        lkvm_cmd_idx < guest_linux_idx < guest_ready_idx
        and guest_linux_idx < guest_sbi_idx < guest_ready_idx
        and guest_linux_idx < guest_no_h_idx < guest_ready_idx,
        "guest boot banner / SBI identity / non-nested KVM line out of order",
    )
    if aia_mode == "aplic-imsic":
        guest_boot = "\n".join(lines[guest_linux_idx + 1 : guest_ready_idx])
        require(
            "riscv-intc: 64 local interrupts mapped using AIA" in guest_boot,
            "guest log is missing the AIA local interrupt controller line",
        )
        require(
            "riscv-imsic: imsics@08000000:" in guest_boot,
            "guest did not bind the KVM in-kernel AIA IMSIC node imsics@08000000",
        )
        require(
            bool(re.search(r"riscv-imsic: imsics@08000000:\s+hart-index-bits:\s*0,\s+guest-index-bits:\s*0", guest_boot)),
            "guest KVM IMSIC geometry is not hart-index-bits 0, guest-index-bits 0",
        )
        require(
            "riscv-imsic: imsics@08000000: per-CPU IDs 255 at base address 0x0000000008000000" in guest_boot,
            "guest KVM IMSIC is missing per-CPU IDs 255 at 0x08000000",
        )
        require(
            bool(re.search(r"riscv-aplic 8001000\.aplic: \d+ interrupts forwarded to MSI base 0x0000000008000000", guest_boot)),
            "guest did not bind the KVM in-kernel AIA APLIC node 8001000.aplic in MSI mode",
        )
        log_text = "\n".join(lines)
        require("riscv-plic:" not in log_text and "SiFive PLIC" not in log_text, "AIA log unexpectedly contains PLIC fallback output")
        require(
            "riscv-imsic: interrupt-controller@28000000:" in log_text,
            "host log is missing the AIA host S-level IMSIC driver",
        )
        require(
            bool(re.search(r"riscv-aplic d000000\.interrupt-controller: \d+ interrupts forwarded to MSI base 0x0000000028000000", log_text)),
            "host log is missing the AIA host S-level APLIC MSI-forwarding driver",
        )

    # Strict single-vCPU guest /proc/cpuinfo validation.
    cpuinfo_lines = [l for l in lines[cpu_begin_idx + 1 : cpu_end_idx] if l.strip()]
    require(bool(cpuinfo_lines), "captured guest /proc/cpuinfo is empty")
    fields: dict[str, str] = {}
    for line in cpuinfo_lines:
        require(":" in line, f"malformed line in guest /proc/cpuinfo: {line!r}")
        raw_key, raw_val = line.split(":", 1)
        key = raw_key.strip()
        val = raw_val.strip()
        require(bool(key) and bool(val), f"empty key or value in guest /proc/cpuinfo: {line!r}")
        require(key not in fields, f"duplicate/conflicting field {key!r} in guest /proc/cpuinfo")
        fields[key] = val

    for req_key in ("processor", "hart", "isa", "mmu"):
        require(req_key in fields, f"missing {req_key!r} line in guest /proc/cpuinfo")
    require(fields["processor"] == "0", f"expected single vCPU processor : 0, got {fields['processor']!r}")
    require(fields["hart"] == "0", f"expected guest hart : 0, got {fields['hart']!r}")
    require(
        fields["mmu"] in {"sv39", "sv48", "sv57"},
        f"invalid guest mmu value: {fields['mmu']!r}",
    )

    guest_isa = fields["isa"]
    require(not any(ch.isspace() for ch in guest_isa), f"whitespace in guest ISA: {guest_isa!r}")
    isa_parts = guest_isa.split("_")
    require(all(isa_parts), f"empty token in guest ISA: {guest_isa!r}")
    guest_base = isa_parts[0]
    guest_exts = isa_parts[1:]
    require(
        bool(re.fullmatch(r"rv64[a-z]+", guest_base)),
        f"invalid RV64 guest base ISA: {guest_base!r}",
    )
    base_letters = guest_base[4:]
    require(
        len(set(base_letters)) == len(base_letters),
        f"duplicate extension letter in guest base ISA: {guest_base!r}",
    )
    require(
        "h" not in base_letters,
        f"guest base ISA unexpectedly contains hypervisor extension 'h': {guest_base!r}",
    )
    require(
        guest_base == "rv64imafdc",
        f"unexpected guest base ISA (expected 'rv64imafdc'): {guest_base!r}",
    )
    for tok in guest_exts:
        require(
            bool(re.fullmatch(r"[a-z][a-z0-9]*", tok)),
            f"malformed extension token {tok!r} in guest ISA: {guest_isa!r}",
        )
    require(
        len(set(guest_exts)) == len(guest_exts),
        f"duplicate extension token in guest ISA: {guest_isa!r}",
    )
    h_ext_tokens = [tok for tok in guest_exts if tok == "h" or re.fullmatch(r"h[0-9].*", tok)]
    require(
        not h_ext_tokens,
        f"guest ISA unexpectedly contains hypervisor extension token(s) {h_ext_tokens}: {guest_isa!r}",
    )
    expected_guest_exts = {
        "zicbom",
        "zicboz",
        "zicntr",
        "zicond",
        "zicsr",
        "zifencei",
        "zihintntl",
        "zihintpause",
        "zihpm",
        "zimop",
        "zawrs",
        "zfa",
        "zfhmin",
        "zca",
        "zcb",
        "zcd",
        "zcmop",
        "zba",
        "zbb",
        "zbs",
        "zvbb",
        "zvfhmin",
        "zvkb",
        "smstateen",
        "sstc",
        "svinval",
        "svnapot",
        "svpbmt",
    }
    if aia_mode == "aplic-imsic":
        expected_guest_exts.add("ssaia")
        expected_guest_exts.add("sscofpmf")
        require(
            "ssaia" in guest_exts,
            "guest ISA is missing Ssaia under KVM hardware guest-file AIA",
        )
    missing_exts = sorted(expected_guest_exts - set(guest_exts))
    unexpected_exts = sorted(set(guest_exts) - expected_guest_exts)
    require(
        not missing_exts,
        f"guest ISA missing expected extensions {missing_exts}: {guest_isa!r}",
    )
    require(
        not unexpected_exts,
        f"guest ISA contains unexpected extensions {unexpected_exts}: {guest_isa!r}",
    )
    if "hart isa" in fields:
        require(
            fields["hart isa"] == guest_isa,
            f"guest 'hart isa' ({fields['hart isa']!r}) conflicts with 'isa' ({guest_isa!r})",
        )

    # Guest shutdown/power-down evidence before lkvm session ends.
    guest_poweroff_idx = find_unique_index(
        lambda l: bool(re.fullmatch(r"(reboot: Power down|System halted|Power down)\s*", l)),
        "missing or duplicate guest shutdown/power-down message before lkvm exit",
        start=cpu_end_idx + 1,
        end=kvm_exit_ok_idx,
    )

    # 4. Clean guest exit, unique lkvm exit code 0, and host continuation.
    lkvm_rc_idx = find_unique_index(
        lambda l: bool(re.match(r"^\s*LKVM-EXIT-RC:", l)),
        "missing or duplicate LKVM-EXIT-RC line",
    )
    require(
        lines[lkvm_rc_idx] == "LKVM-EXIT-RC:0",
        f"expected exact LKVM-EXIT-RC:0, got {lines[lkvm_rc_idx]!r}",
    )
    host_after_idx = find_unique_exact(
        "=== RUSCV-KVM-HOST-AFTER-GUEST ===",
        "missing or duplicate post-guest host marker === RUSCV-KVM-HOST-AFTER-GUEST ===",
    )
    require(
        cpu_end_idx < guest_poweroff_idx < kvm_exit_ok_idx < lkvm_rc_idx < host_after_idx,
        "unexpected ordering of guest power-down / exit / lkvm rc / host continuation",
    )

    # 5. Clean host shutdown & unique simulator summary fields.
    exit_code_idx = find_unique_index(
        lambda l: bool(re.match(r"^\s*Exit Code:", l)),
        "missing or duplicate simulator Exit Code: line",
    )
    require(
        bool(re.fullmatch(r"Exit Code:\s+0", lines[exit_code_idx])),
        f"expected simulator Exit Code: 0, got {lines[exit_code_idx]!r}",
    )
    cycles_idx = find_unique_index(
        lambda l: bool(re.match(r"^\s*Cycles:", l)),
        "missing or duplicate simulator Cycles: line",
    )
    cycles_match = re.fullmatch(r"Cycles:\s+([1-9][0-9]*)", lines[cycles_idx])
    require(
        bool(cycles_match),
        f"expected positive integer simulator Cycles: value, got {lines[cycles_idx]!r}",
    )
    status_idx = find_unique_index(
        lambda l: bool(re.match(r"^\s*Status:", l)),
        "missing or duplicate simulator Status: line",
    )
    require(
        lines[status_idx] == "Status:     SUCCESS",
        f"host run did not end with 'Status:     SUCCESS', got {lines[status_idx]!r}",
    )
    require(
        host_after_idx < exit_code_idx < cycles_idx < status_idx,
        "unexpected ordering of post-guest host marker / Exit Code / Cycles / Status",
    )

    trace_summary = None
    if aia_mode == "aplic-imsic":
        trace_summary = verify_aia_trace(trace_path, aia_guests)

    result = [
        "VERIFIED KVM LOG:",
        f"  Host Base ISA: {base_isa}",
        f"  KVM init: {lines[kvm_init_idx]}",
        f"  G-stage:  {lines[gstage_idx]}",
        f"  VMID:     {lines[vmid_idx]}",
        f"  Guest ISA: {guest_isa}",
        f"  Guest MMU: {fields['mmu']}",
        "  Guest vCPUs: 1",
        f"  Host {lines[cycles_idx]}",
    ]
    if aia_mode == "aplic-imsic":
        assert aia_host_idx is not None
        result.append(f"  Host KVM AIA: {lines[aia_host_idx]}")
        result.append("  Guest AIA: KVM in-kernel imsics@08000000 + aplic 8001000.aplic (Ssaia)")
        assert trace_summary is not None
        nrec, gwrites, after_ready, launch_seq = trace_summary
        result.append(
            f"  AIA guest-page MSI trace: {nrec} records; {gwrites} successful guest-file writes "
            f"({after_ready} after guest-ready), guest launch seq={launch_seq}"
        )
    return result

def run_self_test(expected_linux_ver: str) -> None:
    guest_isa_ok = (
        "rv64imafdc_zicbom_zicboz_zicntr_zicond_zicsr_zifencei_zihintntl_zihintpause_"
        "zihpm_zimop_zawrs_zfa_zfhmin_zca_zcb_zcd_zcmop_zba_zbb_zbs_zvbb_zvfhmin_zvkb_"
        "smstateen_sstc_svinval_svnapot_svpbmt"
    )
    valid_log = [
        "OpenSBI v1.9",
        "Boot HART Base ISA          : rv64imafdcvh",
        f"Linux version {expected_linux_ver} (test) #1",
        "SBI implementation ID=0x1 Version=0x10009",
        "kvm [1]: hypervisor extension available",
        "kvm [1]: using Sv57x4 G-stage page table format",
        "kvm [1]: VMID 14 bits available",
        "=== RUSCV-KVM-HOST-READY ===",
        "HOST-DEV-KVM:OK",
        "=== LAUNCHING-LKVM ===",
        "  Info: # lkvm run -k /guest/Image -m 64 -c 1 --name ruscv-guest",
        f"Linux version {expected_linux_ver} (guest) #1",
        "SBI implementation ID=0x3 Version=0x60c78",
        "kvm [1]: hypervisor extension not available",
        "=== RUSCV-KVM-GUEST-READY ===",
        "=== GUEST-CPUINFO-BEGIN ===",
        "processor\t: 0",
        "hart\t\t: 0",
        f"isa\t\t: {guest_isa_ok}",
        "mmu\t\t: sv57",
        "mvendorid\t: 0x0",
        f"hart isa\t: {guest_isa_ok}",
        "=== GUEST-CPUINFO-END ===",
        "reboot: Power down",
        "  Info: KVM session ended normally.",
        "LKVM-EXIT-RC:0",
        "=== RUSCV-KVM-HOST-AFTER-GUEST ===",
        "reboot: Power down",
        "Exit Code:  0",
        "Cycles:     123456",
        "Status:     SUCCESS",
    ]

    # Baseline must pass.
    verify_lines(list(valid_log), expected_linux_ver)

    def replace_line(base: list[str], prefix: str, new: str) -> list[str]:
        out = list(base)
        for i, l in enumerate(out):
            if l.startswith(prefix):
                out[i] = new
                return out
        raise RuntimeError(f"self-test fixture missing line prefix: {prefix}")

    def drop_line(base: list[str], pred) -> list[str]:
        out = [l for l in base if not pred(l)]
        if len(out) == len(base):
            raise RuntimeError("self-test fixture did not drop any line")
        return out

    def insert_after(base: list[str], exact: str, extra: list[str]) -> list[str]:
        idx = base.index(exact)
        return base[: idx + 1] + extra + base[idx + 1 :]

    def swap_lines(base: list[str], a: str, b: str) -> list[str]:
        out = list(base)
        ia, ib = out.index(a), out.index(b)
        out[ia], out[ib] = out[ib], out[ia]
        return out

    def with_guest_isa(base: list[str], isa: str) -> list[str]:
        return replace_line(replace_line(base, "isa\t", f"isa\t\t: {isa}"), "hart isa\t", f"hart isa\t: {isa}")

    host_isa = "rv64imafdcvh_" + guest_isa_ok.split("_", 1)[1]
    bad_cases: list[tuple[str, list[str]]] = [
        (
            "host /proc/cpuinfo rv64imafdcvh in guest section",
            with_guest_isa(valid_log, host_isa),
        ),
        (
            "guest ISA empty token",
            with_guest_isa(valid_log, guest_isa_ok.replace("_", "__", 1)),
        ),
        (
            "guest ISA missing required extension",
            with_guest_isa(valid_log, guest_isa_ok.replace("_sstc", "")),
        ),
        (
            "guest ISA duplicate extension token",
            with_guest_isa(valid_log, guest_isa_ok + "_sstc"),
        ),
        (
            "guest ISA contains standalone h extension",
            with_guest_isa(valid_log, guest_isa_ok + "_h"),
        ),
        (
            "guest ISA contains versioned h1p0 extension",
            with_guest_isa(valid_log, guest_isa_ok + "_h1p0"),
        ),
        (
            "guest ISA contains duplicated base extension _i",
            with_guest_isa(valid_log, guest_isa_ok + "_i"),
        ),
        (
            "guest ISA contains unexpected _bogus extension",
            with_guest_isa(valid_log, guest_isa_ok + "_bogus"),
        ),
        (
            "guest hart isa conflicts with isa",
            replace_line(valid_log, "hart isa\t", f"hart isa\t: {host_isa}"),
        ),
        (
            "LKVM-EXIT-RC:0 followed by LKVM-EXIT-RC:7",
            insert_after(valid_log, "LKVM-EXIT-RC:0", ["LKVM-EXIT-RC:7"]),
        ),
        (
            "LKVM-EXIT-RC:7 alone",
            replace_line(valid_log, "LKVM-EXIT-RC:", "LKVM-EXIT-RC:7"),
        ),
        (
            "trailing Status: FAILED after Status: SUCCESS",
            valid_log + ["Status:     FAILED"],
        ),
        (
            "Exit Code: 1 with Status: SUCCESS",
            replace_line(valid_log, "Exit Code:", "Exit Code:  1"),
        ),
        (
            "duplicate Exit Code lines",
            insert_after(valid_log, "Exit Code:  0", ["Exit Code:  1"]),
        ),
        (
            "concatenated second failed guest run",
            insert_after(
                valid_log,
                "LKVM-EXIT-RC:0",
                [
                    "  Info: # lkvm run -k /guest/Image -m 64 -c 1 --name ruscv-guest",
                    f"Linux version {expected_linux_ver} (guest2) #1",
                    "SBI implementation ID=0x3 Version=0x60c78",
                    "LKVM-EXIT-RC:1",
                ],
            ),
        ),
        (
            "synthetic guest missing Linux boot banner",
            drop_line(valid_log, lambda l: l == f"Linux version {expected_linux_ver} (guest) #1"),
        ),
        (
            "missing guest power-down message",
            valid_log[: valid_log.index("reboot: Power down")]
            + valid_log[valid_log.index("reboot: Power down") + 1 :],
        ),
        (
            "empty Cycles value",
            replace_line(valid_log, "Cycles:", "Cycles:     "),
        ),
        (
            "non-numeric Cycles value",
            replace_line(valid_log, "Cycles:", "Cycles:     abc"),
        ),
        (
            "zero Cycles value",
            replace_line(valid_log, "Cycles:", "Cycles:     0"),
        ),
        (
            "missing host KVM init",
            drop_line(valid_log, lambda l: "hypervisor extension available" in l),
        ),
        (
            "missing guest ready marker",
            drop_line(valid_log, lambda l: l == "=== RUSCV-KVM-GUEST-READY ==="),
        ),
        (
            "missing host-after marker",
            drop_line(valid_log, lambda l: l == "=== RUSCV-KVM-HOST-AFTER-GUEST ==="),
        ),
        (
            "2 vCPUs in guest /proc/cpuinfo",
            insert_after(valid_log, "processor\t: 0", ["processor\t: 1"]),
        ),
        (
            "duplicate processor : 0 in guest /proc/cpuinfo",
            insert_after(valid_log, "processor\t: 0", ["processor\t: 0"]),
        ),
        (
            "wrong guest hart : 1",
            replace_line(valid_log, "hart\t", "hart\t\t: 1"),
        ),
        (
            "invalid guest mmu",
            replace_line(valid_log, "mmu\t", "mmu\t\t: sv99"),
        ),
        (
            "missing KVM SBI identity",
            drop_line(valid_log, lambda l: "SBI implementation ID=0x3" in l),
        ),
        (
            "missing non-nested hypervisor line",
            drop_line(valid_log, lambda l: "hypervisor extension not available" in l),
        ),
        (
            "reordered host-after and LKVM-EXIT-RC",
            swap_lines(valid_log, "LKVM-EXIT-RC:0", "=== RUSCV-KVM-HOST-AFTER-GUEST ==="),
        ),
        (
            "reordered cpuinfo begin and end",
            swap_lines(valid_log, "=== GUEST-CPUINFO-BEGIN ===", "=== GUEST-CPUINFO-END ==="),
        ),
        (
            "duplicate guest ready marker",
            insert_after(valid_log, "=== RUSCV-KVM-GUEST-READY ===", ["=== RUSCV-KVM-GUEST-READY ==="]),
        ),
        (
            "HOST-DEV-KVM:MISSING contradiction",
            insert_after(valid_log, "HOST-DEV-KVM:OK", ["HOST-DEV-KVM:MISSING"]),
        ),
        (
            "lkvm launched with -c 2",
            replace_line(valid_log, "  Info: # lkvm run", "  Info: # lkvm run -k /guest/Image -m 64 -c 2 --name ruscv-guest"),
        ),
        (
            "lkvm launched with -c 1 -c 2",
            replace_line(valid_log, "  Info: # lkvm run", "  Info: # lkvm run -k /guest/Image -m 64 -c 1 -c 2 --name ruscv-guest"),
        ),
        (
            "lkvm launched with -c 1 --cpus=2",
            replace_line(valid_log, "  Info: # lkvm run", "  Info: # lkvm run -k /guest/Image -m 64 -c 1 --cpus=2 --name ruscv-guest"),
        ),
        (
            "lkvm launched with -c 1 --cpus 1",
            replace_line(valid_log, "  Info: # lkvm run", "  Info: # lkvm run -k /guest/Image -m 64 -c 1 --cpus 1 --name ruscv-guest"),
        ),
        (
            "lkvm launched with missing -c",
            replace_line(valid_log, "  Info: # lkvm run", "  Info: # lkvm run -k /guest/Image -m 64 --name ruscv-guest"),
        ),
        (
            "spliced host boot and OpenSBI banner between guest ready and cpuinfo",
            insert_after(
                valid_log,
                "=== RUSCV-KVM-GUEST-READY ===",
                [
                    f"Linux version {expected_linux_ver} (spliced) #1",
                    "SBI implementation ID=0x1 Version=0x10009",
                ],
            ),
        ),
        (
            "guest panic with alternate Linux version",
            insert_after(
                valid_log,
                "=== RUSCV-KVM-GUEST-READY ===",
                [
                    "Kernel panic - not syncing: Attempted to kill init!",
                    "Linux version 6.12.999 (alt) #1",
                ],
            ),
        ),
        (
            "Kernel panic alone",
            insert_after(
                valid_log,
                "=== RUSCV-KVM-GUEST-READY ===",
                ["Kernel panic - not syncing: Attempted to kill init!"],
            ),
        ),
        (
            "alternate Linux version banner in guest section",
            insert_after(
                valid_log,
                "=== RUSCV-KVM-GUEST-READY ===",
                ["Linux version 6.12.999 (alt) #1"],
            ),
        ),
        (
            "contradictory SBI implementation ID=0x1 in guest section",
            insert_after(
                valid_log,
                "SBI implementation ID=0x3 Version=0x60c78",
                ["SBI implementation ID=0x1 Version=0x10009"],
            ),
        ),
        (
            "missing host OpenSBI implementation ID=0x1",
            drop_line(valid_log, lambda l: "SBI implementation ID=0x1" in l),
        ),
    ]

    for name, mutated in bad_cases:
        try:
            verify_lines(mutated, expected_linux_ver)
        except VerifyError as exc:
            print(f"  PASS (rejected): {name} -> {exc}")
        else:
            raise SystemExit(f"ERROR: self-test FAILED — accepted invalid case: {name}")

    print(f"SELF-TEST PASS: valid baseline accepted and {len(bad_cases)}/{len(bad_cases)} negative controls rejected")

mode, arg, expected_linux_ver, aia_mode_arg, aia_guests_arg, trace_arg = sys.argv[1:7]
if mode == "self-test":
    run_self_test(expected_linux_ver)
elif mode == "verify":
    log_path = pathlib.Path(arg)
    if not log_path.is_file():
        raise SystemExit(f"ERROR: log file not found: {log_path}")
    raw = log_path.read_text(errors="replace")
    lines = [l.rstrip("\r") for l in raw.splitlines()]
    try:
        summary = verify_lines(
            lines,
            expected_linux_ver,
            aia_mode_arg,
            int(aia_guests_arg),
            trace_arg or None,
        )
    except VerifyError as exc:
        raise SystemExit(f"ERROR: {exc}")
    for line in summary:
        print(line)
else:
    raise SystemExit(f"ERROR: unknown verifier mode: {mode}")
PY
}

verify_kvm_log() {
    run_log_verifier verify "$1" "$AIA_MODE" "$AIA_GUESTS_EXPECTED" "$VALIDATE_TRACE"
}

if [ "$SELF_TEST" -eq 1 ]; then
    run_log_verifier self-test "" "$AIA_MODE" "$AIA_GUESTS_EXPECTED" "$VALIDATE_TRACE"
    exit 0
fi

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
KVM_STAMP="$KVM_CACHE_DIR/out/build.stamp"
EXPECTED_SOURCE_STAMP="$(get_expected_source_stamp)"
NEED_BUILD=0
if [ ! -f "$KVM_IMAGE" ] || [ ! -x "$KVM_LKVM" ]; then
    echo "==> KVM artifacts missing in $KVM_CACHE_DIR/out; running scripts/kvm/build_kvm_artifacts.sh"
    NEED_BUILD=1
elif ! verify_kvm_stamp "$KVM_STAMP" "$EXPECTED_SOURCE_STAMP"; then
    echo "==> Cached KVM artifacts stamp missing or stale; running scripts/kvm/build_kvm_artifacts.sh"
    NEED_BUILD=1
fi
if [ "$NEED_BUILD" -eq 1 ]; then
    RUSCV_LINUX_KVM_CACHE="$KVM_CACHE_DIR" "$REPO_ROOT/scripts/kvm/build_kvm_artifacts.sh"
    verify_kvm_stamp "$KVM_STAMP" "$EXPECTED_SOURCE_STAMP"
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

# Compile 256 MiB host DTB from the canonical profile DTS. In AIA mode derive a
# single-Hart tree from the committed 4-Hart AIA tree (the KVM host kernel is
# uniprocessor and only one guest vCPU is supported).
INITRD_START="0x85000000"
DTB_ADDR="0x8f000000"
INITRD_SIZE="$(stat -c %s "$WORKDIR/host_initramfs.cpio.gz")"
INITRD_END="$(printf "0x%x" $((INITRD_START + INITRD_SIZE)))"
AIA_DTS_SRC="$REPO_ROOT/docs/platforms/ruscv-virt-rva23s64.dts"
AIA_SIM_ARGS=()
TRACE_ARGS=()
TRACE_PATH=""
if [ "$AIA_MODE" = "aplic-imsic" ]; then
    AIA_DTS_SRC="$REPO_ROOT/docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts"
    if [ ! -f "$AIA_DTS_SRC" ]; then
        echo "error: missing committed AIA device tree: $AIA_DTS_SRC" >&2
        exit 1
    fi
    AIA_SIM_ARGS=(--aia aplic-imsic --aia-guests "$AIA_GUESTS_EXPECTED")
    TRACE_PATH="$WORKDIR/kvm_guest_trace.jsonl"
    TRACE_ARGS=(--trace-mmio "$TRACE_PATH" --trace-mmio-filter "0x02000000..0x28020000")
fi

python3 -E - "$AIA_DTS_SRC" "$WORKDIR/kvm_host.dts" "$INITRD_START" "$INITRD_END" "$AIA_MODE" <<'PY'
import pathlib, sys

src, dst, start, end, aia_mode = sys.argv[1:]
text = pathlib.Path(src).read_text()

if aia_mode == "aplic-imsic":
    # Keep only cpu0 from the 4-CPU AIA tree.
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
    # Single-Hart interrupt lists on CLINT and both IMSIC nodes.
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
    raise SystemExit("ERROR: memory reg anchor missing in host DTS")
text = text.replace(mem_old, mem_new, 1)

stdout_old = 'stdout-path = "/soc/serial@10000000";'
stdout_new = (
    stdout_old
    + f"\n\t\tlinux,initrd-start = <0x0 {start}>;"
    + f"\n\t\tlinux,initrd-end = <0x0 {end}>;"
)
if stdout_old not in text:
    raise SystemExit("ERROR: stdout-path anchor missing in host DTS")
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
if [ "$AIA_MODE" = "aplic-imsic" ]; then
    echo "==> Booting Linux 6.12.120 KVM host + single-vCPU kvmtool guest under --isa rva23s64 (256M RAM, AIA=aplic-imsic --aia-guests $AIA_GUESTS_EXPECTED)"
else
    echo "==> Booting Linux 6.12.120 KVM host + single-vCPU kvmtool guest under --isa rva23s64 (256M RAM)"
fi
T0="$(python3 -E -c 'import time; print(time.monotonic_ns())')"
sim_rc=0
"$SIM_BIN" run \
    --raw "$FW_JUMP" \
    --isa rva23s64 \
    --ram-size 256M \
    "${AIA_SIM_ARGS[@]}" \
    --dtb "$WORKDIR/kvm_host.dtb" --dtb-addr "$DTB_ADDR" \
    --kernel "$KVM_IMAGE" \
    --initrd "$WORKDIR/host_initramfs.cpio.gz" --initrd-addr "$INITRD_START" \
    --console "${TRACE_ARGS[@]}" --max-cycles "$MAX_CYCLES" < /dev/null > "$LOG_PATH" 2>&1 || sim_rc=$?
T1="$(python3 -E -c 'import time; print(time.monotonic_ns())')"

if [ -n "$KEEP_LOG" ]; then
    mkdir -p "$(dirname "$KEEP_LOG")"
    cp "$LOG_PATH" "$KEEP_LOG"
fi

if [ "$sim_rc" -ne 0 ]; then
    echo "error: simulator exited with status $sim_rc" >&2
    if [ -n "$KEEP_LOG" ]; then
        echo "    preserved log at: $KEEP_LOG" >&2
    fi
    exit "$sim_rc"
fi

if [ "$AIA_MODE" = "aplic-imsic" ]; then
    VALIDATE_TRACE="$TRACE_PATH"
fi
verify_kvm_log "$LOG_PATH"
CYCLES="$(grep -E '^Cycles:' "$LOG_PATH" | awk '{print $2}')"
python3 -E - "$CYCLES" "$T0" "$T1" <<'PY'
import sys
cycles, t0, t1 = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
elapsed = max((t1 - t0) / 1e9, 1e-6)
print(f"    Observation only (no performance claim): {cycles} cycles, {elapsed:.2f}s wall time")
PY
echo "    PASS: M5-D Linux KVM guest verified end-to-end under --isa rva23s64"
