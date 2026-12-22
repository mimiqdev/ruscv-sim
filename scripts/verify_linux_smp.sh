#!/usr/bin/env bash
# Milestone 7-C / 10-B end-to-end 4-hart SMP real-OS verification for ruscv-sim:
#   1. OpenSBI v1.9 fw_dynamic.bin 4-hart handoff (`--cpus 4 --fw-dynamic-info`)
#   2. 4-hart Alpine linux-lts-6.12.120-r0 (`--isa rva23s64 --cpus 4`):
#      - /proc/cpuinfo confirms Harts 0..3 online with `mmu : sv57`
#      - /proc/interrupts shows non-zero per-CPU timer & IPI counts on Harts 0..3
#      - Verified ext4 mount (/proc/mounts confirms /dev/vda on /mnt as ext4),
#        external IRQ (`virtio0`) delivery & `/proc/irq/<irq>/smp_affinity`
#        migration onto CPU1 and CPU2 with byte-exact payload verification
#      - Concurrent multi-process userspace stress with /mnt kept mounted:
#        4 pipe/subshell workers + concurrent verified ext4 R/W/fsync worker +
#        real Linux SYS_futex(98) FUTEX_WAIT/WAKE cross-CPU ping-pong (CPU 0 <-> CPU 2) +
#        2 concurrent RVV 1.0 workers pinned to distinct CPUs (CPU 1 & CPU 3)
#        with strict delimited blocks requiring CTX_SWITCH=PASS:<N> where N >= 4
#      - Verified clean umount of /mnt
#      - Linux CPU hotplug offline/online via OpenSBI HSM (cpu1, cpu2, cpu3)
#      - Clean syscon-poweroff (exit code 0)
#   3. Deterministic 4-hart interactive input record & replay across repeated runs
#      (bit-identical stdout, exit code, and cycle count)
#
# `--aia none` (default) uses ruscv-virt-4cpu.dts (PLIC 1.0.0) and behaves as
# before. `--aia aplic` selects ruscv-virt-4cpu-aplic.dts (APLIC direct), and
# `--aia aplic-imsic` selects ruscv-virt-4cpu-aplic-imsic.dts (APLIC MSI to
# IMSIC). The strict validator requires the real IRQ chip names on the UART and
# virtio rows in both AIA modes. In `aplic-imsic` mode the boot also records an MMIO
# trace (`--trace-mmio-filter 0x02000000..0x28020000`): the validator requires
# S-mode IPI doorbell writes (value 1) to every S-level IMSIC page, APLIC MSI
# writes to S-level IMSIC pages, and no CLINT msip writes from S/U mode or from
# S-mode IPI requests after boot. "After boot" is the last UART THR trace write
# of the `=== RUSCV-SMP-READY ===` marker; every post-boot CLINT msip write must
# be an M-mode OpenSBI HSM hart start/stop broadcast (offline clear, start,
# wake clear) for the three hotplug Harts.
#
# Supports `--validate-log <path>` / `--aia <mode> --validate-log <path>
# [--validate-trace <trace.jsonl>]` to run only the strict SMP validator (for
# negative testing against synthetic failing logs/traces).
#
# Reuses exact already-pinned artifacts in RUSCV_LINUX_BOOT_CACHE (no pin changes).
# All temporary work stays inside TMPDIR (defaults to target/tmp, never /tmp).

set -euo pipefail

validate_smp_log() {
    python3 - "$1" "$2" "${3:-}" <<'PY'
import collections, json, pathlib, re, sys

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

mode = sys.argv[2]
trace_path = sys.argv[3]
require(mode in ("none", "aplic", "aplic-imsic"), f"invalid --aia mode {mode!r}")

text = pathlib.Path(sys.argv[1]).read_text(errors="replace").replace("\r", "")
lines = text.splitlines()

for bad_marker in ("EXT4_FAIL", "FUTEX_FAIL", "RVV_FAIL", "HOTPLUG_FAIL", "PIN_FAIL"):
    matches = [l for l in lines if bad_marker in l]
    require(not matches, f"log contains failure marker {bad_marker}: {matches[:3]}")

require("=== RUSCV-SMP-READY ===" in lines, "missing SMP ready marker")
require("=== RUSCV-SMP-DONE ===" in lines, "missing SMP done marker")
require("Status:     SUCCESS" in lines, "simulator did not exit with Status: SUCCESS")
require("EXT4_MOUNT_VERIFIED=ext4" in lines, "missing verified /proc/mounts ext4 confirmation")
require("EXT4_CPU1_VERIFY=PASS" in lines, "CPU1 ext4 payload verification failed")
require("EXT4_CPU2_VERIFY=PASS" in lines, "CPU2 ext4 payload verification failed")
require("CONCURRENT_EXT4=PASS" in lines, "concurrent ext4 R/W/fsync verification failed")
require("EXT4_UMOUNT=PASS" in lines, "clean ext4 umount verification failed")
require("PARALLEL_RC=0:0:0:0:0:0:0:0" in lines, "parallel stress workers/RVV/futex/ext4 failed")

for i in range(4):
    require(f"WORKER_{i}_SUM=820" in lines, f"worker {i} pipe sum mismatch")

futex_matches = [
    m for l in lines
    if (m := re.fullmatch(
        r"FUTEX_PASS:rounds=16:final=32:parent_cpu=(\d+):child_cpu=(\d+):waited=(\d+):woke=(\d+)",
        l,
    ))
]
require(len(futex_matches) == 1, f"expected exactly 1 FUTEX_PASS line, got {len(futex_matches)}")
f_parent, f_child, f_waited, f_woke = (int(futex_matches[0].group(i)) for i in range(1, 5))
require(f_parent != f_child, f"futex threads did not execute on distinct CPUs: parent={f_parent} child={f_child}")
require(f_waited >= 1, f"futex test recorded zero kernel sleeps (waited={f_waited})")
require(f_woke >= 1, f"futex test recorded zero kernel wakes (woke={f_woke})")

for cpu in (1, 2, 3):
    require(f"CPU{cpu}_OFFLINE=0" in lines, f"cpu{cpu} failed to offline")
    require(f"CPU{cpu}_ONLINE=1" in lines, f"cpu{cpu} failed to come back online")

require("=== CPUINFO-BEGIN ===" in lines and "=== CPUINFO-END ===" in lines, "missing CPUINFO delimiters")
c0 = lines.index("=== CPUINFO-BEGIN ===")
c1 = lines.index("=== CPUINFO-END ===")
require(c0 < c1, "CPUINFO delimiters out of order")
cpuinfo = "\n".join(lines[c0:c1])
procs = re.findall(r"^processor\s*:\s*(\d+)$", cpuinfo, re.M)
mmus = re.findall(r"^mmu\s*:\s*(\S+)$", cpuinfo, re.M)
require(procs == ["0", "1", "2", "3"], f"expected 4 processors 0..3, got {procs}")
require(mmus == ["sv57"] * 4, f"expected sv57 on all 4 CPUs, got {mmus}")

rvv_cpus = []
rvv_ctx_counts = []
for idx in (1, 2):
    start_tag = f"=== RVV_WORKER_{idx}_START ==="
    end_tag = f"=== RVV_WORKER_{idx}_END ==="
    require(lines.count(start_tag) == 1, f"expected exactly one {start_tag}")
    require(lines.count(end_tag) == 1, f"expected exactly one {end_tag}")
    s_i = lines.index(start_tag)
    e_i = lines.index(end_tag)
    require(s_i < e_i, f"{start_tag} must appear before {end_tag}")
    block = lines[s_i + 1:e_i]
    for marker in ("START", "END"):
        require(
            not any(f"=== RVV_WORKER_" in l and marker in l for l in block),
            f"RVV worker {idx} block contains nested/overlapping worker delimiter: {block}",
        )
    cpu_matches = [m for l in block if (m := re.fullmatch(r"WORKER_CPU=(\d+)", l))]
    require(len(cpu_matches) == 1, f"RVV worker {idx} missing unique WORKER_CPU marker: {block}")
    rvv_cpus.append(int(cpu_matches[0].group(1)))
    require("VLENB=16" in block, f"RVV worker {idx} missing VLENB=16: {block}")
    require("COMPUTE=PASS INT=138 FP=42300000" in block, f"RVV worker {idx} compute failed: {block}")
    ctx_matches = [m for l in block if (m := re.fullmatch(r"CTX_SWITCH=PASS:(\d+)", l))]
    require(len(ctx_matches) == 1, f"RVV worker {idx} missing unique CTX_SWITCH=PASS:<N>: {block}")
    ctx_n = int(ctx_matches[0].group(1))
    require(ctx_n >= 4, f"RVV worker {idx} CTX_SWITCH count {ctx_n} < 4: {block}")
    rvv_ctx_counts.append(ctx_n)
    require("SIG_RVV=PASS" in block, f"RVV worker {idx} sig restore failed: {block}")

require(rvv_cpus[0] != rvv_cpus[1], f"RVV workers did not execute on distinct CPUs: {rvv_cpus}")
distinct_cpus = {f_parent, f_child, *rvv_cpus}
require(len(distinct_cpus) >= 2, f"expected >= 2 distinct CPUs across futex+RVV workers, got {sorted(distinct_cpus)}")

def parse_irqs(start_marker: str, end_prefix: str) -> dict[str, dict]:
    require(start_marker in lines, f"missing IRQ section marker {start_marker}")
    s = lines.index(start_marker) + 1
    e = next((i for i in range(s, len(lines)) if lines[i].startswith(end_prefix)), -1)
    require(e > s, f"missing end prefix {end_prefix!r} after {start_marker}")
    out: dict[str, dict] = {}
    for l in lines[s:e]:
        m = re.match(r"^\s*(\d+|IPI\d+):", l)
        if not m:
            continue
        parts = l.split()
        require(len(parts) >= 6, f"malformed IRQ row in {start_marker}: {l!r}")
        counts = [int(x) for x in parts[1:5]]
        out[l.strip()] = {
            "line": l.strip(),
            "id": m.group(1),
            "counts": counts,
            "tokens": parts,
            "chip": None if m.group(1).startswith("IPI") else parts[5],
        }
    return out

irq_before = parse_irqs("=== IRQ-BEFORE ===", "VBLK_IRQ=")
irq_cpu1 = parse_irqs("=== IRQ-AFTER-CPU1 ===", "SMP_AFFINITY_CPU2=")
irq_cpu2 = parse_irqs("=== IRQ-AFTER-CPU2 ===", "EXT4_CPU2_VERIFY=")
irq_final = parse_irqs("=== IRQ-FINAL ===", "=== RUSCV-SMP-DONE ===")

def find_row(table: dict[str, dict], needle: str) -> list[int]:
    for k, v in table.items():
        if needle in k:
            return v["counts"]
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

aia_chip = None
trace_summary = None
if mode in ("aplic", "aplic-imsic"):
    log_text = "\n".join(lines)
    require(
        "riscv-intc: 64 local interrupts mapped using AIA" in log_text,
        "AIA mode requires Linux to report 'riscv-intc: 64 local interrupts mapped using AIA'",
    )
    if mode == "aplic":
        aia_chip = "APLIC-DIRECT"
        require(
            "riscv-aplic d000000.interrupt-controller: 31 interrupts directly connected to 4 CPUs" in log_text,
            "aplic log is missing the S-level APLIC direct-delivery driver line",
        )
        require(
            "riscv: providing IPIs using SBI IPI extension" in log_text,
            "aplic mode (no IMSIC) should use the SBI IPI extension",
        )
        require(
            "riscv-imsic:" not in log_text,
            "aplic log unexpectedly contains IMSIC driver output (wrong device tree?)",
        )
    else:
        aia_chip = "APLIC-MSI-d000000.interrupt-controller"
        require(
            re.search(r"riscv-imsic: interrupt-controller@28000000: providing IPIs using interrupt 1\b", log_text),
            "aplic-imsic log is missing IMSIC IPI ownership ('providing IPIs using interrupt 1')",
        )
        require(
            re.search(
                r"riscv-imsic: interrupt-controller@28000000:.*hart-index-bits:\s*2,.*guest-index-bits:\s*3",
                log_text,
            ),
            "aplic-imsic log is missing the expected IMSIC geometry (hart-index-bits 2, guest-index-bits 3)",
        )
        require(
            "riscv-imsic: interrupt-controller@28000000: per-CPU IDs 255 at base address 0x0000000028000000" in log_text,
            "aplic-imsic log is missing the S-level IMSIC base/num-ids driver line",
        )
        require(
            "riscv-aplic d000000.interrupt-controller: 31 interrupts forwarded to MSI base 0x0000000028000000" in log_text,
            "aplic-imsic log is missing the S-level APLIC MSI-forwarding driver line",
        )
        require(
            "providing IPIs using SBI IPI extension" not in log_text,
            "aplic-imsic log fell back to the SBI IPI extension instead of IMSIC IPIs",
        )
        require(
            "riscv-plic:" not in log_text,
            "aplic-imsic log unexpectedly contains PLIC driver output (wrong device tree?)",
        )

    for label, table in (
        ("IRQ-BEFORE", irq_before),
        ("IRQ-AFTER-CPU1", irq_cpu1),
        ("IRQ-AFTER-CPU2", irq_cpu2),
        ("IRQ-FINAL", irq_final),
    ):
        for action, hwirq in (("ttyS0", "10"), ("virtio0", "8")):
            rows = [
                v for v in table.values()
                if v["chip"] is not None and action in v["tokens"][5:]
            ]
            require(
                len(rows) == 1,
                f"{label}: expected exactly one {action} IRQ row, got {[r['line'] for r in rows]}",
            )
            row = rows[0]
            require(
                row["chip"] == aia_chip,
                f"{label}: {action} IRQ chip is {row['chip']!r}, expected {aia_chip!r}: {row['line']}",
            )
            require(
                len(row["tokens"]) > 6 and row["tokens"][6] == hwirq,
                f"{label}: {action} hwirq is {row['tokens'][6:7]}, expected {hwirq}: {row['line']}",
            )

if mode == "aplic-imsic":
    require(trace_path, "aplic-imsic validation requires --validate-trace <trace.jsonl>")
    trace_file = pathlib.Path(trace_path)
    require(trace_file.is_file(), f"trace file not found: {trace_path}")
    recs = []
    last_seq = -1
    for lineno, raw in enumerate(trace_file.read_text(errors="replace").splitlines(), 1):
        if not raw.strip():
            continue
        try:
            rec = json.loads(raw)
        except ValueError as exc:
            raise SystemExit(f"ERROR: invalid JSON in trace line {lineno}: {exc}")
        seq = rec.get("seq")
        require(isinstance(seq, int) and seq > last_seq, f"trace seq not strictly increasing at line {lineno}")
        last_seq = seq
        recs.append(rec)
    require(recs, "MMIO trace is empty")

    boot_harts = [
        int(m.group(1)) for l in lines
        if (m := re.fullmatch(r"Boot HART ID\s*:\s*(\d+)\s*", l))
    ]
    require(len(boot_harts) == 1, f"expected one 'Boot HART ID' line in log, got {boot_harts}")
    boot_hart = boot_harts[0]
    require(0 <= boot_hart < 4, f"unexpected Boot HART ID {boot_hart}")
    hotplug_harts = sorted(set(range(4)) - {boot_hart})

    msip_offsets = {"0x0": 0, "0x4": 1, "0x8": 2, "0xc": 3}
    clint_msip = [
        r for r in recs
        if r.get("device") == "clint"
        and r.get("access") == "Write"
        and r.get("offset") in msip_offsets
    ]
    require(clint_msip, "trace has no CLINT msip writes")
    for r in clint_msip:
        require(r.get("width") == 4, f"CLINT msip write width {r.get('width')} != 4: {r}")
        require(r.get("status") == "Ok", f"CLINT msip write failed: {r}")
        require(
            r.get("privilege") == "Machine",
            f"CLINT msip write from non-M-mode privilege {r.get('privilege')!r}: {r}",
        )
        hart = r.get("hart_id")
        pc = r.get("pc")
        require(isinstance(hart, int) and isinstance(pc, str), f"CLINT msip write missing hart/pc: {r}")
        pc_int = int(pc, 16)
        require(
            0x0000_0000_8000_0000 <= pc_int < 0x0000_0000_8020_0000,
            f"CLINT msip write pc {pc_int:#x} is outside OpenSBI firmware (Linux starts at 0x80200000): {r}",
        )

    uart_bytes = []
    for r in recs:
        if (
            r.get("device") == "uart16550"
            and r.get("access") == "Write"
            and r.get("offset") == "0x0"
            and r.get("width") == 1
            and r.get("status") == "Ok"
        ):
            uart_bytes.append((r["seq"], int(str(r["value"]), 16) & 0xFF))
    stream = bytes(b for _, b in uart_bytes)
    marker = b"=== RUSCV-SMP-READY ==="
    require(
        stream.count(marker) == 1,
        f"expected exactly one {marker!r} UART console marker in trace, got {stream.count(marker)}",
    )
    marker_idx = stream.index(marker)
    boot_seq = uart_bytes[marker_idx + len(marker) - 1][0]

    post_msip = [r for r in clint_msip if r["seq"] > boot_seq]
    starts: dict[int, list] = collections.defaultdict(list)
    clears: dict[int, list] = collections.defaultdict(list)
    for r in post_msip:
        target = msip_offsets[r["offset"]]
        hart = r["hart_id"]
        value = int(str(r["value"]), 16)
        if value == 1:
            require(
                hart != target,
                f"post-boot CLINT msip=1 HSM broadcast targets its own hart {target}: {r}",
            )
            require(
                target in hotplug_harts,
                f"post-boot CLINT msip=1 targets boot hart {target}: {r}",
            )
            starts[target].append(r)
        elif value == 0:
            require(
                hart == target,
                f"post-boot CLINT msip clear written by hart {hart}, expected target hart {target}: {r}",
            )
            clears[target].append(r)
        else:
            require(False, f"unexpected post-boot CLINT msip value {value:#x}: {r}")

    require(
        sorted(starts) == hotplug_harts and all(len(v) == 1 for v in starts.values()),
        f"expected exactly one post-boot HSM start per hotplug hart {hotplug_harts}, got {dict(starts)}",
    )
    require(
        set(clears) <= set(hotplug_harts) and all(len(clears[t]) == 2 for t in hotplug_harts),
        f"expected offline+wake CLINT msip clears only on hotplug harts {hotplug_harts}, got {dict(clears)}",
    )
    for target in hotplug_harts:
        clear_pair = sorted(clears[target], key=lambda r: r["seq"])
        start_rec = starts[target][0]
        require(
            clear_pair[0]["seq"] < start_rec["seq"] < clear_pair[1]["seq"],
            f"hotplug hart {target} CLINT msip order is not offline-clear/start/wake-clear: "
            f"{clear_pair[0]['seq']}, {start_rec['seq']}, {clear_pair[1]['seq']}",
        )

    s_pages = [0x2800_0000 + hart * 0x8000 for hart in range(4)]
    ipi_pages = collections.Counter()
    for r in recs:
        if (
            r.get("device") == "imsic-s"
            and r.get("access") == "Write"
            and r.get("width") == 4
            and r.get("status") == "Ok"
            and r.get("offset") == "0x0"
            and r.get("privilege") == "Supervisor"
            and int(str(r.get("value")), 16) == 1
        ):
            paddr = int(str(r.get("paddr")), 16)
            require(
                paddr in s_pages,
                f"S-mode IPI doorbell write targets unexpected address {paddr:#x}: {r}",
            )
            ipi_pages[paddr] += 1
    require(
        all(ipi_pages[page] > 0 for page in s_pages),
        "expected S-mode IMSIC IPI doorbell writes (value 1) on all four S-level pages, got "
        f"{ {hex(k): v for k, v in ipi_pages.items()} }",
    )

    platform_msis = [
        r for r in recs
        if r.get("device") == "imsic-s"
        and r.get("access") == "Write"
        and r.get("width") == 4
        and r.get("status") == "Ok"
        and r.get("hart_id") is None
        and r.get("pc") is None
        and r.get("privilege") is None
        and 1 <= int(str(r.get("value")), 16) <= 255
        and int(str(r.get("paddr")), 16) in s_pages
    ]
    require(platform_msis, "trace has no APLIC-forwarded MSI writes to S-level IMSIC pages")

    trace_summary = (
        len(recs),
        boot_seq,
        [ipi_pages[page] for page in s_pages],
        len(platform_msis),
    )

print(f"    /proc/cpuinfo: processors={procs} mmu={mmus}")
print(f"    futex CPUs:    parent={f_parent} child={f_child} (rounds=16 final=32 waited={f_waited} woke={f_woke})")
print(f"    RVV workers:   cpus={rvv_cpus} ctx_switches={rvv_ctx_counts}")
print(f"    distinct CPUs: {sorted(distinct_cpus)}")
print(f"    riscv-timer:   {timer_final}")
print(f"    IPI resched:   {ipi_resched}")
print(f"    IPI call:      {ipi_call}")
print(f"    virtio0 bef:   {vblk_before}")
print(f"    virtio0 cpu1:  {vblk_cpu1}")
print(f"    virtio0 cpu2:  {vblk_cpu2}")
if aia_chip is not None:
    print(f"    AIA mode:      {mode}, UART/virtio IRQ chip={aia_chip}")
if trace_summary is not None:
    nrec, boot_seq, ipi_per_hart, nplatform = trace_summary
    print(f"    MSI trace:     {nrec} records; boot marker seq={boot_seq}")
    print(f"    IMSIC-S IPIs:  doorbell value=1 writes per Hart={ipi_per_hart}")
    print(f"    APLIC S MSIs:  {nplatform} Platform-origin doorbell writes")
    print(f"    CLINT msip:    3 hotplug HSM starts + 6 clears, all M-mode OpenSBI; no S-mode IPI msip writes")
PY
}

AIA_MODE="none"
VALIDATE_LOG=""
VALIDATE_TRACE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --aia)
            if [ $# -lt 2 ]; then
                echo "usage: $0 [--aia none|aplic|aplic-imsic] [--validate-log <path> [--validate-trace <trace.jsonl>]]" >&2
                exit 2
            fi
            AIA_MODE="$2"
            shift 2
            ;;
        --validate-log)
            if [ $# -lt 2 ]; then
                echo "usage: $0 [--aia none|aplic|aplic-imsic] [--validate-log <path> [--validate-trace <trace.jsonl>]]" >&2
                exit 2
            fi
            VALIDATE_LOG="$2"
            shift 2
            ;;
        --validate-trace)
            if [ $# -lt 2 ]; then
                echo "usage: $0 [--aia none|aplic|aplic-imsic] [--validate-log <path> [--validate-trace <trace.jsonl>]]" >&2
                exit 2
            fi
            VALIDATE_TRACE="$2"
            shift 2
            ;;
        *)
            echo "usage: $0 [--aia none|aplic|aplic-imsic] [--validate-log <path> [--validate-trace <trace.jsonl>]]" >&2
            exit 2
            ;;
    esac
done

case "$AIA_MODE" in
    none|aplic|aplic-imsic) ;;
    *)
        echo "error: invalid --aia mode '$AIA_MODE': expected none, aplic, or aplic-imsic" >&2
        exit 2
        ;;
esac

if [ -n "$VALIDATE_LOG" ]; then
    validate_smp_log "$VALIDATE_LOG" "$AIA_MODE" "$VALIDATE_TRACE"
    exit 0
fi
if [ -n "$VALIDATE_TRACE" ]; then
    echo "error: --validate-trace requires --validate-log" >&2
    exit 2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AIA_DTS="$REPO_ROOT/docs/platforms/ruscv-virt-4cpu.dts"
SIM_AIA_ARGS=()
case "$AIA_MODE" in
    aplic)
        AIA_DTS="$REPO_ROOT/docs/platforms/ruscv-virt-4cpu-aplic.dts"
        SIM_AIA_ARGS=(--aia aplic)
        ;;
    aplic-imsic)
        AIA_DTS="$REPO_ROOT/docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts"
        SIM_AIA_ARGS=(--aia aplic-imsic)
        ;;
esac
if [ "$AIA_MODE" != "none" ]; then
    echo "==> AIA mode: $AIA_MODE ($(basename "$AIA_DTS"))"
fi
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

assemble_static_elf() {
    local src_s="$1" out_elf="$2" mem_extra="${3:-4096}"
    local base="${out_elf%.elf}"
    if [ "$RVV_ASM_MODE" = "llvm" ]; then
        llvm-mc --triple=riscv64 --mattr=+a,+v,+m,+f,+d,-c --filetype=obj \
            "$src_s" -o "${base}.o"
        llvm-objcopy -O binary -j .text "${base}.o" "${base}.bin"
    else
        "${RISCV_PREFIX}as" -march=rv64imafdv -mno-relax "$src_s" -o "${base}.o"
        "${RISCV_PREFIX}ld" -Ttext=0x10000 "${base}.o" -o "${base}.linked"
        "${RISCV_PREFIX}objcopy" -O binary -j .text "${base}.linked" "${base}.bin"
    fi
    python3 - "${base}.bin" "$out_elf" "$mem_extra" <<'PY'
import pathlib, struct, sys
payload = pathlib.Path(sys.argv[1]).read_bytes()
mem_extra = int(sys.argv[3])
ehdr = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01" + b"\x00" * 9, 2, 243, 1, 0x10000, 64, 0, 4, 64, 56, 1, 0, 0, 0)
phdr = struct.pack("<IIQQQQQQ", 1, 7, 0x1000, 0x10000, 0x10000, len(payload), len(payload) + mem_extra, 0x1000)
pathlib.Path(sys.argv[2]).write_bytes(ehdr + phdr + b"\x00" * (0x1000 - len(ehdr) - len(phdr)) + payload)
PY
    chmod +x "$out_elf"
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
assemble_static_elf "$WORKDIR/rvv_user_test.s" "$WORKDIR/rvv_user_test" 4096

# Minimal RV64 static binary: real Linux SYS_futex(98) FUTEX_WAIT_PRIVATE /
# FUTEX_WAKE_PRIVATE ping-pong across two clone()'d threads pinned to CPU 0 and
# CPU 2 via SYS_sched_setaffinity(122) and observed via SYS_getcpu(168).
cat > "$WORKDIR/futex_cpu_test.s" <<'ASM'
.section .text
.global _start

.equ SYS_write,             64
.equ SYS_exit,              93
.equ SYS_exit_group,        94
.equ SYS_futex,             98
.equ SYS_sched_setaffinity, 122
.equ SYS_getcpu,            168
.equ SYS_clone,             220

.equ FUTEX_WAIT_PRIVATE,    128
.equ FUTEX_WAKE_PRIVATE,    129
.equ ERR_EINTR,             -4
.equ ERR_EAGAIN,            -11
.equ CLONE_THREAD_FLAGS,    0x00010f00  # VM|FS|FILES|SIGHAND|THREAD

# Fixed writable data layout inside PT_LOAD (0x10000..0x20000)
.equ DATA_BASE,             0x12000
.equ OFF_FUTEX_WORD,        0
.equ OFF_DONE_FLAG,         4
.equ OFF_PARENT_CPU,        8
.equ OFF_CHILD_CPU,         12
.equ OFF_MASK,              16
.equ OFF_CHILD_READY,       24
.equ OFF_CHILD_WAITED,      32
.equ OFF_CHILD_WAKES,       40
.equ OFF_OUTBUF,            64
.equ OFF_CHILD_OUTBUF,      320
.equ OFF_NUMBUF,            576
.equ OFF_CHILD_NUMBUF,      608
.equ CHILD_STACK_TOP,       0x1f000

.equ ROUNDS,                16
.equ SPIN_DELAY,            50000

_start:
    # Pin parent thread to CPU 0
    li      s0, DATA_BASE
    li      s6, 0                   # parent waited (a0 == 0 from FUTEX_WAIT)
    li      s7, 0                   # parent wakes (sum of a0 > 0 from FUTEX_WAKE)
    li      t0, 1
    sd      t0, OFF_MASK(s0)
    li      a0, 0
    li      a1, 8
    addi    a2, s0, OFF_MASK
    li      a7, SYS_sched_setaffinity
    ecall
    bltz    a0, fail_exit

    # Read parent CPU via SYS_getcpu
    addi    a0, s0, OFF_PARENT_CPU
    li      a1, 0
    li      a2, 0
    li      a7, SYS_getcpu
    ecall
    bltz    a0, fail_exit

    # Initialize shared futex state
    sw      zero, OFF_FUTEX_WORD(s0)
    sw      zero, OFF_DONE_FLAG(s0)
    sw      zero, OFF_CHILD_READY(s0)
    sd      zero, OFF_CHILD_WAITED(s0)
    sd      zero, OFF_CHILD_WAKES(s0)
    fence   rw, rw

    # Spawn child thread sharing address space
    li      a0, CLONE_THREAD_FLAGS
    li      a1, CHILD_STACK_TOP
    li      a2, 0
    li      a3, 0
    li      a4, 0
    li      a7, SYS_clone
    ecall
    bltz    a0, fail_exit
    beqz    a0, child_entry

    # Wait until child finishes pinning & getcpu via FUTEX_WAIT_PRIVATE
wait_child_ready:
    fence   rw, rw
    lw      t1, OFF_CHILD_READY(s0)
    li      t2, 1
    beq     t1, t2, parent_start
    li      t2, 2
    beq     t1, t2, fail_exit
    addi    a0, s0, OFF_CHILD_READY
    li      a1, FUTEX_WAIT_PRIVATE
    li      a2, 0
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    beqz    a0, parent_ready_slept
    li      t3, ERR_EAGAIN
    beq     a0, t3, wait_child_ready
    li      t3, ERR_EINTR
    beq     a0, t3, wait_child_ready
    j       parent_futex_wait_fail
parent_ready_slept:
    addi    s6, s6, 1
    j       wait_child_ready

parent_start:
    # Parent loop: for i in 0..ROUNDS: wait until word == 2*i, set 2*i+1, wake
    li      s1, 0
parent_loop:
    li      t0, ROUNDS
    bge     s1, t0, parent_done
    slli    s2, s1, 1               # expected = 2*i
parent_wait:
    fence   rw, rw
    lw      t1, OFF_FUTEX_WORD(s0)
    beq     t1, s2, parent_step
    addi    a0, s0, OFF_FUTEX_WORD
    li      a1, FUTEX_WAIT_PRIVATE
    mv      a2, t1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    beqz    a0, parent_wait_slept
    li      t3, ERR_EAGAIN
    beq     a0, t3, parent_wait
    li      t3, ERR_EINTR
    beq     a0, t3, parent_wait
    j       parent_futex_wait_fail
parent_wait_slept:
    addi    s6, s6, 1
    j       parent_wait
parent_step:
    # Short deterministic delay so the peer enters kernel FUTEX_WAIT before wake
    li      t3, SPIN_DELAY
parent_spin:
    addi    t3, t3, -1
    bnez    t3, parent_spin
    addi    t2, s2, 1               # next = 2*i + 1
    sw      t2, OFF_FUTEX_WORD(s0)
    fence   rw, rw
    addi    a0, s0, OFF_FUTEX_WORD
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    bltz    a0, parent_futex_wake_fail
    add     s7, s7, a0
    addi    s1, s1, 1
    j       parent_loop

parent_done:
    # Wait for child to signal done_flag == 1 via FUTEX_WAIT_PRIVATE
wait_child_done:
    fence   rw, rw
    lw      t1, OFF_DONE_FLAG(s0)
    bnez    t1, verify_result
    addi    a0, s0, OFF_DONE_FLAG
    li      a1, FUTEX_WAIT_PRIVATE
    li      a2, 0
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    beqz    a0, parent_done_slept
    li      t3, ERR_EAGAIN
    beq     a0, t3, wait_child_done
    li      t3, ERR_EINTR
    beq     a0, t3, wait_child_done
    j       parent_futex_wait_fail
parent_done_slept:
    addi    s6, s6, 1
    j       wait_child_done

verify_result:
    fence   rw, rw
    li      t2, 1
    bne     t1, t2, fail_exit
    lw      t0, OFF_FUTEX_WORD(s0)
    li      t1, ROUNDS * 2
    bne     t0, t1, fail_exit
    lw      s3, OFF_PARENT_CPU(s0)
    lw      s4, OFF_CHILD_CPU(s0)
    beq     s3, s4, fail_exit

    # Combine parent and child kernel-mediated sleep/wake counts
    ld      t0, OFF_CHILD_WAITED(s0)
    add     s6, s6, t0
    ld      t1, OFF_CHILD_WAKES(s0)
    add     s7, s7, t1
    beqz    s6, fail_no_activity
    beqz    s7, fail_no_activity

    # Format: "FUTEX_PASS:rounds=16:final=32:parent_cpu=<d>:child_cpu=<d>:waited=<N>:woke=<M>\n"
    addi    s5, s0, OFF_OUTBUF
    la      a0, msg_prefix
    mv      a1, s5
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s3
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    mv      a1, a0
    la      a0, msg_mid
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s4
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    mv      a1, a0
    la      a0, msg_waited
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s6
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    mv      a1, a0
    la      a0, msg_woke
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s7
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    li      t2, 10
    sb      t2, 0(a0)
    addi    t1, a0, 1
    sub     a2, t1, s5
    li      a0, 1
    mv      a1, s5
    li      a7, SYS_write
    ecall

    li      a0, 0
    li      a7, SYS_exit_group
    ecall

parent_futex_wait_fail:
    mv      s8, a0
    addi    s5, s0, OFF_OUTBUF
    la      a0, msg_fail_wait
    j       parent_emit_errno

parent_futex_wake_fail:
    mv      s8, a0
    addi    s5, s0, OFF_OUTBUF
    la      a0, msg_fail_wake

parent_emit_errno:
    mv      a1, s5
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s8
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    li      t2, 10
    sb      t2, 0(a0)
    addi    t1, a0, 1
    sub     a2, t1, s5
    li      a0, 1
    mv      a1, s5
    li      a7, SYS_write
    ecall
    li      a0, 1
    li      a7, SYS_exit_group
    ecall

fail_no_activity:
    addi    s5, s0, OFF_OUTBUF
    la      a0, msg_fail_no_act
    mv      a1, s5
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s6
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    mv      a1, a0
    la      a0, msg_fail_woke_sep
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s7
    addi    a2, s0, OFF_NUMBUF
    jal     ra, write_i64_dec
    li      t2, 10
    sb      t2, 0(a0)
    addi    t1, a0, 1
    sub     a2, t1, s5
    li      a0, 1
    mv      a1, s5
    li      a7, SYS_write
    ecall
    li      a0, 1
    li      a7, SYS_exit_group
    ecall

child_entry:
    li      s0, DATA_BASE
    li      s6, 0                   # child waited
    li      s7, 0                   # child wakes
    li      t0, 4                   # CPU 2 mask (1 << 2)
    sd      t0, OFF_MASK(s0)
    li      a0, 0
    li      a1, 8
    addi    a2, s0, OFF_MASK
    li      a7, SYS_sched_setaffinity
    ecall
    bltz    a0, child_fail

    addi    a0, s0, OFF_CHILD_CPU
    li      a1, 0
    li      a2, 0
    li      a7, SYS_getcpu
    ecall
    bltz    a0, child_fail

    # Notify parent that child is pinned and CPU ID is recorded
    fence   rw, rw
    li      t0, 1
    sw      t0, OFF_CHILD_READY(s0)
    fence   rw, rw
    addi    a0, s0, OFF_CHILD_READY
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    bltz    a0, child_futex_wake_fail
    add     s7, s7, a0

    # Child loop: for i in 0..ROUNDS: wait until word == 2*i+1, set 2*i+2, wake
    li      s1, 0
child_loop:
    li      t0, ROUNDS
    bge     s1, t0, child_done
    slli    s2, s1, 1
    addi    s2, s2, 1               # expected = 2*i + 1
child_wait:
    fence   rw, rw
    lw      t1, OFF_FUTEX_WORD(s0)
    beq     t1, s2, child_step
    addi    a0, s0, OFF_FUTEX_WORD
    li      a1, FUTEX_WAIT_PRIVATE
    mv      a2, t1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    beqz    a0, child_wait_slept
    li      t3, ERR_EAGAIN
    beq     a0, t3, child_wait
    li      t3, ERR_EINTR
    beq     a0, t3, child_wait
    j       child_futex_wait_fail
child_wait_slept:
    addi    s6, s6, 1
    j       child_wait
child_step:
    li      t3, SPIN_DELAY
child_spin:
    addi    t3, t3, -1
    bnez    t3, child_spin
    addi    t2, s2, 1               # next = 2*i + 2
    sw      t2, OFF_FUTEX_WORD(s0)
    fence   rw, rw
    addi    a0, s0, OFF_FUTEX_WORD
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    bltz    a0, child_futex_wake_fail
    add     s7, s7, a0
    addi    s1, s1, 1
    j       child_loop

child_done:
    sd      s6, OFF_CHILD_WAITED(s0)
    sd      s7, OFF_CHILD_WAKES(s0)
    fence   rw, rw
    li      t0, 1
    sw      t0, OFF_DONE_FLAG(s0)
    fence   rw, rw
    addi    a0, s0, OFF_DONE_FLAG
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    bltz    a0, child_futex_wake_fail
    li      a0, 0
    li      a7, SYS_exit
    ecall

child_futex_wait_fail:
    mv      s8, a0
    addi    s5, s0, OFF_CHILD_OUTBUF
    la      a0, msg_fail_wait
    j       child_emit_errno

child_futex_wake_fail:
    mv      s8, a0
    addi    s5, s0, OFF_CHILD_OUTBUF
    la      a0, msg_fail_wake

child_emit_errno:
    mv      a1, s5
    jal     ra, copy_cstr
    mv      a1, a0
    mv      a0, s8
    addi    a2, s0, OFF_CHILD_NUMBUF
    jal     ra, write_i64_dec
    li      t2, 10
    sb      t2, 0(a0)
    addi    t1, a0, 1
    sub     a2, t1, s5
    li      a0, 1
    mv      a1, s5
    li      a7, SYS_write
    ecall
    li      t0, 2
    sw      t0, OFF_CHILD_READY(s0)
    sw      t0, OFF_DONE_FLAG(s0)
    fence   rw, rw
    addi    a0, s0, OFF_DONE_FLAG
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    li      a0, 1
    li      a7, SYS_exit
    ecall

child_fail:
    li      t0, 2
    sw      t0, OFF_CHILD_READY(s0)
    sw      t0, OFF_DONE_FLAG(s0)
    fence   rw, rw
    addi    a0, s0, OFF_CHILD_READY
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    addi    a0, s0, OFF_DONE_FLAG
    li      a1, FUTEX_WAKE_PRIVATE
    li      a2, 1
    li      a3, 0
    li      a4, 0
    li      a5, 0
    li      a7, SYS_futex
    ecall
    li      a0, 1
    li      a7, SYS_exit
    ecall

fail_exit:
    addi    s5, s0, OFF_OUTBUF
    la      a0, msg_fail_verify
    mv      a1, s5
    jal     ra, copy_cstr
    sub     a2, a0, s5
    li      a0, 1
    mv      a1, s5
    li      a7, SYS_write
    ecall
    li      a0, 1
    li      a7, SYS_exit_group
    ecall

# a0 = src nul-terminated string, a1 = dst -> returns a0 = updated dst
copy_cstr:
    lbu     t0, 0(a0)
    beqz    t0, 1f
    sb      t0, 0(a1)
    addi    a0, a0, 1
    addi    a1, a1, 1
    j       copy_cstr
1:
    mv      a0, a1
    ret

# a0 = signed i64, a1 = dst, a2 = 32-byte scratch -> returns a0 = updated dst
write_i64_dec:
    bgez    a0, 1f
    li      t0, 45                  # '-'
    sb      t0, 0(a1)
    addi    a1, a1, 1
    neg     a0, a0
1:
    bnez    a0, 2f
    li      t0, 48                  # '0'
    sb      t0, 0(a1)
    addi    a0, a1, 1
    ret
2:
    mv      t0, a2
    li      t1, 10
3:
    remu    t2, a0, t1
    divu    a0, a0, t1
    addi    t2, t2, 48
    sb      t2, 0(t0)
    addi    t0, t0, 1
    bnez    a0, 3b
4:
    addi    t0, t0, -1
    lbu     t2, 0(t0)
    sb      t2, 0(a1)
    addi    a1, a1, 1
    bne     t0, a2, 4b
    mv      a0, a1
    ret

msg_prefix:
    .asciz "FUTEX_PASS:rounds=16:final=32:parent_cpu="
msg_mid:
    .asciz ":child_cpu="
msg_waited:
    .asciz ":waited="
msg_woke:
    .asciz ":woke="
msg_fail_wait:
    .asciz "FUTEX_FAIL: wait_errno="
msg_fail_wake:
    .asciz "FUTEX_FAIL: wake_errno="
msg_fail_no_act:
    .asciz "FUTEX_FAIL: zero_kernel_activity waited="
msg_fail_woke_sep:
    .asciz " woke="
msg_fail_verify:
    .asciz "FUTEX_FAIL: verification_failed\n"
ASM
assemble_static_elf "$WORKDIR/futex_cpu_test.s" "$WORKDIR/futex_cpu_test" 65536

# Minimal RV64 static helper: pins self to CPU <argv[1]> via sched_setaffinity,
# verifies via getcpu, prints "WORKER_CPU=<cpu>\n", then execve(argv[2], ...).
cat > "$WORKDIR/cpu_pin_exec.s" <<'ASM'
.section .text
.global _start

.equ SYS_write,             64
.equ SYS_exit_group,        94
.equ SYS_sched_setaffinity, 122
.equ SYS_getcpu,            168
.equ SYS_execve,            221

.equ DATA_BASE,             0x12000
.equ OFF_MASK,              0
.equ OFF_CPU,               8
.equ OFF_OUT,               16

_start:
    ld      s0, 0(sp)               # argc
    li      t0, 3
    blt     s0, t0, fail_exit
    ld      s1, 16(sp)              # argv[1] = cpu digit
    ld      s2, 24(sp)              # argv[2] = program
    addi    s3, sp, 24              # new argv = &argv[2]
    slli    t1, s0, 3
    add     s4, sp, t1
    addi    s4, s4, 16              # envp = sp + 8*(argc + 2)

    lbu     s5, 0(s1)
    addi    s5, s5, -48             # requested cpu
    li      t0, 8
    bgeu    s5, t0, fail_exit

    li      s6, DATA_BASE
    li      t0, 1
    sll     t0, t0, s5
    sd      t0, OFF_MASK(s6)

    li      a0, 0
    li      a1, 8
    addi    a2, s6, OFF_MASK
    li      a7, SYS_sched_setaffinity
    ecall
    bltz    a0, fail_exit

    addi    a0, s6, OFF_CPU
    li      a1, 0
    li      a2, 0
    li      a7, SYS_getcpu
    ecall
    bltz    a0, fail_exit
    lw      t1, OFF_CPU(s6)
    bne     t1, s5, fail_exit

    addi    a1, s6, OFF_OUT
    la      t0, msg_cpu
    mv      t2, a1
copy_loop:
    lbu     t3, 0(t0)
    beqz    t3, finish_msg
    sb      t3, 0(t2)
    addi    t0, t0, 1
    addi    t2, t2, 1
    j       copy_loop
finish_msg:
    addi    t3, t1, 48
    sb      t3, 0(t2)
    li      t3, 10
    sb      t3, 1(t2)
    addi    t2, t2, 2
    sub     a2, t2, a1
    li      a0, 1
    li      a7, SYS_write
    ecall

    mv      a0, s2
    mv      a1, s3
    mv      a2, s4
    li      a7, SYS_execve
    ecall

fail_exit:
    li      a0, 127
    li      a7, SYS_exit_group
    ecall

msg_cpu:
    .asciz "WORKER_CPU="
ASM
assemble_static_elf "$WORKDIR/cpu_pin_exec.s" "$WORKDIR/cpu_pin_exec" 16384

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
    local init_script="$1" out_cpio="$2"
    shift 2
    local root="$WORKDIR/initramfs_$(basename "$out_cpio")"
    mkdir -p "$root"/{bin,sbin,dev,proc,sys,tmp,mnt,lib/modules}
    cp "$BUSYBOX_BIN" "$root/bin/busybox"
    chmod +x "$root/bin/busybox"
    for app in sh mount umount insmod ls cat dd sync uname dmesg poweroff echo head mkdir sleep true grep awk wc sed tr cut cmp sha256sum printf; do
        ln -sf busybox "$root/bin/$app"
    done
    for extra_bin in "$@"; do
        cp "$extra_bin" "$root/bin/$(basename "$extra_bin")"
        chmod +x "$root/bin/$(basename "$extra_bin")"
    done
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
compile_dtb "$AIA_DTS" "$WORKDIR/opensbi_4cpu.dtb"

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_DYNAMIC" --cpus 4 --isa rva23s64 --ram-size 128M \
    "${SIM_AIA_ARGS[@]}" \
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
echo "==> [2/3] 4-hart Alpine Linux 6.12.120 SMP (fw_jump + affinity + RVV + futex + ext4 + hotplug)"
INITRD_START="0x85000000"
dd if=/dev/zero of="$WORKDIR/smp_ext4.img" bs=1M count=8 2>/dev/null
"$MKFS_EXT4" -q -F "$WORKDIR/smp_ext4.img"

cat > "$WORKDIR/init_smp.sh" <<'EOF'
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

echo "=== RUSCV-SMP-READY ==="
uname -a
echo "=== CPUINFO-BEGIN ==="
cat /proc/cpuinfo
echo "=== CPUINFO-END ==="

insmod /lib/modules/virtio_ring.ko || fail "EXT4_FAIL: insmod virtio_ring failed"
insmod /lib/modules/virtio.ko || fail "EXT4_FAIL: insmod virtio failed"
insmod /lib/modules/virtio_mmio.ko || fail "EXT4_FAIL: insmod virtio_mmio failed"
insmod /lib/modules/virtio_blk.ko || fail "EXT4_FAIL: insmod virtio_blk failed"
mount -t ext4 /dev/vda /mnt || fail "EXT4_FAIL: mount /dev/vda failed"
grep -q '^/dev/vda /mnt ext4 ' /proc/mounts || fail "EXT4_FAIL: /dev/vda is not mounted as ext4 in /proc/mounts"
echo "EXT4_MOUNT_VERIFIED=ext4"

# Build deterministic non-trivial 64 KiB payloads for byte-exact ext4 verification.
make_pattern() {
    tag="$1"
    out="$2"
    i=0
    : > "$out" || fail "EXT4_FAIL: cannot create pattern $out"
    while [ "$i" -lt 1024 ]; do
        printf "%s-%04d-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz\n" "$tag" "$i" >> "$out" || fail "EXT4_FAIL: pattern write failed"
        i=$((i + 1))
    done
}
make_pattern "C1" /tmp/p1.bin
make_pattern "C2" /tmp/p2.bin
make_pattern "CC" /tmp/p_conc.bin

echo "=== IRQ-BEFORE ==="
cat /proc/interrupts

VBLK_IRQ="$(awk '/virtio0/ {sub(":", "", $1); print $1}' /proc/interrupts)"
[ -n "$VBLK_IRQ" ] || fail "EXT4_FAIL: virtio0 IRQ not found in /proc/interrupts"
echo "VBLK_IRQ=$VBLK_IRQ"

# Migrate virtio0 PLIC IRQ onto CPU 1 (mask 0x2) and perform verified ext4 write/fsync/read
echo 2 > "/proc/irq/$VBLK_IRQ/smp_affinity" || fail "EXT4_FAIL: set smp_affinity=2 failed"
echo "SMP_AFFINITY_CPU1=$(cat /proc/irq/$VBLK_IRQ/smp_affinity)"
dd if=/tmp/p1.bin of=/mnt/cpu1_io.bin bs=4096 conv=fsync 2>&1 || fail "EXT4_FAIL: cpu1 dd write failed"
sync || fail "EXT4_FAIL: cpu1 sync failed"
dd if=/mnt/cpu1_io.bin of=/tmp/p1_rb.bin bs=4096 2>&1 || fail "EXT4_FAIL: cpu1 dd read failed"
cmp /tmp/p1.bin /tmp/p1_rb.bin || fail "EXT4_FAIL: cpu1 payload mismatch"
echo "=== IRQ-AFTER-CPU1 ==="
cat /proc/interrupts
echo "EXT4_CPU1_VERIFY=PASS"

# Migrate virtio0 PLIC IRQ onto CPU 2 (mask 0x4) and perform verified ext4 write/fsync/read
echo 4 > "/proc/irq/$VBLK_IRQ/smp_affinity" || fail "EXT4_FAIL: set smp_affinity=4 failed"
echo "SMP_AFFINITY_CPU2=$(cat /proc/irq/$VBLK_IRQ/smp_affinity)"
dd if=/tmp/p2.bin of=/mnt/cpu2_io.bin bs=4096 conv=fsync 2>&1 || fail "EXT4_FAIL: cpu2 dd write failed"
sync || fail "EXT4_FAIL: cpu2 sync failed"
dd if=/mnt/cpu2_io.bin of=/tmp/p2_rb.bin bs=4096 2>&1 || fail "EXT4_FAIL: cpu2 dd read failed"
cmp /tmp/p2.bin /tmp/p2_rb.bin || fail "EXT4_FAIL: cpu2 payload mismatch"
echo "=== IRQ-AFTER-CPU2 ==="
cat /proc/interrupts
echo "EXT4_CPU2_VERIFY=PASS"

# Keep /mnt mounted so verified ext4 I/O runs CONCURRENTLY with pipes, futex, and RVV workers.
echo "=== PARALLEL-STRESS-BEGIN ==="
pipe_worker() {
    id="$1"
    seq_sum="$( (i=1; sum=0; while [ "$i" -le 40 ]; do sum=$((sum + i)); i=$((i + 1)); done; echo "$sum") | cat )"
    echo "WORKER_${id}_SUM=$seq_sum"
}
ext4_worker() {
    dd if=/tmp/p_conc.bin of=/mnt/conc_io.bin bs=4096 conv=fsync 2>&1 || { echo "EXT4_FAIL: concurrent dd write failed"; return 1; }
    sync || { echo "EXT4_FAIL: concurrent sync failed"; return 1; }
    dd if=/mnt/conc_io.bin of=/tmp/p_conc_rb.bin bs=4096 2>&1 || { echo "EXT4_FAIL: concurrent dd read failed"; return 1; }
    cmp /tmp/p_conc.bin /tmp/p_conc_rb.bin || { echo "EXT4_FAIL: concurrent payload mismatch"; return 1; }
    echo "CONCURRENT_EXT4=PASS"
}

pipe_worker 0 > /tmp/w0.out & p0=$!
pipe_worker 1 > /tmp/w1.out & p1=$!
pipe_worker 2 > /tmp/w2.out & p2=$!
pipe_worker 3 > /tmp/w3.out & p3=$!
ext4_worker > /tmp/ext4_conc.out & e0=$!
/bin/futex_cpu_test > /tmp/futex.out & f0=$!
/bin/cpu_pin_exec 1 /bin/rvv_user_test > /tmp/rvv1.out & r1=$!
/bin/cpu_pin_exec 3 /bin/rvv_user_test > /tmp/rvv2.out & r2=$!

wait $p0; rc0=$?
wait $p1; rc1=$?
wait $p2; rc2=$?
wait $p3; rc3=$?
wait $e0; erc=$?
wait $f0; frc=$?
wait $r1; rrc1=$?
wait $r2; rrc2=$?

cat /tmp/w0.out /tmp/w1.out /tmp/w2.out /tmp/w3.out
cat /tmp/ext4_conc.out
cat /tmp/futex.out
echo "=== RVV_WORKER_1_START ==="
cat /tmp/rvv1.out
echo "=== RVV_WORKER_1_END ==="
echo "=== RVV_WORKER_2_START ==="
cat /tmp/rvv2.out
echo "=== RVV_WORKER_2_END ==="
echo "PARALLEL_RC=$rc0:$rc1:$rc2:$rc3:$erc:$frc:$rrc1:$rrc2"

sync || fail "EXT4_FAIL: final sync failed"
umount /mnt || fail "EXT4_FAIL: umount /mnt failed"
if grep -q '^/dev/vda /mnt ' /proc/mounts; then
    fail "EXT4_FAIL: /dev/vda still mounted after umount"
fi
echo "EXT4_UMOUNT=PASS"

# CPU hotplug offline/online via OpenSBI HSM (hart_stop / hart_start)
echo "=== HOTPLUG-BEGIN ==="
for cpu in 1 2 3; do
    echo 0 > "/sys/devices/system/cpu/cpu${cpu}/online" || fail "HOTPLUG_FAIL: cpu${cpu} offline write failed"
    off_state="$(cat /sys/devices/system/cpu/cpu${cpu}/online)"
    echo "CPU${cpu}_OFFLINE=$off_state"
    echo 1 > "/sys/devices/system/cpu/cpu${cpu}/online" || fail "HOTPLUG_FAIL: cpu${cpu} online write failed"
    on_state="$(cat /sys/devices/system/cpu/cpu${cpu}/online)"
    echo "CPU${cpu}_ONLINE=$on_state"
done

echo "=== IRQ-FINAL ==="
cat /proc/interrupts
echo "=== RUSCV-SMP-DONE ==="
poweroff -f
EOF

build_initramfs "$WORKDIR/init_smp.sh" "$WORKDIR/initramfs_smp.cpio.gz" \
    "$WORKDIR/rvv_user_test" "$WORKDIR/futex_cpu_test" "$WORKDIR/cpu_pin_exec"
compile_dtb "$AIA_DTS" "$WORKDIR/linux_4cpu.dtb" "$INITRD_START" "$WORKDIR/initramfs_smp.cpio.gz"

TRACE_ARGS=()
MSI_TRACE=""
if [ "$AIA_MODE" = "aplic-imsic" ]; then
    MSI_TRACE="$WORKDIR/linux_smp_trace.jsonl"
    TRACE_ARGS=(--trace-mmio "$MSI_TRACE" --trace-mmio-filter "0x02000000..0x28020000")
fi

T0="$(now_ns)"
"$SIM_BIN" run \
    --raw "$FW_JUMP" --cpus 4 --isa rva23s64 --ram-size 128M \
    "${SIM_AIA_ARGS[@]}" \
    --dtb "$WORKDIR/linux_4cpu.dtb" --dtb-addr 0x87000000 \
    --kernel "$WORKDIR/Image" \
    --initrd "$WORKDIR/initramfs_smp.cpio.gz" --initrd-addr "$INITRD_START" \
    --disk "$WORKDIR/smp_ext4.img" --console \
    "${TRACE_ARGS[@]}" \
    --max-cycles 6000000000 < /dev/null > "$WORKDIR/linux_smp.log"
T1="$(now_ns)"

validate_smp_log "$WORKDIR/linux_smp.log" "$AIA_MODE" "$MSI_TRACE"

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
compile_dtb "$AIA_DTS" "$WORKDIR/replay_4cpu.dtb" "$INITRD_START" "$WORKDIR/initramfs_replay.cpio.gz"

REPLAY_LOG="$WORKDIR/smp_inputs.jsonl"
python3 - "$SIM_BIN" "$FW_JUMP" "$WORKDIR/replay_4cpu.dtb" "$WORKDIR/Image" "$WORKDIR/initramfs_replay.cpio.gz" "$INITRD_START" "$REPLAY_LOG" "$WORKDIR/replay_rec.log" "$AIA_MODE" <<'PY'
import pathlib, subprocess, sys
sim_bin, fw_jump, dtb, kernel, initrd, initrd_start, rec_path, log_path, aia_mode = sys.argv[1:]
aia_args = [] if aia_mode == "none" else ["--aia", aia_mode]
cmd = [
    sim_bin, "run",
    "--raw", fw_jump,
    "--cpus", "4", "--smp-slice", "64",
    "--isa", "rva23s64", "--ram-size", "128M",
    *aia_args,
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
        "${SIM_AIA_ARGS[@]}" \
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
