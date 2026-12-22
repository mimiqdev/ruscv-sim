#!/usr/bin/env python3
"""Run one deterministic real-OS checkpoint/restore comparison case.

The harness invokes the simulator three times with the same workload:
  1. uninterrupted (baseline),
  2. checkpoint at a deterministic trigger (then stop),
  3. restore from that checkpoint and continue.
It verifies ADR-0007 §8.1 continuation equivalence from observable outputs
(UART TX concatenation, exit code, final turns, virtual time) and records the
boot-to-shell wall time saved plus checkpoint size.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import pathlib
import re
import shutil
import subprocess
import sys
import time


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise SystemExit(f"ERROR: {msg}")


def parse_uart_pattern(text: str) -> bytes:
    raw = text.encode("utf-8")
    out = bytearray()
    i = 0
    while i < len(raw):
        if raw[i] != ord("\\"):
            out.append(raw[i])
            i += 1
            continue
        i += 1
        if i >= len(raw):
            raise SystemExit("ERROR: trailing backslash in --trigger-pattern")
        esc = raw[i]
        if esc == ord("\\"):
            out.append(ord("\\"))
        elif esc == ord("n"):
            out.append(ord("\n"))
        elif esc == ord("r"):
            out.append(ord("\r"))
        elif esc == ord("t"):
            out.append(ord("\t"))
        elif esc == ord("0"):
            out.append(0)
        elif esc == ord("x"):
            if i + 2 >= len(raw):
                raise SystemExit("ERROR: incomplete \\x escape in --trigger-pattern")
            out.append(int(raw[i + 1 : i + 3].decode("ascii"), 16))
            i += 2
        else:
            raise SystemExit(f"ERROR: unknown escape \\{chr(esc)} in --trigger-pattern")
        i += 1
    return bytes(out)


def parse_u64_list(text: str) -> list[int]:
    return [] if text == "" else [int(item) for item in text.split(",")]


def parse_bool_list(text: str) -> list[bool]:
    if text == "":
        return []
    out: list[bool] = []
    for item in text.split(","):
        require(item in ("true", "false"), f"invalid boolean list item {item!r}")
        out.append(item == "true")
    return out


def split_stdout(stdout: bytes) -> tuple[bytes, str]:
    marker = b"\n========== Execution Result =========="
    require(marker in stdout, "missing Execution Result block in simulator stdout")
    uart, result = stdout.split(marker, 1)
    return uart, "========== Execution Result ==========" + result.decode(
        "utf-8", errors="replace"
    )


def parse_result(result_text: str) -> dict[str, object]:
    def match(pattern: str, label: str) -> re.Match[str]:
        m = re.search(pattern, result_text, re.M)
        require(m is not None, f"missing {label} in result block: {result_text[-500:]!r}")
        return m

    exit_code = int(match(r"^Exit Code:\s+(\d+)$", "Exit Code").group(1))
    cycles = int(match(r"^Cycles:\s+(\d+)$", "Cycles").group(1))
    status = match(r"^Status:\s+(\S+)$", "Status").group(1)
    return {"exit_code": exit_code, "cycles": cycles, "status": status}


def parse_checkpoint_report(stdout: str) -> dict[str, object]:
    m = re.search(
        r"^Checkpoint written: path=(.*?) virtual_time=(\d+) completed_turns=([\d,]*) "
        r"deferral_steps=(\d+) bytes=(\d+) sha256=([0-9a-f]+) virtualized=([a-z,]*)$",
        stdout,
        re.M,
    )
    require(m is not None, "missing Checkpoint written report line")
    return {
        "path": m.group(1),
        "virtual_time": int(m.group(2)),
        "completed_turns": parse_u64_list(m.group(3)),
        "deferral_steps": int(m.group(4)),
        "bytes": int(m.group(5)),
        "sha256": m.group(6),
        "virtualized": parse_bool_list(m.group(7)),
    }


def parse_restore_reports(stdout: str) -> tuple[dict[str, object], dict[str, object]]:
    start_m = re.search(
        r"^Restore start: path=(.*?) virtual_time=(\d+) completed_turns=([\d,]*) "
        r"virtualized=([a-z,]*)$",
        stdout,
        re.M,
    )
    require(start_m is not None, "missing Restore start report line")
    final_m = re.search(
        r"^Restore final: virtual_time=(\d+) completed_turns=([\d,]*) "
        r"virtualized=([a-z,]*)$",
        stdout,
        re.M,
    )
    require(final_m is not None, "missing Restore final report line")
    start = {
        "path": start_m.group(1),
        "virtual_time": int(start_m.group(2)),
        "completed_turns": parse_u64_list(start_m.group(3)),
        "virtualized": parse_bool_list(start_m.group(4)),
    }
    final = {
        "virtual_time": int(final_m.group(1)),
        "completed_turns": parse_u64_list(final_m.group(2)),
        "virtualized": parse_bool_list(final_m.group(3)),
    }
    return start, final


def parse_checkpoint_header(path: pathlib.Path) -> dict[str, object]:
    data = path.read_bytes()
    require(data.startswith(b"RSCVCKP1"), "checkpoint magic mismatch")
    header_len = int.from_bytes(data[12:16], "little")
    return json.loads(data[16 : 16 + header_len].decode("utf-8"))


def read_trace(path: pathlib.Path) -> list[dict]:
    require(path.is_file(), f"missing trace {path}")
    recs: list[dict] = []
    last_seq = -1
    for lineno, raw in enumerate(path.read_text(errors="replace").splitlines(), 1):
        if not raw.strip():
            continue
        try:
            record = json.loads(raw)
        except ValueError as exc:
            raise SystemExit(f"ERROR: invalid JSON in trace {path} line {lineno}: {exc}")
        require(isinstance(record, dict), f"trace {path} line {lineno} is not an object")
        seq = record.get("seq")
        require(
            isinstance(seq, int) and seq > last_seq,
            f"trace {path} seq not strictly increasing at line {lineno}",
        )
        last_seq = seq
        recs.append(record)
    require(bool(recs), f"trace {path} is empty")
    return recs


def final_virtual_time_from_trace(path: pathlib.Path, syscon_filter: str) -> int:
    records = read_trace(path)
    writes = [
        record
        for record in records
        if record.get("device") == syscon_filter and record.get("access") == "Write"
    ]
    require(writes, f"no {syscon_filter} write records in {path}")
    # The syscon MMIO write commits during a completed turn, whose single tick
    # advances virtual_time by one after the trace record is emitted.
    return int(writes[-1]["virtual_time"]) + 1


def verify_aia_checkpoint_header(header: dict, guests: int) -> None:
    config = header.get("effective_config", {})
    aia = config.get("aia")
    require(isinstance(aia, dict), "checkpoint header is missing the AIA configuration record")
    require(
        aia.get("mode") == "aplic-imsic",
        f"checkpoint AIA mode is {aia.get('mode')!r}, expected 'aplic-imsic'",
    )
    require(
        aia.get("geilen") == guests,
        f"checkpoint AIA GEILEN is {aia.get('geilen')!r}, expected {guests}",
    )
    tags = [section.get("tag") for section in header.get("sections", [])]
    require("platform.aplic" in tags, "AIA checkpoint is missing the platform.aplic section")
    require("platform.plic" not in tags, "AIA checkpoint unexpectedly has a platform.plic section")
    num_harts = int(config.get("num_harts", 0))
    require(num_harts >= 1, f"invalid checkpoint hart count {num_harts}")
    for hart in range(num_harts):
        require(f"aia.{hart}" in tags, f"AIA checkpoint is missing per-Hart section aia.{hart}")


def verify_aia_restore_work(trace_path: pathlib.Path, header: dict) -> dict[str, int]:
    records = read_trace(trace_path)
    config = header.get("effective_config", {})
    num_harts = int(config.get("num_harts", 0))
    require(num_harts >= 1, f"invalid checkpoint hart count {num_harts}")
    s_pages = [0x2800_0000 + hart * 0x8000 for hart in range(num_harts)]
    platform_msis = []
    ipi_writes = []
    for r in records:
        if (
            r.get("device") != "imsic-s"
            or r.get("access") != "Write"
            or r.get("width") != 4
            or r.get("status") != "Ok"
            or r.get("offset") != "0x0"
        ):
            continue
        try:
            paddr = int(str(r.get("paddr")), 16)
            value = int(str(r.get("value")), 16)
        except ValueError:
            continue
        if paddr not in s_pages:
            continue
        if r.get("hart_id") is None and r.get("pc") is None and r.get("privilege") is None:
            if 1 <= value <= 255:
                platform_msis.append((paddr, value))
        elif (
            isinstance(r.get("hart_id"), int)
            and isinstance(r.get("pc"), str)
            and r.get("privilege") == "Supervisor"
            and value == 1
        ):
            ipi_writes.append((r["hart_id"], paddr))
    require(
        platform_msis,
        "restored AIA run traced no APLIC-forwarded MSI to an S-level IMSIC page",
    )
    require(
        ipi_writes,
        "restored AIA run traced no S-mode IMSIC IPI doorbell write",
    )
    target_harts = {paddr for _, paddr in ipi_writes}
    require(
        len(target_harts) >= 2,
        f"restored AIA run traced S-mode IMSIC IPIs to only {len(target_harts)} Hart page(s): {sorted(target_harts)}",
    )
    return {
        "aplic_s_msis": len(platform_msis),
        "s_mode_ipi_doorbells": len(ipi_writes),
        "ipi_target_harts": len(target_harts),
    }


def count_guest_file_writes(
    trace_path: pathlib.Path, header: dict, guests: int, phase: str
) -> int:
    records = read_trace(trace_path)
    config = header.get("effective_config", {})
    num_harts = int(config.get("num_harts", 0))
    require(num_harts >= 1, f"invalid checkpoint hart count {num_harts}")
    require(guests >= 1, f"guest file trace check requires GEILEN >= 1, got {guests}")
    writes = []
    for r in records:
        if (
            r.get("device") != "imsic-s"
            or r.get("access") != "Write"
            or r.get("width") != 4
            or r.get("status") != "Ok"
            or r.get("offset") != "0x0"
            or not isinstance(r.get("hart_id"), int)
            or not isinstance(r.get("pc"), str)
            or r.get("privilege") != "Supervisor"
        ):
            continue
        try:
            paddr = int(str(r.get("paddr")), 16)
            value = int(str(r.get("value")), 16)
        except ValueError:
            continue
        if not (1 <= value <= 255):
            continue
        hart = (paddr - 0x2800_0000) // 0x8000
        within = (paddr - 0x2800_0000) % 0x8000
        g = within // 0x1000
        if 0 <= hart < num_harts and within % 0x1000 == 0 and 1 <= g <= guests:
            writes.append((hart, g, value))
    require(
        writes,
        f"AIA KVM run traced no successful MSI write to an implemented guest interrupt-file page {phase}",
    )
    return len(writes)


def run_sim(
    sim_bin: str,
    args: list[str],
    stdout_path: pathlib.Path,
    stderr_path: pathlib.Path,
) -> tuple[int, float, bytes, bytes]:
    t0 = time.monotonic()
    proc = subprocess.run(
        [sim_bin, "run", *args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    elapsed = time.monotonic() - t0
    stdout_path.write_bytes(proc.stdout)
    stderr_path.write_bytes(proc.stderr)
    return proc.returncode, elapsed, proc.stdout, proc.stderr


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--name", required=True)
    parser.add_argument("--sim", required=True)
    parser.add_argument("--out-dir", required=True, type=pathlib.Path)
    parser.add_argument("--syscon-filter", required=True)
    parser.add_argument("--trigger", choices=["uart", "vtime"], required=True)
    parser.add_argument("--trigger-value", required=True)
    parser.add_argument("--max-cycles", required=True)
    parser.add_argument("--disk-template", type=pathlib.Path)
    parser.add_argument("--trace-filter", default=None,
                        help="--trace-mmio-filter value (default: --syscon-filter)")
    parser.add_argument("--require-checkpoint-virtualized", action="store_true")
    parser.add_argument("--require-aia", action="store_true")
    parser.add_argument("--aia-guests", type=int, default=0)
    parser.add_argument("--require-aia-restore-work", action="store_true")
    parser.add_argument("--require-guest-file-trace", type=int, default=None, metavar="GEILEN")
    parser.add_argument("base_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    base_args = args.base_args
    if base_args and base_args[0] == "--":
        base_args = base_args[1:]
    require(base_args, "missing base simulator arguments after --")

    out_dir: pathlib.Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    def concrete_base_args(run_tag: str) -> list[str]:
        if args.disk_template is None:
            return list(base_args)
        disk_dest = out_dir / f"{run_tag}_disk.img"
        shutil.copyfile(args.disk_template, disk_dest)
        return [arg.replace("{disk}", str(disk_dest)) for arg in base_args]

    trace_unint = out_dir / "trace_uninterrupted.jsonl"
    trace_ckpt = out_dir / "trace_checkpoint.jsonl"
    trace_restore = out_dir / "trace_restore.jsonl"
    checkpoint_path = out_dir / "checkpoint.bin"
    trace_filter = args.trace_filter if args.trace_filter is not None else args.syscon_filter

    # 1. Uninterrupted baseline.
    unint_args = concrete_base_args("uninterrupted") + [
        "--max-cycles",
        args.max_cycles,
        "--console",
        "--trace-mmio",
        str(trace_unint),
        "--trace-mmio-filter",
        trace_filter,
    ]
    rc_u, t_unint, stdout_u, stderr_u = run_sim(
        args.sim,
        unint_args,
        out_dir / "uninterrupted.stdout",
        out_dir / "uninterrupted.stderr",
    )
    require(rc_u == 0, f"uninterrupted run failed rc={rc_u}: {stderr_u.decode(errors='replace')}")

    # 2. Checkpoint at the deterministic trigger (default stop after writing).
    ckpt_args = concrete_base_args("checkpoint") + [
        "--max-cycles",
        args.max_cycles,
        "--console",
        "--checkpoint-out",
        str(checkpoint_path),
    ]
    if args.trigger == "uart":
        ckpt_args += ["--checkpoint-on-uart", args.trigger_value]
    else:
        ckpt_args += ["--checkpoint-at-vtime", args.trigger_value]
    ckpt_args += [
        "--trace-mmio",
        str(trace_ckpt),
        "--trace-mmio-filter",
        trace_filter,
    ]
    rc_c, t_ckpt, stdout_c, stderr_c = run_sim(
        args.sim,
        ckpt_args,
        out_dir / "checkpoint.stdout",
        out_dir / "checkpoint.stderr",
    )
    require(rc_c == 0, f"checkpoint run failed rc={rc_c}: {stderr_c.decode(errors='replace')}")
    require(checkpoint_path.is_file(), "checkpoint file was not written")

    # 3. Restore and continue the same workload.
    restore_args = [
        "--restore",
        str(checkpoint_path),
        "--max-cycles",
        args.max_cycles,
        "--console",
        "--trace-mmio",
        str(trace_restore),
        "--trace-mmio-filter",
        trace_filter,
    ]
    rc_r, t_restore, stdout_r, stderr_r = run_sim(
        args.sim,
        restore_args,
        out_dir / "restore.stdout",
        out_dir / "restore.stderr",
    )
    require(rc_r == 0, f"restore run failed rc={rc_r}: {stderr_r.decode(errors='replace')}")

    uart_u, result_u_text = split_stdout(stdout_u)
    uart_c, result_c_text = split_stdout(stdout_c)
    uart_r, result_r_text = split_stdout(stdout_r)
    result_u = parse_result(result_u_text)
    result_c = parse_result(result_c_text)
    result_r = parse_result(result_r_text)
    stdout_c_text = stdout_c.decode("utf-8", errors="replace")
    stdout_r_text = stdout_r.decode("utf-8", errors="replace")
    ckpt_report = parse_checkpoint_report(stdout_c_text)
    restore_start, restore_final = parse_restore_reports(stdout_r_text)
    header = parse_checkpoint_header(checkpoint_path)
    if args.require_aia:
        verify_aia_checkpoint_header(header, args.aia_guests)

    # Header / report / file consistency.
    boundary = header["boundary"]
    trigger = header["trigger"]
    require(
        trigger["kind"] == ("uart_pattern" if args.trigger == "uart" else "virtual_time"),
        f"unexpected trigger kind {trigger['kind']!r}",
    )
    if args.trigger == "uart":
        expected_pattern = parse_uart_pattern(args.trigger_value).hex()
        require(
            trigger["uart_pattern_hex"] == expected_pattern,
            f"recorded UART pattern {trigger['uart_pattern_hex']!r} != {expected_pattern!r}",
        )
    else:
        require(
            int(trigger["virtual_time_target"]) == int(args.trigger_value, 0),
            "recorded virtual_time target mismatch",
        )
    require(ckpt_report["virtual_time"] == boundary["virtual_time"], "checkpoint report virtual_time mismatch")
    require(
        ckpt_report["completed_turns"] == boundary["completed_turns"],
        "checkpoint report completed_turns mismatch",
    )
    require(
        ckpt_report["deferral_steps"] == boundary["deferral_steps"],
        "checkpoint report deferral_steps mismatch",
    )
    checkpoint_bytes = checkpoint_path.read_bytes()
    require(ckpt_report["bytes"] == len(checkpoint_bytes), "checkpoint size report mismatch")
    expected_sha = hashlib.sha256(checkpoint_bytes[:-32]).hexdigest()
    require(ckpt_report["sha256"] == expected_sha, "checkpoint trailer SHA-256 mismatch")
    require(checkpoint_bytes[-32:].hex() == expected_sha, "checkpoint trailer bytes mismatch")
    if args.trigger == "vtime":
        target = int(args.trigger_value, 0)
        require(
            ckpt_report["virtual_time"] >= target,
            f"checkpoint virtual_time {ckpt_report['virtual_time']} < target {target}",
        )

    # ADR-0007 §8.1 continuation equivalence on observable outputs.
    require(result_u["status"] == "SUCCESS", f"uninterrupted status={result_u['status']}")
    require(result_r["status"] == "SUCCESS", f"restored status={result_r['status']}")
    require(
        result_u["exit_code"] == result_r["exit_code"] == 0,
        f"exit code mismatch: uninterrupted={result_u['exit_code']} restored={result_r['exit_code']}",
    )
    require(
        uart_u == uart_c + uart_r,
        "UART TX continuation is not byte-identical: "
        f"uninterrupted={len(uart_u)} checkpoint={len(uart_c)} restored={len(uart_r)}",
    )
    unint_cycles = int(result_u["cycles"])
    restored_cycles = int(result_r["cycles"])
    ckpt_turns = ckpt_report["completed_turns"]
    require(
        sum(ckpt_turns) + restored_cycles == unint_cycles,
        f"turn count mismatch: checkpoint {sum(ckpt_turns)} + restored {restored_cycles} != uninterrupted {unint_cycles}",
    )
    require(
        sum(restore_final["completed_turns"]) == unint_cycles,
        "restored final per-hart turn counts do not sum to uninterrupted turns",
    )
    require(
        restore_start["completed_turns"] == ckpt_turns,
        "restore start completed_turns != checkpoint completed_turns",
    )
    require(
        restore_start["virtual_time"] == ckpt_report["virtual_time"],
        "restore start virtual_time != checkpoint virtual_time",
    )
    require(
        restore_start["virtualized"] == ckpt_report["virtualized"],
        "restore start virtualization != checkpoint virtualization",
    )
    final_turn_ok = all(
        final >= start
        for final, start in zip(restore_final["completed_turns"], restore_start["completed_turns"])
    )
    require(final_turn_ok, "restored per-hart turn counter moved backwards")
    require(
        sum(
            final - start
            for final, start in zip(
                restore_final["completed_turns"], restore_start["completed_turns"]
            )
        )
        == restored_cycles,
        "restored per-hart turn delta does not match restored cycles",
    )
    unint_vtime = final_virtual_time_from_trace(trace_unint, args.syscon_filter)
    restore_trace_vtime = final_virtual_time_from_trace(trace_restore, args.syscon_filter)
    require(
        restore_trace_vtime == restore_final["virtual_time"],
        f"restore trace final virtual_time {restore_trace_vtime} != report {restore_final['virtual_time']}",
    )
    require(
        unint_vtime == restore_final["virtual_time"],
        f"final virtual_time mismatch: uninterrupted {unint_vtime} != restored {restore_final['virtual_time']}",
    )
    if args.require_checkpoint_virtualized:
        require(
            any(ckpt_report["virtualized"]),
            f"checkpoint did not record any V=1 active hart: {ckpt_report['virtualized']}",
        )
        require(
            any(restore_start["virtualized"]),
            f"restore start did not record any V=1 active hart: {restore_start['virtualized']}",
        )
    restore_work = None
    if args.require_aia_restore_work:
        restore_work = verify_aia_restore_work(trace_restore, header)
    guest_file_trace = None
    if args.require_guest_file_trace is not None:
        # Writes on both sides prove the guest file was in use when it was saved.
        guests = args.require_guest_file_trace
        guest_file_trace = {
            "before_checkpoint": count_guest_file_writes(
                trace_ckpt, header, guests, "before the checkpoint"
            ),
            "after_restore": count_guest_file_writes(
                trace_restore, header, guests, "after the restore"
            ),
        }

    result = {
        "name": args.name,
        "trigger": args.trigger,
        "trigger_value": args.trigger_value,
        "uart_bytes": {"uninterrupted": len(uart_u), "checkpoint": len(uart_c), "restored": len(uart_r)},
        "exit_code": result_u["exit_code"],
        "turns": {
            "uninterrupted": unint_cycles,
            "checkpoint_completed_turns": ckpt_turns,
            "restored_cycles": restored_cycles,
            "restored_final_completed_turns": restore_final["completed_turns"],
        },
        "virtual_time": {
            "checkpoint": ckpt_report["virtual_time"],
            "restored_start": restore_start["virtual_time"],
            "final_uninterrupted": unint_vtime,
            "final_restored": restore_final["virtual_time"],
        },
        "deferral_steps": ckpt_report["deferral_steps"],
        "virtualized": {
            "checkpoint": ckpt_report["virtualized"],
            "restore_start": restore_start["virtualized"],
            "restore_final": restore_final["virtualized"],
        },
        "checkpoint": {
            "bytes": len(checkpoint_bytes),
            "sha256_trailer": ckpt_report["sha256"],
        },
        "wall_seconds": {
            "uninterrupted": t_unint,
            "boot_to_checkpoint": t_ckpt,
            "restore_run": t_restore,
            "saved_vs_uninterrupted": t_unint - t_restore,
        },
    }
    if restore_work is not None:
        result["aia_restore_work"] = restore_work
    if guest_file_trace is not None:
        result["guest_file_trace"] = guest_file_trace
    (out_dir / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    print(
        f"PASS [{args.name}]: UART concatenation exact ({len(uart_u)} bytes), "
        f"exit={result_u['exit_code']}, turns {sum(ckpt_turns)}+{restored_cycles}={unint_cycles}, "
        f"vtime={restore_final['virtual_time']}, checkpoint={len(checkpoint_bytes)} bytes, "
        f"boot-to-checkpoint={t_ckpt:.2f}s, restored-run={t_restore:.2f}s, "
        f"uninterrupted={t_unint:.2f}s, saved={t_unint - t_restore:.2f}s, "
        f"deferral_steps={ckpt_report['deferral_steps']}"
    )
    if args.require_checkpoint_virtualized:
        print(f"    V=1 at checkpoint: {ckpt_report['virtualized']}")
    if restore_work is not None:
        print(
            f"    AIA restore work: {restore_work['aplic_s_msis']} APLIC->IMSIC MSIs, "
            f"{restore_work['s_mode_ipi_doorbells']} S-mode IMSIC IPIs on "
            f"{restore_work['ipi_target_harts']} Hart page(s)"
        )
    if guest_file_trace is not None:
        print(
            f"    AIA KVM guest-file MSIs: {guest_file_trace['before_checkpoint']} before checkpoint, "
            f"{guest_file_trace['after_restore']} after restore"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
