#!/usr/bin/env python3
"""M3-B (Smstateen/Ssstateen 1.0 + Sscofpmf 1.0) Sail 0.17.1 differential runner."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys
import time

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from accounting import (  # noqa: E402
    classify_cli_output,
    find_symbol_va,
    sha256_path,
)
from config_gen import derive_sail_config  # noqa: E402
from provision import REPO_ROOT, load_pins, provision_all  # noqa: E402
from run_rvv_sail_diff import (  # noqa: E402
    compare_signatures,
    run_negative_control,
    run_sail_guest,
)

GUESTS_DIR = SCRIPTS_DIR / "priv_m3b_diff_tests"
GCC_MARCH = "rv64imafdc_zicsr_zifencei"
GCC_MABI = "lp64d"
DEFAULT_MAX_CYCLES = 200_000
DEFAULT_HOST_TIMEOUT_S = 60
SIGNATURE_GRANULARITY = 8


def derive_priv_m3b_sail_config(template_text: str) -> dict:
    """Derive a Sail 0.17.1 config matching `ruscv-sim --isa rv64imafdc --pmp-entries 16 --ssstateen --sscofpmf`."""
    overrides = {
        "base": {
            "mideleg": {
                "delegatable_bits": {
                    "len": "xlen",
                    "value": "0x0000_0000_0000_2222",
                }
            },
        },
        "extensions": {
            "M": {"supported": True},
            "A": {"supported": True},
            "F": {"supported": True},
            "D": {"supported": True},
            "Zca": {"supported": True},
            "Zcd": {"supported": True},
            "Zicntr": {"supported": True},
            "Zihpm": {"supported": True},
            "U": {"supported": True},
            "S": {
                "supported": True,
                "interrupts": {
                    "software": {"supported": True},
                    "external": {"supported": True},
                    "timer": {"supported": True},
                },
            },
            "Sstc": {"supported": True},
            "Svbare": {"supported": True},
            "Sv39": {"supported": True},
            "Sscofpmf": {"supported": True},
            "Stateen": {
                "Smstateen": {"supported": True},
                "Ssstateen": {"supported": True},
                "mstateen0": {
                    "SE0": "CSRBit_Writable",
                    "ENVCFG": "CSRBit_Writable",
                    "CSRIND": "CSRBit_ReadOnlyZero",
                    "CONTEXT": "CSRBit_ReadOnlyZero",
                    "P1P13": "CSRBit_ReadOnlyZero",
                    "SRMCFG": "CSRBit_ReadOnlyZero",
                    "FCSR": "CSRBit_ReadOnlyZero",
                    "C": "CSRBit_ReadOnlyZero",
                },
                "mstateen1": {"SE1": "CSRBit_ReadOnlyZero"},
                "mstateen2": {"SE2": "CSRBit_ReadOnlyZero"},
                "mstateen3": {"SE3": "CSRBit_ReadOnlyZero"},
                "hstateen0": {
                    "ENVCFG": "CSRBit_ReadOnlyZero",
                    "CSRIND": "CSRBit_ReadOnlyZero",
                    "CONTEXT": "CSRBit_ReadOnlyZero",
                    "FCSR": "CSRBit_ReadOnlyZero",
                    "C": "CSRBit_ReadOnlyZero",
                },
                "sstateen0": {
                    "FCSR": "CSRBit_ReadOnlyZero",
                    "C": "CSRBit_ReadOnlyZero",
                },
            },
        },
    }
    return derive_sail_config(template_text, overrides, pmp_entries=16)


def discover_guests(guests_dir: Path = GUESTS_DIR) -> list[Path]:
    guests = sorted(p for p in guests_dir.glob("*.S") if p.is_file() and not p.is_symlink())
    if not guests:
        raise FileNotFoundError(f"No M3-B differential guest .S files found in {guests_dir}")
    return guests


def compile_guest(
    guest_src: Path,
    elf_out: Path,
    gcc_exe: Path,
    *,
    linker_script: Path = SCRIPTS_DIR / "link.ld",
    include_dir: Path = GUESTS_DIR,
) -> None:
    elf_out.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(gcc_exe),
        f"-march={GCC_MARCH}",
        f"-mabi={GCC_MABI}",
        "-nostdlib",
        "-nostartfiles",
        "-T",
        str(linker_script),
        "-I",
        str(include_dir),
        str(guest_src),
        "-o",
        str(elf_out),
    ]
    subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=60)


def run_dut_guest(
    sim_bin: Path,
    elf_path: Path,
    sig_out: Path,
    *,
    max_cycles: int = DEFAULT_MAX_CYCLES,
    granularity: int = SIGNATURE_GRANULARITY,
    timeout_s: int = DEFAULT_HOST_TIMEOUT_S,
) -> dict:
    sig_out.parent.mkdir(parents=True, exist_ok=True)
    if sig_out.exists():
        sig_out.unlink()
    cmd = [
        str(sim_bin.resolve()),
        "run",
        str(elf_path.resolve()),
        "--isa",
        "rv64imafdc",
        "--pmp-entries",
        "16",
        "--ssstateen",
        "--sscofpmf",
        "--max-cycles",
        str(max_cycles),
        "--signature",
        str(sig_out),
        "--signature-granularity",
        str(granularity),
    ]
    timed_out = False
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
        stdout, stderr, rc = proc.stdout, proc.stderr, proc.returncode
    except subprocess.TimeoutExpired as exc:
        stdout = exc.stdout.decode(errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode(errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        rc = None
        timed_out = True
    outcome = classify_cli_output(stdout, stderr, rc, timed_out=timed_out, max_cycles=max_cycles)
    return {
        "command": cmd,
        "returncode": rc,
        "stdout": stdout,
        "stderr": stderr,
        **outcome,
    }


def evaluate_m3b_report(
    *,
    sail_version: str,
    gcc_version: str,
    guests: list[str],
    results: list[dict],
    negative_control: dict | None,
    elapsed_s: float,
    extra_errors: list[str] | None = None,
) -> dict:
    errors = list(extra_errors or [])
    if not guests:
        errors.append("no M3-B differential guests executed")
    if len(results) != len(guests):
        errors.append(f"guest result count mismatch: expected={len(guests)}, got={len(results)}")

    passed = 0
    failed = 0
    for item in results:
        if item.get("passed"):
            passed += 1
        else:
            failed += 1
            errors.append(f"{item.get('guest')}: {item.get('error') or 'differential failure'}")

    if negative_control is None or not negative_control.get("control_ok"):
        errors.append("negative control failed to catch 1-bit signature mutation")

    return {
        "schema_version": 1,
        "suite": "priv-m3b-sail",
        "isa_profile": "rv64imafdc",
        "pmp_entries": 16,
        "ssstateen": True,
        "sscofpmf": True,
        "sail_version": sail_version,
        "gcc_version": gcc_version,
        "total": len(guests),
        "passed": passed,
        "failed": failed,
        "negative_control": negative_control,
        "elapsed_s": round(elapsed_s, 3),
        "success": len(errors) == 0,
        "errors": errors,
        "results": results,
    }


def run_suite(
    *,
    workdir: str | Path | None = None,
    sim_bin: Path | None = None,
    allow_network: bool = True,
) -> tuple[dict, Path]:
    start_t = time.monotonic()
    pins = load_pins()
    sim_path = (sim_bin or (REPO_ROOT / "target" / "release" / "ruscv-sim")).resolve()
    if not sim_path.is_file():
        raise FileNotFoundError(f"Missing simulator binary: {sim_path} (build with `cargo build --release`)")

    paths = provision_all(workdir, allow_network=allow_network)
    root = paths["workdir"]
    upstream_dir = paths["upstream"]
    sail_exe = paths["sail_bin"] / "sail_riscv_sim"
    gcc_exe = paths["gcc_bin"] / "riscv64-unknown-elf-gcc"
    nm_exe = paths["gcc_bin"] / "riscv64-unknown-elf-nm"

    suite_name = "priv-m3b-sail"
    config_dir = root / "config" / suite_name
    work_dir = root / "work" / suite_name
    evidence_dir = root / "evidence" / suite_name
    for stale in (config_dir, work_dir, evidence_dir):
        if stale.exists():
            shutil.rmtree(stale)
    config_dir.mkdir(parents=True, exist_ok=True)
    work_dir.mkdir(parents=True, exist_ok=True)
    evidence_dir.mkdir(parents=True, exist_ok=True)

    sail_template = upstream_dir / "config" / "sail" / "sail-rv64-max" / "sail.json"
    sail_cfg = derive_priv_m3b_sail_config(sail_template.read_text(encoding="utf-8"))
    sail_cfg_path = config_dir / "sail_priv_m3b.json"
    sail_cfg_path.write_text(json.dumps(sail_cfg, indent=2) + "\n", encoding="utf-8")

    guests = discover_guests()
    results: list[dict] = []
    negative_control: dict | None = None

    for guest_src in guests:
        stem = guest_src.stem
        elf_path = work_dir / f"{stem}.elf"
        sail_sig_path = evidence_dir / "sigs" / f"{stem}.sail.sig"
        dut_sig_path = evidence_dir / "sigs" / f"{stem}.dut.sig"

        compile_guest(guest_src, elf_path, gcc_exe)
        begin_va = find_symbol_va(elf_path, nm_exe, "begin_signature")
        end_va = find_symbol_va(elf_path, nm_exe, "end_signature")

        sail_res = run_sail_guest(sail_exe, sail_cfg_path, elf_path, sail_sig_path)
        dut_res = run_dut_guest(sim_path, elf_path, dut_sig_path)

        (evidence_dir / "logs" / f"{stem}.sail.stdout.txt").parent.mkdir(parents=True, exist_ok=True)
        (evidence_dir / "logs" / f"{stem}.sail.stdout.txt").write_text(sail_res["stdout"], encoding="utf-8")
        (evidence_dir / "logs" / f"{stem}.dut.stdout.txt").write_text(dut_res["stdout"], encoding="utf-8")

        cmp_res = compare_signatures(sail_sig_path, dut_sig_path, begin_va=begin_va)

        guest_error: str | None = None
        if not sail_res["ok"]:
            guest_error = f"Sail failed (rc={sail_res['returncode']})"
        elif dut_res["classification"] != "guest-pass":
            guest_error = f"DUT failed: {dut_res['classification']} ({dut_res['reason']})"
        elif not cmp_res["matched"]:
            guest_error = cmp_res["reason"]

        if negative_control is None and sail_sig_path.is_file() and dut_sig_path.is_file():
            ctrl_path = evidence_dir / "sigs" / f"{stem}.negative_control.sig"
            negative_control = run_negative_control(sail_sig_path, ctrl_path, dut_sig_path, begin_va=begin_va)

        results.append(
            {
                "guest": guest_src.name,
                "elf": str(elf_path),
                "elf_sha256": sha256_path(elf_path),
                "begin_signature": hex(begin_va),
                "end_signature": hex(end_va),
                "sail_ok": sail_res["ok"],
                "dut_classification": dut_res["classification"],
                "dut_cycles": (dut_res.get("execution_result") or {}).get("cycles"),
                "signature_comparison": cmp_res,
                "passed": guest_error is None,
                "error": guest_error,
            }
        )

    report = evaluate_m3b_report(
        sail_version=pins["sail"]["version"],
        gcc_version=pins["gcc"]["version"],
        guests=[g.name for g in guests],
        results=results,
        negative_control=negative_control,
        elapsed_s=time.monotonic() - start_t,
    )
    report_path = evidence_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report, report_path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workdir", help="Override ACT4 cache/work directory (default: $ACT4_WORKDIR or target/act4)")
    parser.add_argument("--sim-bin", type=Path, help="Path to ruscv-sim binary (default: target/release/ruscv-sim)")
    parser.add_argument("--skip-provision", action="store_true", help="Require cached upstream/tools offline")
    args = parser.parse_args(argv)

    report, report_path = run_suite(
        workdir=args.workdir,
        sim_bin=args.sim_bin,
        allow_network=not args.skip_provision,
    )
    summary = {k: v for k, v in report.items() if k != "results"}
    summary["report_path"] = str(report_path)
    print(json.dumps(summary, indent=2))
    return 0 if report["success"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
