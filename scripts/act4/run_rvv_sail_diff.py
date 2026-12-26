#!/usr/bin/env python3
"""RVV 1.0 Sail 0.17.1 golden differential verification runner for ruscv-sim."""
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
    sha256_bytes,
    sha256_path,
)
from config_gen import derive_sail_config  # noqa: E402
from provision import REPO_ROOT, load_pins, provision_all  # noqa: E402

GUESTS_DIR = SCRIPTS_DIR / "rvv_diff_tests"
SUPPORTED_VLENS = (128, 256)
GCC_MARCH = "rv64gcv_zba_zbb_zbs_zicond_zfa_zfhmin_zicbom_zicboz_zvbb_zvfhmin"
GCC_MABI = "lp64d"
DEFAULT_MAX_CYCLES = 2_000_000
DEFAULT_HOST_TIMEOUT_S = 60
SIGNATURE_GRANULARITY = 8


def vlen_to_exp(vlen: int) -> int:
    """Validate RVV VLEN (power of two in 128..=65536) and return log2(VLEN)."""
    if isinstance(vlen, bool) or not isinstance(vlen, int) or vlen < 128 or vlen > 65536 or (vlen & (vlen - 1)) != 0:
        raise ValueError(f"Invalid RVV VLEN {vlen!r}: expected power of two in 128..=65536")
    return vlen.bit_length() - 1


def derive_rvv_sail_config(template_text: str, vlen: int) -> dict:
    """Derive a Sail 0.17.1 config matching `ruscv-sim --isa rva23u64 --vlen <N>`."""
    vlen_exp = vlen_to_exp(vlen)
    overrides = {
        "memory": {
            "misaligned": {
                "exceptions": {
                    "load_store": {"None": None},
                    "vector": {"None": None},
                    "amo": {"None": None},
                }
            }
        },
        "extensions": {
            "M": {"supported": True},
            "A": {"supported": True},
            "F": {"supported": True},
            "D": {"supported": True},
            "Zca": {"supported": True},
            "Zcd": {"supported": True},
            "Zba": {"supported": True},
            "Zbb": {"supported": True},
            "Zbs": {"supported": True},
            "Zicond": {"supported": True},
            "Zfa": {"supported": True},
            "Zfhmin": {"supported": True},
            "Zicbom": {"supported": True},
            "Zicboz": {"supported": True},
            "Zvbb": {"supported": True},
            "Zvfhmin": {"supported": True},
            "Zicclsm": {"supported": True},
            "Zicntr": {"supported": True},
            "U": {"supported": True},
            "S": {"supported": True},
            "Svbare": {"supported": True},
            "Sv39": {"supported": True},
            "Sv48": {"supported": True},
            "Sv57": {"supported": True},
            "Svadu": {"supported": True},
            "Svpbmt": {"supported": True},
            "Smnpm": {
                "supported": True,
                "supported_pmlen_7": True,
                "supported_pmlen_16": True,
            },
            "Ssnpm": {
                "supported": True,
                "supported_pmlen_7": True,
                "supported_pmlen_16": True,
            },
            "V": {
                "support_level": "Full",
                "vlen_exp": vlen_exp,
                "elen_exp": 6,
                "reserved_behavior": {
                    "illegal_vtype": "IllegalVtype_SetVill",
                    "vstart_out_of_bounds": "Vstart_Ignore",
                },
                "vl_use_ceil": False,
                "max_index_eew_exp": 6,
                "vstart": {
                    "zero_required": {
                        "arith": False,
                        "scalar_move": False,
                    }
                },
            },
        },
    }
    return derive_sail_config(template_text, overrides)


def _sig_lines(raw_bytes: bytes) -> list[str]:
    text = raw_bytes.decode("ascii")
    return [line.strip() for line in text.splitlines() if line.strip()]


def compare_signatures(
    sail_sig_path: Path,
    dut_sig_path: Path,
    *,
    begin_va: int | None = None,
    granularity: int = SIGNATURE_GRANULARITY,
) -> dict:
    """Compare Sail golden signature vs DUT signature byte-for-byte, fail-closed."""
    if not sail_sig_path.is_file():
        return {"matched": False, "reason": f"missing Sail signature file: {sail_sig_path}"}
    if not dut_sig_path.is_file():
        return {"matched": False, "reason": f"missing DUT signature file: {dut_sig_path}"}

    sail_bytes = sail_sig_path.read_bytes()
    dut_bytes = dut_sig_path.read_bytes()
    if not sail_bytes:
        return {"matched": False, "reason": "Sail signature file is empty"}
    if not dut_bytes:
        return {"matched": False, "reason": "DUT signature file is empty"}

    try:
        sail_words = _sig_lines(sail_bytes)
        dut_words = _sig_lines(dut_bytes)
    except UnicodeDecodeError as exc:
        return {"matched": False, "reason": f"non-ASCII signature content: {exc}"}

    if not sail_words or not dut_words:
        return {"matched": False, "reason": "signature contains zero hex words"}

    expected_chars = granularity * 2
    hex_digits = frozenset("0123456789abcdefABCDEF")
    for label, words in (("Sail", sail_words), ("DUT", dut_words)):
        for idx, word in enumerate(words):
            if len(word) != expected_chars or any(ch not in hex_digits for ch in word):
                return {
                    "matched": False,
                    "reason": (
                        f"malformed {label} signature word {idx}: {word!r} "
                        f"(expected {expected_chars} hex chars)"
                    ),
                }

    mem_bytes = len(sail_words) * granularity
    if sail_bytes == dut_bytes:
        return {
            "matched": True,
            "reason": None,
            "words": len(sail_words),
            "signature_bytes": mem_bytes,
            "ascii_bytes": len(sail_bytes),
            "sail_sha256": sha256_bytes(sail_bytes),
            "dut_sha256": sha256_bytes(dut_bytes),
        }

    # Locate first mismatching word / byte offset for precise diagnostics.
    n_common = min(len(sail_words), len(dut_words))
    mismatch_idx = None
    for idx in range(n_common):
        if sail_words[idx] != dut_words[idx]:
            mismatch_idx = idx
            break
    if mismatch_idx is None:
        mismatch_idx = n_common

    sail_val = sail_words[mismatch_idx] if mismatch_idx < len(sail_words) else "<EOF>"
    dut_val = dut_words[mismatch_idx] if mismatch_idx < len(dut_words) else "<EOF>"
    byte_offset = mismatch_idx * granularity
    va_hex = hex(begin_va + byte_offset) if begin_va is not None else None
    va_part = f", va={va_hex}" if va_hex is not None else ""
    reason = (
        f"signature mismatch at word {mismatch_idx} (byte_offset={byte_offset}{va_part}): "
        f"sail=0x{sail_val} vs dut=0x{dut_val}"
    )
    return {
        "matched": False,
        "reason": reason,
        "words": len(sail_words),
        "dut_words": len(dut_words),
        "signature_bytes": mem_bytes,
        "ascii_bytes": len(sail_bytes),
        "sail_sha256": sha256_bytes(sail_bytes),
        "dut_sha256": sha256_bytes(dut_bytes),
        "mismatch": {
            "word_index": mismatch_idx,
            "byte_offset": byte_offset,
            "va": va_hex,
            "sail_value": sail_val,
            "dut_value": dut_val,
        },
    }


def flip_one_signature_bit(src_sig_path: Path, dst_sig_path: Path) -> dict:
    """Write a copy of `src_sig_path` with 1 bit flipped in its last non-zero hex word (or first word if all zero)."""
    raw = src_sig_path.read_text(encoding="ascii")
    lines = raw.splitlines(keepends=True)
    target_idx: int | None = None
    first_idx: int | None = None
    for idx, line in enumerate(lines):
        stripped = line.rstrip("\r\n")
        if not stripped:
            continue
        if first_idx is None:
            first_idx = idx
        if int(stripped, 16) != 0:
            target_idx = idx
    if target_idx is None:
        target_idx = first_idx
    if target_idx is None:
        raise ValueError(f"Cannot flip bit in empty signature file: {src_sig_path}")

    line = lines[target_idx]
    stripped = line.rstrip("\r\n")
    ending = line[len(stripped) :]
    last_nibble = int(stripped[-1], 16)
    flipped_nibble = f"{last_nibble ^ 1:x}"
    before = stripped
    after = stripped[:-1] + flipped_nibble
    lines[target_idx] = after + ending
    dst_sig_path.parent.mkdir(parents=True, exist_ok=True)
    dst_sig_path.write_text("".join(lines), encoding="ascii")
    return {
        "word_index": target_idx,
        "before": before,
        "after": after,
    }


def run_negative_control(
    sail_sig_path: Path,
    control_sig_path: Path,
    dut_sig_path: Path,
    *,
    begin_va: int | None = None,
    granularity: int = SIGNATURE_GRANULARITY,
) -> dict:
    """Prove `compare_signatures` fails closed on a 1-bit signature mutation."""
    mutation = flip_one_signature_bit(sail_sig_path, control_sig_path)
    cmp_res = compare_signatures(
        control_sig_path,
        dut_sig_path,
        begin_va=begin_va,
        granularity=granularity,
    )
    control_ok = (not cmp_res["matched"]) and (cmp_res.get("mismatch", {}).get("word_index") == mutation["word_index"])
    return {
        "mutation": mutation,
        "matched": cmp_res["matched"],
        "reason": cmp_res.get("reason"),
        "control_ok": control_ok,
    }


def discover_guests(guests_dir: Path = GUESTS_DIR) -> list[Path]:
    guests = sorted(p for p in guests_dir.glob("*.S") if p.is_file() and not p.is_symlink())
    if not guests:
        raise FileNotFoundError(f"No RVV differential guest .S files found in {guests_dir}")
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


def run_sail_guest(
    sail_exe: Path,
    sail_cfg: Path,
    elf_path: Path,
    sig_out: Path,
    *,
    granularity: int = SIGNATURE_GRANULARITY,
    timeout_s: int = DEFAULT_HOST_TIMEOUT_S,
) -> dict:
    sig_out.parent.mkdir(parents=True, exist_ok=True)
    if sig_out.exists():
        sig_out.unlink()
    cmd = [
        str(sail_exe),
        "--config",
        str(sail_cfg),
        "--test-signature",
        str(sig_out),
        "--signature-granularity",
        str(granularity),
        str(elf_path),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
    combined = proc.stdout + proc.stderr
    ok = proc.returncode == 0 and "SUCCESS" in combined and sig_out.is_file() and sig_out.stat().st_size > 0
    return {
        "command": cmd,
        "returncode": proc.returncode,
        "ok": ok,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }


def run_dut_guest(
    sim_bin: Path,
    elf_path: Path,
    sig_out: Path,
    *,
    vlen: int,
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
        "rva23u64",
        "--vlen",
        str(vlen),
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


def evaluate_rvv_report(
    *,
    vlen: int,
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
        errors.append("no RVV differential guests executed")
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
        "suite": f"rvv-sail-vlen{vlen}",
        "isa_profile": "rva23u64",
        "rvv": True,
        "zvbb": True,
        "zvfhmin": True,
        "pointer_masking": True,
        "vlen": vlen,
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


def run_for_vlen(
    vlen: int,
    *,
    workdir: str | Path | None = None,
    sim_bin: Path | None = None,
    allow_network: bool = True,
) -> tuple[dict, Path]:
    start_t = time.monotonic()
    vlen_to_exp(vlen)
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

    suite_name = f"rvv-sail-vlen{vlen}"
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
    sail_cfg = derive_rvv_sail_config(sail_template.read_text(encoding="utf-8"), vlen)
    sail_cfg_path = config_dir / f"sail_rvv_vlen{vlen}.json"
    sail_cfg_path.write_text(json.dumps(sail_cfg, indent=2) + "\n", encoding="utf-8")

    guests = discover_guests()
    results: list[dict] = []
    negative_control: dict | None = None
    extra_errors: list[str] = []

    for guest_src in guests:
        stem = guest_src.stem
        elf_path = work_dir / f"{stem}.elf"
        sail_sig_path = evidence_dir / "sigs" / f"{stem}.sail.sig"
        dut_sig_path = evidence_dir / "sigs" / f"{stem}.dut.sig"

        compile_guest(guest_src, elf_path, gcc_exe)
        begin_va = find_symbol_va(elf_path, nm_exe, "begin_signature")
        end_va = find_symbol_va(elf_path, nm_exe, "end_signature")

        sail_res = run_sail_guest(sail_exe, sail_cfg_path, elf_path, sail_sig_path)
        dut_res = run_dut_guest(sim_path, elf_path, dut_sig_path, vlen=vlen)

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

    report = evaluate_rvv_report(
        vlen=vlen,
        sail_version=pins["sail"]["version"],
        gcc_version=pins["gcc"]["version"],
        guests=[g.name for g in guests],
        results=results,
        negative_control=negative_control,
        elapsed_s=time.monotonic() - start_t,
        extra_errors=extra_errors,
    )
    report_path = evidence_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report, report_path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--vlen",
        required=True,
        choices=("128", "256", "all"),
        help="RVV VLEN to verify against Sail 0.17.1 (128, 256, or all)",
    )
    parser.add_argument("--workdir", help="Override ACT4 cache/work directory (default: $ACT4_WORKDIR or target/act4)")
    parser.add_argument("--sim-bin", type=Path, help="Path to ruscv-sim binary (default: target/release/ruscv-sim)")
    parser.add_argument("--skip-provision", action="store_true", help="Require cached upstream/tools offline")
    args = parser.parse_args(argv)

    vlens = list(SUPPORTED_VLENS) if args.vlen == "all" else [int(args.vlen)]
    all_ok = True
    summaries = []
    for vlen in vlens:
        report, report_path = run_for_vlen(
            vlen,
            workdir=args.workdir,
            sim_bin=args.sim_bin,
            allow_network=not args.skip_provision,
        )
        summary = {k: v for k, v in report.items() if k != "results"}
        summary["report_path"] = str(report_path)
        summaries.append(summary)
        if not report["success"]:
            all_ok = False

    print(json.dumps(summaries if len(summaries) > 1 else summaries[0], indent=2))
    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
