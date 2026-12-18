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
SELF_TEST=0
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
        --self-test)
            SELF_TEST=1
            shift
            ;;
        -h|--help)
            cat <<'USAGE'
Usage: scripts/verify_kvm_guest.sh [--verify-log FILE] [--keep-log FILE] [--self-test]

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
    local expected_linux_ver
    expected_linux_ver="$(get_expected_linux_ver)"
    if [ -z "$expected_linux_ver" ]; then
        echo "error: failed to read expected linux_version from build_kvm_artifacts.sh --print-source-stamp" >&2
        exit 1
    fi
    python3 -E - "$mode" "$arg" "$expected_linux_ver" <<'PY'
import pathlib, re, sys

class VerifyError(Exception):
    pass

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise VerifyError(msg)

def verify_lines(lines: list[str], expected_linux_ver: str) -> list[str]:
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
    require(
        bool(re.search(r"(?:^|\s)-c\s+1(?:\s|$)", lines[lkvm_cmd_idx])),
        f"expected single-vCPU lkvm launch (-c 1), got: {lines[lkvm_cmd_idx]}",
    )

    host_linux_idx = find_unique_index(
        lambda l: bool(linux_banner_re.match(l)),
        f"missing or duplicate host Linux version {expected_linux_ver} boot banner",
        start=boot_isa_idx + 1,
        end=kvm_init_idx,
    )
    require(
        opensbi_idx
        < boot_isa_idx
        < host_linux_idx
        < kvm_init_idx
        < gstage_idx
        < vmid_idx
        < host_ready_idx
        < dev_kvm_idx
        < launch_idx
        < lkvm_cmd_idx,
        "unexpected ordering of host OpenSBI / Linux / KVM init / lkvm launch",
    )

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

    guest_linux_idx = find_unique_index(
        lambda l: bool(linux_banner_re.match(l)),
        f"missing or duplicate guest Linux version {expected_linux_ver} boot banner",
        start=lkvm_cmd_idx + 1,
        end=guest_ready_idx,
    )
    guest_sbi_idx = find_unique_index(
        lambda l: bool(re.search(r"\bSBI implementation ID=0x3\b", l)),
        "missing or duplicate KVM SBI implementation ID=0x3 in guest boot log",
        start=lkvm_cmd_idx + 1,
        end=guest_ready_idx,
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
        set("imafdc").issubset(base_letters),
        f"guest base ISA missing required RV64GC base letters: {guest_base!r}",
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
    require(
        "h" not in guest_exts,
        f"guest ISA unexpectedly contains hypervisor extension 'h': {guest_isa!r}",
    )
    required_guest_exts = {"sstc", "svinval", "svnapot", "svpbmt", "smstateen"}
    missing_exts = sorted(required_guest_exts - set(guest_exts))
    require(
        not missing_exts,
        f"guest ISA missing expected extensions {missing_exts}: {guest_isa!r}",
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

    return [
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

    host_isa = "rv64imafdcvh_" + guest_isa_ok.split("_", 1)[1]
    bad_cases: list[tuple[str, list[str]]] = [
        (
            "host /proc/cpuinfo rv64imafdcvh in guest section",
            replace_line(replace_line(valid_log, "isa\t", f"isa\t\t: {host_isa}"), "hart isa\t", f"hart isa\t: {host_isa}"),
        ),
        (
            "guest ISA empty token",
            replace_line(replace_line(valid_log, "isa\t", "isa\t\t: rv64imafdc__sstc_svinval_svnapot_svpbmt_smstateen"), "hart isa\t", "hart isa\t: rv64imafdc__sstc_svinval_svnapot_svpbmt_smstateen"),
        ),
        (
            "guest ISA missing required extension",
            replace_line(replace_line(valid_log, "isa\t", "isa\t\t: rv64imafdc_svinval_svnapot_svpbmt_smstateen"), "hart isa\t", "hart isa\t: rv64imafdc_svinval_svnapot_svpbmt_smstateen"),
        ),
        (
            "guest ISA duplicate extension token",
            replace_line(replace_line(valid_log, "isa\t", "isa\t\t: rv64imafdc_sstc_sstc_svinval_svnapot_svpbmt_smstateen"), "hart isa\t", "hart isa\t: rv64imafdc_sstc_sstc_svinval_svnapot_svpbmt_smstateen"),
        ),
        (
            "guest ISA contains standalone h extension",
            replace_line(replace_line(valid_log, "isa\t", "isa\t\t: rv64imafdc_h_sstc_svinval_svnapot_svpbmt_smstateen"), "hart isa\t", "hart isa\t: rv64imafdc_h_sstc_svinval_svnapot_svpbmt_smstateen"),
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
    ]

    for name, mutated in bad_cases:
        try:
            verify_lines(mutated, expected_linux_ver)
        except VerifyError as exc:
            print(f"  PASS (rejected): {name} -> {exc}")
        else:
            raise SystemExit(f"ERROR: self-test FAILED — accepted invalid case: {name}")

    print(f"SELF-TEST PASS: valid baseline accepted and {len(bad_cases)}/{len(bad_cases)} negative controls rejected")

mode, arg, expected_linux_ver = sys.argv[1], sys.argv[2], sys.argv[3]
if mode == "self-test":
    run_self_test(expected_linux_ver)
elif mode == "verify":
    log_path = pathlib.Path(arg)
    if not log_path.is_file():
        raise SystemExit(f"ERROR: log file not found: {log_path}")
    raw = log_path.read_text(errors="replace")
    lines = [l.rstrip("\r") for l in raw.splitlines()]
    try:
        summary = verify_lines(lines, expected_linux_ver)
    except VerifyError as exc:
        raise SystemExit(f"ERROR: {exc}")
    for line in summary:
        print(line)
else:
    raise SystemExit(f"ERROR: unknown verifier mode: {mode}")
PY
}

verify_kvm_log() {
    run_log_verifier verify "$1"
}

if [ "$SELF_TEST" -eq 1 ]; then
    run_log_verifier self-test ""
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
sim_rc=0
"$SIM_BIN" run \
    --raw "$FW_JUMP" \
    --isa rva23s64 \
    --ram-size 256M \
    --dtb "$WORKDIR/kvm_host.dtb" --dtb-addr "$DTB_ADDR" \
    --kernel "$KVM_IMAGE" \
    --initrd "$WORKDIR/host_initramfs.cpio.gz" --initrd-addr "$INITRD_START" \
    --console --max-cycles "$MAX_CYCLES" < /dev/null > "$LOG_PATH" 2>&1 || sim_rc=$?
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

verify_kvm_log "$LOG_PATH"
CYCLES="$(grep -E '^Cycles:' "$LOG_PATH" | awk '{print $2}')"
python3 -E - "$CYCLES" "$T0" "$T1" <<'PY'
import sys
cycles, t0, t1 = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
elapsed = max((t1 - t0) / 1e9, 1e-6)
print(f"    Observation only (no performance claim): {cycles} cycles, {elapsed:.2f}s wall time")
PY
echo "    PASS: M5-D Linux KVM guest verified end-to-end under --isa rva23s64"
