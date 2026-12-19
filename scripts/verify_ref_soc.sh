#!/usr/bin/env bash
# Milestone 8-B end-to-end verification for `ruscv-ref-soc`:
#   Session 1 (one continuous run across 3 full resets, with crg-syscon MMIO trace):
#     1. Cold POR boot at 0x0001_0000 -> BootROM -> OpenSBI v1.9 fw_dynamic ->
#        4-hart Alpine linux-lts-6.12.120-r0 SMP (4 online sv57 CPUs, timers/IPIs),
#        out-of-tree ruscv_ref_dma.ko (vermagic matching Alpine APK reference .ko)
#        executing COPY / XOR_KEY / CRC32_COPY DMA transfers with verified IEEE
#        CRC32 triplet and PLIC IRQ 16 increments (>= 3) in /proc/interrupts,
#        then warm reboot -f.
#     2. Warm SW_RESET re-entry: BootROM prints reset_cause=SW_RESET (0x2) & tight
#        mtime reset, simulator crg-syscon trace proves monotonic virtual_time
#        with reset CLINT.mtime, Linux verifies RESET_CAUSE == 0x2, arms CrgSyscon
#        hardware watchdog, and spins until WDT expires.
#     3. Watchdog WDT_RESET re-entry: BootROM prints reset_cause=WDT_RESET (0x3) &
#        tight mtime reset, simulator crg-syscon trace proves monotonic virtual_time
#        with reset CLINT.mtime, Linux verifies RESET_CAUSE == 0x3, and performs
#        clean poweroff -f (exit code 0).
#   Session 2 (deterministic interactive input record & replay on ruscv-ref-soc):
#     Records a UART command session checking RESET_CAUSE, loading ruscv_ref_dma.ko,
#     and reading /proc/interrupts, replays twice with --replay-inputs, validates
#     real exit status + un-echoable completion marker + CRC triplet + PLIC IRQ row,
#     and asserts record == replay1 == replay2 byte-identical.
#
# Supports `--validate-log <path> [--validate-trace <trace.jsonl>]` to run only
# the strict validator (for negative testing against synthetic failing logs/traces).
#
# Reuses ONLY already-pinned artifacts (zero new pin changes).
# All build/temp state stays under $PWD/target/ (never /tmp).

set -euo pipefail

validate_ref_soc_log() {
    local log_path="$1"
    local trace_path="${2:-}"
    python3 - "$log_path" "$trace_path" <<'PY'
import json, pathlib, re, sys

EXPECTED_CRC_COPY = 0x401175E6
EXPECTED_CRC_XOR = 0x44F7520D
EXPECTED_CRC32 = 0x3814F010
EXPECTED_CAUSES = [("POR", 1), ("SW_RESET", 2), ("WDT_RESET", 3)]
EXPECTED_WDT_LOAD = 10_000_000
MAX_ROM_MTIME = 0x1000
MIN_LINUX_MTIME = 0x10000
SELFTEST_RE = re.compile(
    r"^(?:\[\s*\d+\.\d+\]\s+)?ruscv_ref_dma: SELFTEST PASS "
    r"dev_id=0x5256444d version=0x00010000 transfers=3 "
    r"xfer_count=(\d+) irqs=(\d+) virq=(\d+) "
    r"crc_copy=(0x[0-9a-f]{8}) crc_xor=(0x[0-9a-f]{8}) crc32=(0x[0-9a-f]{8})$"
)
DMA_IRQ_ROW_RE = re.compile(
    r"^\s*(\d+):\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+SiFive PLIC\s+16\s+(?:Edge|Level)\s+ruscv-ref-dma\s*$"
)

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

def find_unique_index(lines: list[str], target: str, label: str) -> int:
    hits = [i for i, l in enumerate(lines) if l == target]
    require(len(hits) == 1, f"expected exactly 1 {label} line ({target!r}), got {len(hits)}")
    return hits[0]

def find_unique_prefixed(lines: list[str], prefix: str, expected: str, label: str) -> int:
    hits = [(i, l) for i, l in enumerate(lines) if l.lstrip().startswith(prefix)]
    require(
        len(hits) == 1 and hits[0][1] == expected,
        f"expected exactly 1 {label} line equal to {expected!r}, got {[l for _, l in hits]}",
    )
    return hits[0][0]

def find_unique_regex(lines: list[str], pattern: str, label: str) -> tuple[int, re.Match[str]]:
    rx = re.compile(pattern)
    hits = [(i, m) for i, l in enumerate(lines) if (m := rx.fullmatch(l))]
    require(len(hits) == 1, f"expected exactly 1 {label} line, got {len(hits)}")
    return hits[0]

def check_common_failures(lines: list[str]) -> None:
    for bad in (
        "REF_SOC_FAIL",
        "BOOTROM_FAIL",
        "BootROM] ERROR:",
        "insmod: can't insert",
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

text = pathlib.Path(sys.argv[1]).read_text(errors="replace").replace("\r", "")
lines = text.splitlines()
trace_path = sys.argv[2]

check_common_failures(lines)

exit_idx = find_unique_prefixed(lines, "Exit Code:", "Exit Code:  0", "Exit Code")
status_idx = find_unique_prefixed(lines, "Status:", "Status:     SUCCESS", "Status")
require(exit_idx < status_idx, f"Exit Code line ({exit_idx}) must precede Status line ({status_idx})")

# 1. Parse BootROM banners across POR -> SW_RESET -> WDT_RESET (both symbolic AND numeric).
banner_re = re.compile(
    r"^\[BootROM\] ruscv-ref-soc reset_cause=(POR|SW_RESET|WDT_RESET) \((0x[0-9a-f]+)\) straps=(0x[0-9a-f]+) mtime=(0x[0-9a-f]+)$"
)
raw_banner_lines = [l for l in lines if "[BootROM] ruscv-ref-soc reset_cause=" in l]
banner_hits = [(i, m) for i, l in enumerate(lines) if (m := banner_re.fullmatch(l))]
require(
    len(raw_banner_lines) == 3 and len(banner_hits) == 3,
    f"expected exactly 3 BootROM banners (POR, SW_RESET, WDT_RESET), got raw={len(raw_banner_lines)} matched={len(banner_hits)}: {raw_banner_lines}",
)
banner_idxs = [i for i, _ in banner_hits]
causes = [(m.group(1), int(m.group(2), 16)) for _, m in banner_hits]
require(
    causes == EXPECTED_CAUSES,
    f"unexpected reset cause sequence (symbolic, numeric): {causes} != {EXPECTED_CAUSES}",
)
straps = [int(m.group(3), 16) for _, m in banner_hits]
require(all(s == 0x4 for s in straps), f"expected straps=0x4 on all 3 boots, got {[hex(s) for s in straps]}")
rom_mtimes = [int(m.group(4), 16) for _, m in banner_hits]
for idx, mt in enumerate(rom_mtimes, start=1):
    require(
        0 < mt < MAX_ROM_MTIME,
        f"Boot {idx} BootROM mtime {hex(mt)} out of tight reset range (0, {hex(MAX_ROM_MTIME)})",
    )

# Check OpenSBI banners and hart counts (one per boot).
opensbi_idxs = [i for i, l in enumerate(lines) if "OpenSBI v1.9" in l]
require(len(opensbi_idxs) == 3, f"expected 3 OpenSBI v1.9 banners across 3 boots, got {len(opensbi_idxs)}")
hart4_idxs = [i for i, l in enumerate(lines) if "Platform HART Count         : 4" in l]
require(len(hart4_idxs) == 3, f"expected 3 'Platform HART Count : 4' lines, got {len(hart4_idxs)}")

# 2. Locate exact section markers and enforce strict chronological boot ordering.
b1_idx = find_unique_index(lines, "=== REF-SOC-BOOT1-POR ===", "Boot 1 POR marker")
b1_cause_idx = find_unique_prefixed(lines, "BOOT1_RESET_CAUSE=", "BOOT1_RESET_CAUSE=0x00000001", "BOOT1_RESET_CAUSE")
require(sum(1 for l in lines if l.startswith("BOOT1_MTIME=")) == 1, "expected exactly 1 BOOT1_MTIME= line")
b1_mt_idx, b1_mt_m = find_unique_regex(lines, r"BOOT1_MTIME=(0x[0-9a-f]+)", "BOOT1_MTIME")
boot1_linux_mtime = int(b1_mt_m.group(1), 16)
require(
    boot1_linux_mtime > MIN_LINUX_MTIME,
    f"Boot 1 Linux mtime {hex(boot1_linux_mtime)} did not advance past {hex(MIN_LINUX_MTIME)}",
)

c0 = find_unique_index(lines, "=== CPUINFO-BEGIN ===", "CPUINFO-BEGIN")
c1 = find_unique_index(lines, "=== CPUINFO-END ===", "CPUINFO-END")
d0 = find_unique_index(lines, "=== DMA-DMESG-BEGIN ===", "DMA-DMESG-BEGIN")
d1 = find_unique_index(lines, "=== DMA-DMESG-END ===", "DMA-DMESG-END")
i0 = find_unique_index(lines, "=== IRQ-BOOT1-BEGIN ===", "IRQ-BOOT1-BEGIN")
i1 = find_unique_index(lines, "=== IRQ-BOOT1-END ===", "IRQ-BOOT1-END")

b2_idx = find_unique_index(lines, "=== REF-SOC-BOOT2-SW-RESET ===", "Boot 2 SW_RESET marker")
b2_cause_idx = find_unique_prefixed(lines, "BOOT2_RESET_CAUSE=", "BOOT2_RESET_CAUSE=0x00000002", "BOOT2_RESET_CAUSE")
require(sum(1 for l in lines if l.startswith("BOOT2_MTIME=")) == 1, "expected exactly 1 BOOT2_MTIME= line")
b2_mt_idx, b2_mt_m = find_unique_regex(lines, r"BOOT2_MTIME=(0x[0-9a-f]+)", "BOOT2_MTIME")
b2_wdt_idx = find_unique_prefixed(lines, "BOOT2_WDT_ARMED=", "BOOT2_WDT_ARMED=1", "BOOT2_WDT_ARMED")
boot2_linux_mtime = int(b2_mt_m.group(1), 16)
require(
    boot2_linux_mtime > MIN_LINUX_MTIME,
    f"Boot 2 Linux mtime {hex(boot2_linux_mtime)} did not advance past {hex(MIN_LINUX_MTIME)}",
)

b3_idx = find_unique_index(lines, "=== REF-SOC-BOOT3-WDT-RESET ===", "Boot 3 WDT_RESET marker")
b3_cause_idx = find_unique_prefixed(lines, "BOOT3_RESET_CAUSE=", "BOOT3_RESET_CAUSE=0x00000003", "BOOT3_RESET_CAUSE")
require(sum(1 for l in lines if l.startswith("BOOT3_MTIME=")) == 1, "expected exactly 1 BOOT3_MTIME= line")
b3_mt_idx, b3_mt_m = find_unique_regex(lines, r"BOOT3_MTIME=(0x[0-9a-f]+)", "BOOT3_MTIME")
poff_idx = find_unique_index(lines, "=== REF-SOC-POWEROFF ===", "REF-SOC-POWEROFF")
boot3_linux_mtime = int(b3_mt_m.group(1), 16)
require(
    boot3_linux_mtime > MIN_LINUX_MTIME,
    f"Boot 3 Linux mtime {hex(boot3_linux_mtime)} did not advance past {hex(MIN_LINUX_MTIME)}",
)

ordered = [
    ("boot1_banner", banner_idxs[0]),
    ("boot1_opensbi", opensbi_idxs[0]),
    ("boot1_hart4", hart4_idxs[0]),
    ("boot1_marker", b1_idx),
    ("boot1_cause", b1_cause_idx),
    ("boot1_mtime", b1_mt_idx),
    ("cpuinfo_begin", c0),
    ("cpuinfo_end", c1),
    ("dma_begin", d0),
    ("dma_end", d1),
    ("irq_begin", i0),
    ("irq_end", i1),
    ("boot2_banner", banner_idxs[1]),
    ("boot2_opensbi", opensbi_idxs[1]),
    ("boot2_hart4", hart4_idxs[1]),
    ("boot2_marker", b2_idx),
    ("boot2_cause", b2_cause_idx),
    ("boot2_mtime", b2_mt_idx),
    ("boot2_wdt", b2_wdt_idx),
    ("boot3_banner", banner_idxs[2]),
    ("boot3_opensbi", opensbi_idxs[2]),
    ("boot3_hart4", hart4_idxs[2]),
    ("boot3_marker", b3_idx),
    ("boot3_cause", b3_cause_idx),
    ("boot3_mtime", b3_mt_idx),
    ("poweroff_marker", poff_idx),
    ("exit_code_0", exit_idx),
    ("status_success", status_idx),
]
for (name_a, idx_a), (name_b, idx_b) in zip(ordered, ordered[1:]):
    require(
        idx_a < idx_b,
        f"out-of-order log sections: {name_a} (line {idx_a + 1}) must precede {name_b} (line {idx_b + 1})",
    )

# Also verify CLINT.mtime dropped sharply across both reset boundaries.
require(
    rom_mtimes[1] < boot1_linux_mtime,
    f"CLINT.mtime did not reset across SW_RESET (boot2_rom={rom_mtimes[1]} >= boot1_linux={boot1_linux_mtime})",
)
require(
    rom_mtimes[2] < boot2_linux_mtime,
    f"CLINT.mtime did not reset across WDT_RESET (boot3_rom={rom_mtimes[2]} >= boot2_linux={boot2_linux_mtime})",
)

# 3. /proc/cpuinfo (4 online sv57 CPUs)
cpuinfo = "\n".join(lines[c0 + 1:c1])
procs = re.findall(r"^processor\s*:\s*(\d+)$", cpuinfo, re.M)
mmus = re.findall(r"^mmu\s*:\s*(\S+)$", cpuinfo, re.M)
require(procs == ["0", "1", "2", "3"], f"expected 4 processors 0..3, got {procs}")
require(mmus == ["sv57"] * 4, f"expected sv57 on all 4 CPUs, got {mmus}")

# 4. DMA kmod self-test with exact IEEE CRC32 triplet (validate block AND every SELFTEST PASS line).
dma_block_lines = lines[d0 + 1:d1]
dmesg_selftest_hits = [m for l in dma_block_lines if (m := SELFTEST_RE.fullmatch(l))]
require(
    len(dmesg_selftest_hits) == 1,
    f"expected exactly 1 complete ruscv_ref_dma SELFTEST PASS line in DMA-DMESG block, got {len(dmesg_selftest_hits)}",
)
selftest_m = dmesg_selftest_hits[0]
for where, src_lines in (("DMA-DMESG block", dma_block_lines), ("full log", lines)):
    for l in src_lines:
        if "SELFTEST PASS" in l:
            m = SELFTEST_RE.fullmatch(l)
            require(m is not None, f"malformed or echoed ruscv_ref_dma SELFTEST PASS line in {where}: {l}")
            cc, cx, c3 = int(m.group(4), 16), int(m.group(5), 16), int(m.group(6), 16)
            require(
                (cc, cx, c3) == (EXPECTED_CRC_COPY, EXPECTED_CRC_XOR, EXPECTED_CRC32),
                f"unexpected DMA CRC32 triplet in {where}: ({hex(cc)}, {hex(cx)}, {hex(c3)})",
            )
            require(int(m.group(1)) >= 3 and int(m.group(2)) >= 3, f"bad DMA counts in {where}: {l}")
            require(int(m.group(3)) == int(selftest_m.group(3)), f"inconsistent DMA virq in {where}: {l}")
xfer_count = int(selftest_m.group(1))
irq_count = int(selftest_m.group(2))
dma_virq = int(selftest_m.group(3))
crc_copy = int(selftest_m.group(4), 16)
crc_xor = int(selftest_m.group(5), 16)
crc32 = int(selftest_m.group(6), 16)
require(xfer_count >= 3, f"expected xfer_count >= 3, got {xfer_count}")
require(irq_count >= 3, f"expected irqs >= 3, got {irq_count}")
require(
    (crc_copy, crc_xor, crc32) == (EXPECTED_CRC_COPY, EXPECTED_CRC_XOR, EXPECTED_CRC32),
    f"unexpected DMA CRC32 triplet: ({hex(crc_copy)}, {hex(crc_xor)}, {hex(crc32)}) "
    f"!= ({hex(EXPECTED_CRC_COPY)}, {hex(EXPECTED_CRC_XOR)}, {hex(EXPECTED_CRC32)})",
)

# 5. /proc/interrupts: timers, IPIs, and strict ruscv-ref-dma (hwirq 16) row.
irq_block_lines = lines[i0 + 1:i1]
irq_rows = {}
for l in irq_block_lines:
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
dma_row_matches = [(l.strip(), m) for l in irq_block_lines if (m := DMA_IRQ_ROW_RE.fullmatch(l))]
require(
    len(dma_row_matches) == 1,
    f"expected exactly 1 strict SiFive PLIC 16 ruscv-ref-dma row, got {len(dma_row_matches)}: {[t for t, _ in dma_row_matches]}",
)
dma_row_text, dma_row_m = dma_row_matches[0]
row_virq = int(dma_row_m.group(1))
dma_irq_counts = [int(dma_row_m.group(g)) for g in (2, 3, 4, 5)]
require(row_virq == dma_virq, f"DMA virq mismatch: /proc/interrupts has {row_virq}, dmesg reported {dma_virq}")
require(sum(dma_irq_counts) >= 3, f"expected ruscv-ref-dma IRQ count >= 3, got {dma_irq_counts}")

# 6. Optional/full-gate simulator-side crg-syscon trace verification:
#    proves preserved monotonic virtual_time AND reset CLINT.mtime across BOTH
#    SW_RESET and WDT_RESET boundaries.
trace_summary = None
if trace_path:
    raw_lines = [l for l in pathlib.Path(trace_path).read_text().splitlines() if l.strip()]
    require(len(raw_lines) > 0, f"crg-syscon trace {trace_path!r} is empty")
    records = [json.loads(l) for l in raw_lines]
    prev_vt = -1
    prev_seq = -1
    for idx, rec in enumerate(records):
        require(rec.get("device") == "crg-syscon", f"trace record {idx} device != 'crg-syscon': {rec}")
        require(rec.get("status") == "Ok", f"trace record {idx} status != 'Ok': {rec}")
        require(rec.get("access") in ("Read", "Write"), f"trace record {idx} unexpected access kind: {rec}")
        seq = rec.get("seq")
        vt = rec.get("virtual_time")
        mt = rec.get("mtime")
        require(
            isinstance(seq, int) and isinstance(vt, int) and isinstance(mt, int),
            f"trace record {idx} missing int seq/virtual_time/mtime: {rec}",
        )
        require(seq > prev_seq, f"trace seq did not strictly advance at record {idx}: {seq} <= {prev_seq}")
        require(
            vt >= prev_vt,
            f"simulator virtual_time regressed at trace record {idx}: {vt} < {prev_vt} ({rec})",
        )
        prev_seq = seq
        prev_vt = vt

    rom_cause_reads = [
        rec for rec in records
        if rec.get("offset") == "0xc"
        and rec.get("access") == "Read"
        and rec.get("privilege") == "Machine"
    ]
    require(
        len(rom_cause_reads) == 3,
        f"expected exactly 3 Machine-mode BootROM RESET_CAUSE reads in trace, got {len(rom_cause_reads)}",
    )
    read_causes = [int(r["value"], 16) for r in rom_cause_reads]
    require(read_causes == [1, 2, 3], f"trace RESET_CAUSE read sequence {read_causes} != [1, 2, 3]")

    rom_strap_reads = [
        rec for rec in records
        if rec.get("offset") == "0x10"
        and rec.get("access") == "Read"
        and rec.get("privilege") == "Machine"
    ]
    require(
        len(rom_strap_reads) == 3,
        f"expected exactly 3 Machine-mode BootROM BOOT_STRAPS reads in trace, got {len(rom_strap_reads)}",
    )
    strap_vals = [int(r["value"], 16) for r in rom_strap_reads]
    require(strap_vals == [4, 4, 4], f"trace BOOT_STRAPS read sequence {strap_vals} != [4, 4, 4]")

    user_cause_reads = [
        rec for rec in records
        if rec.get("offset") == "0xc"
        and rec.get("access") == "Read"
        and rec.get("privilege") == "User"
    ]
    require(
        len(user_cause_reads) == 3,
        f"expected exactly 3 User-mode Linux RESET_CAUSE reads in trace, got {len(user_cause_reads)}",
    )
    user_read_causes = [int(r["value"], 16) for r in user_cause_reads]
    require(
        user_read_causes == [1, 2, 3],
        f"trace userspace RESET_CAUSE read sequence {user_read_causes} != [1, 2, 3]",
    )

    # Exhaustively bind ALL non-hart-window crg-syscon writes (offset < 0x100):
    # rejects unexpected WDT_LOAD_HI (0x2c), WDT_KICK (0x30), RESET_CAUSE clear (0xc),
    # WDT disarm/duplicate writes, 32-bit partial WDT_LOAD writes, or extra syscon writes.
    non_hart_writes = [
        rec for rec in records
        if rec.get("access") == "Write"
        and int(rec["offset"], 16) < 0x100
    ]
    require(
        len(non_hart_writes) == 4,
        f"expected exactly 4 non-hart crg-syscon writes (SYSCON_REBOOT, WDT_LOAD, WDT_CTRL, SYSCON_POWEROFF), "
        f"got {len(non_hart_writes)}: {non_hart_writes}",
    )
    w_reb, w_wdt_load, w_wdt, w_poff = non_hart_writes
    require(
        w_reb.get("offset") == "0x4" and w_reb.get("width") == 4 and int(w_reb["value"], 16) == 0x7777,
        f"unexpected Boot 1 SYSCON_REBOOT write: {w_reb}",
    )
    require(
        w_wdt_load.get("offset") == "0x28" and w_wdt_load.get("width") == 8,
        f"unexpected Boot 2 WDT_LOAD write: {w_wdt_load}",
    )
    wdt_load_val = int(w_wdt_load["value"], 16)
    require(
        wdt_load_val == EXPECTED_WDT_LOAD,
        f"unexpected WDT_LOAD value in trace: {wdt_load_val} != {EXPECTED_WDT_LOAD}",
    )
    require(
        w_wdt.get("offset") == "0x20" and w_wdt.get("width") == 4 and int(w_wdt["value"], 16) == 1,
        f"unexpected Boot 2 WDT_CTRL enable write: {w_wdt}",
    )
    require(
        w_poff.get("offset") == "0x0" and w_poff.get("width") == 4 and int(w_poff["value"], 16) == 0x5555,
        f"unexpected Boot 3 SYSCON_POWEROFF write: {w_poff}",
    )

    r1, r2, r3 = rom_cause_reads
    s1, s2, s3 = rom_strap_reads
    u1, u2, u3 = user_cause_reads

    seq_chain = [
        r1["seq"], s1["seq"], u1["seq"], w_reb["seq"],
        r2["seq"], s2["seq"], u2["seq"], w_wdt_load["seq"], w_wdt["seq"],
        r3["seq"], s3["seq"], u3["seq"], w_poff["seq"],
    ]
    require(
        seq_chain == sorted(seq_chain) and len(set(seq_chain)) == len(seq_chain),
        f"trace seq out of order: {seq_chain}",
    )

    # Constant per-boot virtual_time_bias (ADR-0006 §3.3.2) and exact reset deadlines:
    #   Boot 1 (POR):       bias = 0
    #   Boot 2 (SW_RESET):  bias = w_reb.virtual_time + 1
    #   Boot 3 (WDT_RESET): bias = w_wdt.virtual_time + wdt_load_val
    boot1_bias = 0
    boot2_bias = r2["virtual_time"] - r2["mtime"]
    boot3_bias = r3["virtual_time"] - r3["mtime"]
    require(
        boot2_bias == w_reb["virtual_time"] + 1,
        f"SW_RESET virtual_time bias mismatch: boot2_bias={boot2_bias} != w_reb_vt+1 ({w_reb['virtual_time'] + 1})",
    )
    require(
        boot3_bias == w_wdt["virtual_time"] + wdt_load_val,
        f"WDT_RESET virtual_time deadline mismatch: boot3_bias={boot3_bias} != w_wdt_vt+wdt_load ({w_wdt['virtual_time'] + wdt_load_val})",
    )
    for idx, rec in enumerate(records):
        expected_bias = (
            boot1_bias if rec["seq"] <= w_reb["seq"]
            else boot2_bias if rec["seq"] <= w_wdt["seq"]
            else boot3_bias
        )
        actual_bias = rec["virtual_time"] - rec["mtime"]
        require(
            actual_bias == expected_bias,
            f"trace record {idx} (seq={rec['seq']}) violated per-boot virtual_time_bias: "
            f"vt-mt={actual_bias} != expected {expected_bias} ({rec})",
        )

    # Boot 1 POR: both virtual_time and mtime start near 0; Linux mtime bracketed between u1 and w_reb.
    require(r1["virtual_time"] < MAX_ROM_MTIME, f"Boot 1 ROM virtual_time too high: {r1['virtual_time']}")
    require(r1["mtime"] < s1["mtime"] < rom_mtimes[0] < MAX_ROM_MTIME, f"Boot 1 ROM mtime ordering invalid: r1={r1['mtime']} s1={s1['mtime']} rom={rom_mtimes[0]}")
    require(MIN_LINUX_MTIME < u1["mtime"] < boot1_linux_mtime < w_reb["mtime"], f"Boot 1 Linux mtime not bracketed by trace: u1={u1['mtime']} log={boot1_linux_mtime} w_reb={w_reb['mtime']}")
    require(w_reb["virtual_time"] > MIN_LINUX_MTIME, f"Boot 1 reboot virtual_time too low: {w_reb['virtual_time']}")

    # SW_RESET boundary: virtual_time strictly preserved & advanced; CLINT.mtime reset near 0.
    require(
        r2["virtual_time"] > w_reb["virtual_time"],
        f"SW_RESET did not preserve monotonic virtual_time: boot2_rom={r2['virtual_time']} <= boot1_reboot={w_reb['virtual_time']}",
    )
    require(r2["mtime"] < s2["mtime"] < rom_mtimes[1] < MAX_ROM_MTIME, f"Boot 2 ROM mtime ordering invalid: r2={r2['mtime']} s2={s2['mtime']} rom={rom_mtimes[1]}")
    require(MIN_LINUX_MTIME < u2["mtime"] < boot2_linux_mtime < w_wdt_load["mtime"] < w_wdt["mtime"], f"Boot 2 Linux mtime not bracketed by trace: u2={u2['mtime']} log={boot2_linux_mtime} w_load={w_wdt_load['mtime']} w_wdt={w_wdt['mtime']}")
    require(w_wdt["virtual_time"] > r2["virtual_time"] + MIN_LINUX_MTIME, f"Boot 2 WDT arm virtual_time too low: {w_wdt['virtual_time']}")

    # WDT_RESET boundary: virtual_time strictly preserved & advanced by WDT_LOAD; CLINT.mtime reset near 0.
    require(
        r3["virtual_time"] > w_wdt["virtual_time"],
        f"WDT_RESET did not preserve monotonic virtual_time: boot3_rom={r3['virtual_time']} <= boot2_wdt={w_wdt['virtual_time']}",
    )
    require(r3["mtime"] < s3["mtime"] < rom_mtimes[2] < MAX_ROM_MTIME, f"Boot 3 ROM mtime ordering invalid: r3={r3['mtime']} s3={s3['mtime']} rom={rom_mtimes[2]}")
    require(MIN_LINUX_MTIME < u3["mtime"] < boot3_linux_mtime < w_poff["mtime"], f"Boot 3 Linux mtime not bracketed by trace: u3={u3['mtime']} log={boot3_linux_mtime} w_poff={w_poff['mtime']}")
    require(w_poff["virtual_time"] > r3["virtual_time"] + MIN_LINUX_MTIME, f"Boot 3 poweroff virtual_time too low: {w_poff['virtual_time']}")

    trace_summary = (
        f"POR(vt={r1['virtual_time']},mt={r1['mtime']}) -> "
        f"REBOOT(vt={w_reb['virtual_time']},mt={w_reb['mtime']}) -> "
        f"SW_RESET(vt={r2['virtual_time']},mt={r2['mtime']}) -> "
        f"WDT_ARM(vt={w_wdt['virtual_time']},mt={w_wdt['mtime']}) -> "
        f"WDT_RESET(vt={r3['virtual_time']},mt={r3['mtime']}) -> "
        f"POWEROFF(vt={w_poff['virtual_time']},mt={w_poff['mtime']}) "
        f"({len(records)} crg-syscon records)"
    )

print(f"    BootROM banners:  {[c for c, _ in causes]} (codes={[hex(n) for _, n in causes]}, straps={[hex(s) for s in straps]}, rom_mtimes={[hex(m) for m in rom_mtimes]})")
print(f"    Linux mtimes:     boot1={hex(boot1_linux_mtime)} boot2={hex(boot2_linux_mtime)} boot3={hex(boot3_linux_mtime)}")
if trace_summary:
    print(f"    crg-syscon trace: {trace_summary}")
print(f"    /proc/cpuinfo:    processors={procs} mmu={mmus}")
print(f"    riscv-timer:      {timer_counts}")
print(f"    IPI resched/call: {ipi_resched} / {ipi_call}")
print(f"    ruscv_ref_dma:    xfers={xfer_count} irqs={irq_count} virq={dma_virq} crcs=({hex(crc_copy)}, {hex(crc_xor)}, {hex(crc32)})")
print(f"    /proc/interrupts: {dma_row_text}")
PY
}

validate_replay_log() {
    python3 - "$1" <<'PY'
import pathlib, re, sys

EXPECTED_CRC_COPY = 0x401175E6
EXPECTED_CRC_XOR = 0x44F7520D
EXPECTED_CRC32 = 0x3814F010
SELFTEST_RE = re.compile(
    r"^(?:\[\s*\d+\.\d+\]\s+)?ruscv_ref_dma: SELFTEST PASS "
    r"dev_id=0x5256444d version=0x00010000 transfers=3 "
    r"xfer_count=(\d+) irqs=(\d+) virq=(\d+) "
    r"crc_copy=(0x[0-9a-f]{8}) crc_xor=(0x[0-9a-f]{8}) crc32=(0x[0-9a-f]{8})$"
)
DMA_IRQ_ROW_RE = re.compile(
    r"^\s*(\d+):\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+SiFive PLIC\s+16\s+(?:Edge|Level)\s+ruscv-ref-dma\s*$"
)

def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")

text = pathlib.Path(sys.argv[1]).read_text(errors="replace").replace("\r", "")
lines = text.splitlines()

for bad in (
    "REF_SOC_FAIL",
    "BOOTROM_FAIL",
    "insmod: can't insert",
    "Kernel panic",
    "Oops:",
    "BUG:",
):
    hits = [l for l in lines if bad in l]
    require(not hits, f"replay log contains failure marker {bad!r}: {hits[:3]}")

verified_hits = [(i, l) for i, l in enumerate(lines) if "REPLAY_VERIFIED" in l]
require(
    len(verified_hits) == 1 and verified_hits[0][1] == "REPLAY_VERIFIED rc=0",
    f"expected exactly 1 'REPLAY_VERIFIED' line equal to 'REPLAY_VERIFIED rc=0', got {[l for _, l in verified_hits]}",
)
verified_idx = verified_hits[0][0]

cause_hits = [i for i, l in enumerate(lines) if l == "0x00000001"]
require(len(cause_hits) == 1, f"missing exact standalone '0x00000001' RESET_CAUSE output line (got {len(cause_hits)})")
cause_idx = cause_hits[0]

selftest_hits = []
for i, l in enumerate(lines):
    if "SELFTEST PASS" in l:
        m = SELFTEST_RE.fullmatch(l)
        require(m is not None, f"malformed or echoed ruscv_ref_dma SELFTEST PASS line in replay log: {l}")
        selftest_hits.append((i, m))
require(len(selftest_hits) == 1, f"expected 1 ruscv_ref_dma SELFTEST PASS line in replay log, got {len(selftest_hits)}")
selftest_idx, sm = selftest_hits[0]
require(int(sm.group(1)) >= 3, f"replay xfer_count < 3: {sm.group(1)}")
require(int(sm.group(2)) >= 3, f"replay irqs < 3: {sm.group(2)}")
dma_virq = int(sm.group(3))
crcs = (int(sm.group(4), 16), int(sm.group(5), 16), int(sm.group(6), 16))
require(
    crcs == (EXPECTED_CRC_COPY, EXPECTED_CRC_XOR, EXPECTED_CRC32),
    f"replay DMA CRC32 triplet mismatch: {tuple(hex(c) for c in crcs)}",
)

row_hits = [(i, m) for i, l in enumerate(lines) if (m := DMA_IRQ_ROW_RE.fullmatch(l))]
require(len(row_hits) == 1, f"expected 1 strict SiFive PLIC 16 ruscv-ref-dma row in replay log, got {len(row_hits)}")
row_idx, rm = row_hits[0]
require(int(rm.group(1)) == dma_virq, f"replay DMA virq mismatch: row={rm.group(1)} dmesg={dma_virq}")
counts = [int(rm.group(g)) for g in (2, 3, 4, 5)]
require(sum(counts) >= 3, f"replay ruscv-ref-dma IRQ sum < 3: {counts}")

exit_hits = [(i, l) for i, l in enumerate(lines) if l.lstrip().startswith("Exit Code:")]
status_hits = [(i, l) for i, l in enumerate(lines) if l.lstrip().startswith("Status:")]
require(
    len(exit_hits) == 1 and exit_hits[0][1] == "Exit Code:  0",
    f"expected exactly 1 'Exit Code:' line equal to 'Exit Code:  0', got {[l for _, l in exit_hits]}",
)
require(
    len(status_hits) == 1 and status_hits[0][1] == "Status:     SUCCESS",
    f"expected exactly 1 'Status:' line equal to 'Status:     SUCCESS', got {[l for _, l in status_hits]}",
)
require(
    cause_idx < selftest_idx < row_idx < verified_idx < exit_hits[0][0] < status_hits[0][0],
    f"replay log markers out of order: cause={cause_idx} selftest={selftest_idx} irq={row_idx} verified={verified_idx} exit={exit_hits[0][0]} status={status_hits[0][0]}",
)
PY
}

select_verified_linux_src() {
    # Verify SHA-256 extraction stamp matching scripts/kvm/build_kvm_artifacts.sh
    # before reusing any cached Linux source tree.
    local kvm_src="$KVM_CACHE/build/linux-${LINUX_VER}"
    local kvm_stamp="$KVM_CACHE/build/linux-${LINUX_VER}.extract.sha256"
    local local_src="$BUILD_DIR/linux-${LINUX_VER}"
    local local_stamp="$BUILD_DIR/linux-${LINUX_VER}.extract.sha256"

    if [ -f "$kvm_src/Makefile" ] \
        && [ -f "$kvm_stamp" ] \
        && [ "$(cat "$kvm_stamp")" = "$LINUX_SRC_SHA" ]; then
        printf '%s\n' "$kvm_src"
        return 0
    fi

    if [ -f "$local_src/Makefile" ] \
        && [ -f "$local_stamp" ] \
        && [ "$(cat "$local_stamp")" = "$LINUX_SRC_SHA" ]; then
        printf '%s\n' "$local_src"
        return 0
    fi

    rm -f "$local_stamp"
    local extract_tmp
    extract_tmp="$(mktemp -d "$BUILD_DIR/linux-extract.tmp.XXXXXX")"
    tar -xJf "$LINUX_SRC_TAR" -C "$extract_tmp"
    if [ ! -f "$extract_tmp/linux-${LINUX_VER}/Makefile" ]; then
        rm -rf "$extract_tmp"
        echo "error: extracted tarball missing linux-${LINUX_VER}/Makefile" >&2
        return 1
    fi
    rm -rf "$local_src"
    mv "$extract_tmp/linux-${LINUX_VER}" "$local_src"
    rm -rf "$extract_tmp"
    local stamp_tmp="${local_stamp}.tmp.$$"
    printf '%s\n' "$LINUX_SRC_SHA" > "$stamp_tmp"
    mv -f "$stamp_tmp" "$local_stamp"
    printf '%s\n' "$local_src"
}

if [ "${1:-}" = "--validate-log" ]; then
    log_file="${2:-}"
    trace_file=""
    if [ $# -eq 4 ] && [ "$3" = "--validate-trace" ]; then
        trace_file="$4"
    elif [ $# -ne 2 ]; then
        echo "usage: $0 --validate-log <path> [--validate-trace <trace.jsonl>]" >&2
        exit 2
    fi
    validate_ref_soc_log "$log_file" "$trace_file"
    exit 0
fi

if [ "${1:-}" = "--validate-replay-log" ]; then
    if [ $# -ne 2 ]; then
        echo "usage: $0 --validate-replay-log <path>" >&2
        exit 2
    fi
    validate_replay_log "$2"
    exit 0
fi

if [ "${1:-}" = "--select-linux-src" ]; then
    if [ $# -ne 1 ]; then
        echo "usage: $0 --select-linux-src" >&2
        exit 2
    fi
    select_verified_linux_src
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
# Both branches export the exact same environment variables.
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

# 3. Verify SHA-256 extraction stamp before reusing cached Linux 6.12.120 source.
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
    STAMP_TMP="${LOCAL_LINUX_STAMP}.tmp.$$"
    printf "%s\n" "$LINUX_SRC_SHA" > "$STAMP_TMP"
    mv -f "$STAMP_TMP" "$LOCAL_LINUX_STAMP"
    LINUX_SRC="$LOCAL_LINUX_SRC"
fi

# 4. Prepare Linux 6.12.120 build tree with Alpine linux-lts-6.12.120-r0 config
#    (stamp includes both Alpine config SHA-256 and verified Linux source SHA-256).
CFG_STAMP="$BUILD_DIR/kobj/.prepare.stamp"
CFG_SHA="$(sha256sum "$ALPINE_CONFIG" | awk "{print \$1}")"
WANT_STAMP="$(printf "linux_src_sha256=%s\nlinux_src=%s\nalpine_config_sha256=%s\n" "$LINUX_SRC_SHA" "$LINUX_SRC" "$CFG_SHA")"
if [ ! -f "$CFG_STAMP" ] || [ "$(cat "$CFG_STAMP")" != "$WANT_STAMP" ] || [ ! -f "$BUILD_DIR/kobj/Module.symvers" ]; then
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
    printf "%s\n" "$WANT_STAMP" > "$CFG_STAMP"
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

CRG_TRACE_JSONL="$WORKDIR/ref_soc_crg_trace.jsonl"
"$SIM_BIN" run \
    --board ruscv-ref-soc \
    --bootrom "$BOOTROM_BIN" \
    --boot-flash "$WORKDIR/bootflash_lifecycle.bin" \
    --boot-straps 0x4 \
    --cpus 4 --isa rva23s64 --ram-size 128M \
    --trace-mmio "$CRG_TRACE_JSONL" \
    --trace-mmio-filter crg-syscon \
    --console --max-cycles 12000000000 < /dev/null > "$WORKDIR/ref_soc_lifecycle.log"

validate_ref_soc_log "$WORKDIR/ref_soc_lifecycle.log" "$CRG_TRACE_JSONL"
echo "    PASS: continuous 3-boot POR -> SW_RESET -> WDT_RESET -> poweroff lifecycle verified (with crg-syscon virtual_time trace)"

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
rc=$?
if [ "$rc" -ne 0 ]; then
    echo "REF_SOC_FAIL: replay command exited $rc"
    poweroff -f
    exit 1
fi
printf 'REPLAY_%s rc=%d\n' 'VERIFIED' "$rc"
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
        p.stdin.write(b"ref_soc_mmio r32 0x0010000c && insmod /lib/modules/ruscv_ref_dma.ko && cat /proc/interrupts\n")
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

validate_replay_log "$WORKDIR/replay_rec.log"
REC_CYCLES="$(grep -E '^Cycles:' "$WORKDIR/replay_rec.log" | awk '{print $2}')"
EVENTS_COUNT="$(python3 -c 'import pathlib, sys; print(sum(1 for l in pathlib.Path(sys.argv[1]).read_text().splitlines() if "\"event\"" in l))' "$REPLAY_LOG")"
echo "    PASS: record == replay1 == replay2 (byte-identical, $REC_CYCLES turns, $EVENTS_COUNT recorded UART RX events)"

# Preserve last verified logs & trace under target/ref-soc/ for documentation inspection.
cp -f "$WORKDIR/ref_soc_lifecycle.log" "$BUILD_DIR/out/last-lifecycle.log"
cp -f "$CRG_TRACE_JSONL" "$BUILD_DIR/out/last-crg-trace.jsonl"
cp -f "$WORKDIR/replay_rec.log" "$BUILD_DIR/out/last-replay.log"
echo "==> ALL RUSCV-REF-SOC M8-B CHECKS PASSED"
