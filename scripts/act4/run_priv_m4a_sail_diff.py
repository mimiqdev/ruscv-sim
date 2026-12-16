#!/usr/bin/env python3
"""M4-A (H Hypervisor state, h*/vs* CSRs, traps & delegation) Sail 0.17.1 differential runner."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import subprocess
import sys

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
sys.path.insert(0, str(SCRIPT_DIR))

from accounting import classify_cli_output
from config_gen import derive_sail_config
from provision import REPO_ROOT as ACT4_REPO_ROOT, load_pins, provision_all, resolve_workdir

DEFAULT_HOST_TIMEOUT_S = 60
DEFAULT_MAX_CYCLES = 500_000
EXPECTED_M4A_SIGNATURE_WORDS = 84
EXPECTED_HUPMM_SIGNATURE_WORDS = 10


def _is_hex_word64(line: str) -> bool:
    return len(line) == 16 and all(ch in "0123456789abcdefABCDEF" for ch in line)


def derive_priv_m4a_sail_config(template_text: str, pointer_masking: bool = False) -> dict:
    """Derive a Sail 0.17.1 config matching `ruscv-sim --isa rv64imafdc --pmp-entries 16 --ssstateen --sscofpmf --hypervisor` (plus optional `--pointer-masking=true`)."""
    overrides = {
        "base": {
            "xlen": 64,
            "E": False,
            "writable_fiom": True,
            "misa": {
                "implemented": True,
                "has_non_standard_extensions": False,
            },
            "mstatus": {
                "vs_legal_states": "ExtContext_Off",
            },
            "medeleg": {
                "delegatable_bits": {
                    "len": 64,
                    "value": "0x0000_0000_00F0_B7FF",
                }
            },
            "mideleg": {
                "delegatable_bits": {
                    "len": "xlen",
                    "value": "0x0000_0000_0000_2222",
                },
                "read_only_one_bits": {
                    "len": "xlen",
                    "value": "0x0000_0000_0000_0000",
                },
            },
        },
        "extensions": {
            "M": {"supported": True, "mutable_misa": False},
            "A": {"supported": True, "mutable_misa": False},
            "F": {"supported": True, "mutable_misa": False},
            "D": {"supported": True, "mutable_misa": False},
            "C": {"supported": True, "mutable_misa": False},
            "Zca": {"supported": True},
            "Zcd": {"supported": True},
            "S": {
                "supported": True,
                "mutable_misa": False,
                "interrupts": {
                    "software": {"supported": True},
                    "external": {"supported": True},
                    "timer": {"supported": True},
                },
            },
            "U": {"supported": True, "mutable_misa": False},
            "H": {
                "supported": True,
                "mutable_misa": False,
                "geilen": 0,
                "hedeleg_zero_writable": True,
                "hgatp_modes": {
                    "Sv32x4": False,
                    "Sv39x4": True,
                    "Sv48x4": False,
                    "Sv57x4": False,
                },
                "vsatp_modes": {
                    "Sv32": False,
                    "Sv39": True,
                    "Sv48": False,
                    "Sv57": False,
                },
            },
            "Sstc": {"supported": True},
            "Svbare": {"supported": True},
            "Sv39": {"supported": True},
            "Sv48": {"supported": False},
            "Sv57": {"supported": False},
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
                "mstateen1": {"SE1": "CSRBit_Writable"},
                "mstateen2": {"SE2": "CSRBit_Writable"},
                "mstateen3": {"SE3": "CSRBit_Writable"},
                "hstateen0": {
                    "ENVCFG": "CSRBit_Writable",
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
            "Zicntr": {"supported": True},
            "Zihpm": {"supported": True},
            "Zicsr": {"supported": True},
            "Zifencei": {"supported": True},
        },
    }
    if pointer_masking:
        overrides["extensions"]["Smnpm"] = {
            "supported": True,
            "supported_pmlen_7": True,
            "supported_pmlen_16": True,
        }
        overrides["extensions"]["Ssnpm"] = {
            "supported": True,
            "supported_pmlen_7": True,
            "supported_pmlen_16": True,
        }

    return derive_sail_config(template_text, overrides, pmp_entries=16)


def run_command(
    cmd: list[str],
    cwd: Path | None = None,
    check: bool = True,
    timeout_s: int = DEFAULT_HOST_TIMEOUT_S,
) -> subprocess.CompletedProcess:
    proc = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout_s,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"command failed (exit={proc.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc


def compile_guest(gcc: Path, src: Path, elf: Path) -> None:
    elf.unlink(missing_ok=True)
    link_ld = SCRIPT_DIR / "link.ld"
    run_command(
        [
            str(gcc),
            "-march=rv64imafdc_zicsr_zifencei",
            "-mabi=lp64d",
            "-mcmodel=medany",
            "-nostdlib",
            "-nostartfiles",
            f"-I{SCRIPT_DIR / 'priv_m3b_diff_tests'}",
            f"-T{link_ld}",
            str(src),
            "-o",
            str(elf),
        ]
    )
    if not elf.is_file() or elf.stat().st_size == 0:
        raise RuntimeError(f"compiler produced no output ELF at {elf}")


def run_sail_signature(sail_bin: Path, config_path: Path, elf: Path, sig_path: Path) -> None:
    run_command(
        [
            str(sail_bin),
            f"--config={config_path}",
            f"--test-signature={sig_path}",
            "--signature-granularity=8",
            str(elf),
        ]
    )


def run_ruscv_signature(
    sim_bin: Path,
    elf: Path,
    sig_path: Path | None,
    max_cycles: int = DEFAULT_MAX_CYCLES,
    hypervisor: bool = True,
    pointer_masking: bool = False,
    timeout_s: int = DEFAULT_HOST_TIMEOUT_S,
) -> subprocess.CompletedProcess:
    cmd = [
        str(sim_bin),
        "run",
        str(elf),
        "--isa",
        "rv64imafdc",
        "--pmp-entries",
        "16",
        "--ssstateen",
        "--sscofpmf",
    ]
    if pointer_masking:
        cmd.append("--pointer-masking=true")
    if hypervisor:
        cmd.append("--hypervisor")
    cmd.extend(["--max-cycles", str(max_cycles)])
    if sig_path is not None:
        cmd.extend(["--signature", str(sig_path), "--signature-granularity", "8"])
    return run_command(cmd, check=False, timeout_s=timeout_s)


def compare_signatures(
    sail_sig: Path,
    ruscv_sig: Path,
    expected_words: int | None = None,
) -> tuple[bool, int | None]:
    if not sail_sig.is_file() or not ruscv_sig.is_file():
        return False, 0
    sail_bytes = sail_sig.read_bytes()
    ruscv_bytes = ruscv_sig.read_bytes()
    try:
        sail_text = sail_bytes.decode("utf-8")
        ruscv_text = ruscv_bytes.decode("utf-8")
    except UnicodeDecodeError:
        return False, 0
    sail_lines = sail_text.splitlines()
    ruscv_lines = ruscv_text.splitlines()
    if not sail_lines or not ruscv_lines:
        return False, 0
    if expected_words is not None and (
        len(sail_lines) != expected_words or len(ruscv_lines) != expected_words
    ):
        return False, min(len(sail_lines), len(ruscv_lines))
    for idx in range(max(len(sail_lines), len(ruscv_lines))):
        a = sail_lines[idx] if idx < len(sail_lines) else "<EOF>"
        b = ruscv_lines[idx] if idx < len(ruscv_lines) else "<EOF>"
        if not _is_hex_word64(a) or not _is_hex_word64(b) or a != b:
            return False, idx
    if sail_bytes != ruscv_bytes:
        sail_raw_lines = sail_bytes.splitlines(keepends=True)
        ruscv_raw_lines = ruscv_bytes.splitlines(keepends=True)
        for idx in range(max(len(sail_raw_lines), len(ruscv_raw_lines))):
            ra = sail_raw_lines[idx] if idx < len(sail_raw_lines) else b""
            rb = ruscv_raw_lines[idx] if idx < len(ruscv_raw_lines) else b""
            if ra != rb:
                return False, idx
        return False, 0
    return True, None


def _validate_signature_file(sig_path: Path, expected_words: int | None = None) -> tuple[bool, str]:
    if not sig_path.is_file():
        return False, f"signature file missing: {sig_path}"
    lines = sig_path.read_text(encoding="utf-8").splitlines()
    if not lines:
        return False, "empty signature"
    if expected_words is not None and len(lines) != expected_words:
        return False, f"signature length mismatch: got {len(lines)}, expected {expected_words}"
    for idx, line in enumerate(lines):
        if not _is_hex_word64(line):
            return False, f"malformed signature line {idx}: {line!r}"
    return True, "ok"


def evaluate_negative_control(
    neg_outcome: dict,
    sail_sig: Path,
    neg_sig: Path,
    max_cycles: int = DEFAULT_MAX_CYCLES,
    expected_words: int | None = None,
) -> tuple[bool, str]:
    """Validate that a negative-control run terminates as a clean guest failure
    or genuine signature divergence, rejecting `NoProgress`, simulator errors, and
    empty/malformed/truncated signatures."""
    classification = neg_outcome.get("classification")
    reason = neg_outcome.get("reason")
    neg_exec = neg_outcome.get("execution_result") or {}
    cycles = neg_exec.get("cycles")
    if classification == "simulator-error" or neg_exec.get("error"):
        return (
            False,
            f"simulator error during negative control: classification={classification} "
            f"reason={reason} exec={neg_exec}",
        )
    if cycles is None or cycles >= max_cycles:
        return (
            False,
            f"negative control did not finish within cycle budget: cycles={cycles}",
        )
    if classification == "guest-fail":
        return True, "guest-fail"
    if classification == "guest-pass":
        valid_sig, sig_err = _validate_signature_file(neg_sig, expected_words=expected_words)
        if not valid_sig:
            return False, f"invalid negative-control signature: {sig_err}"
        valid_ref, ref_err = _validate_signature_file(sail_sig, expected_words=expected_words)
        if not valid_ref:
            return False, f"invalid reference signature: {ref_err}"
        ref_words = [line.lower() for line in sail_sig.read_text(encoding="utf-8").splitlines()]
        neg_words = [line.lower() for line in neg_sig.read_text(encoding="utf-8").splitlines()]
        if ref_words != neg_words:
            return True, "signature-mismatch"
        return False, "negative control without --hypervisor unexpectedly matched Sail H"
    return (
        False,
        f"unexpected negative-control classification={classification} reason={reason}",
    )


def run_m4a_diff(
    workdir: Path | None,
    sim_bin: Path,
    skip_provision: bool = False,
) -> dict:
    # Invalidate any prior report before provisioning, binary validation, config
    # generation, or compilation so an early failure never leaves stale success evidence.
    (resolve_workdir(workdir) / "diff_m4a" / "report.json").unlink(missing_ok=True)
    pins = load_pins()
    paths = provision_all(workdir, allow_network=not skip_provision)
    root = paths["workdir"]
    out_dir = root / "diff_m4a"
    report_path = out_dir / "report.json"
    report_path.unlink(missing_ok=True)
    sail_bin = paths["sail_bin"] / "sail_riscv_sim"
    gcc_bin = paths["gcc_bin"] / "riscv64-unknown-elf-gcc"
    if not sail_bin.exists():
        raise FileNotFoundError(f"missing Sail binary at {sail_bin}")
    if not gcc_bin.exists():
        raise FileNotFoundError(f"missing GCC binary at {gcc_bin}")
    if not sim_bin.exists():
        raise FileNotFoundError(f"missing ruscv-sim binary at {sim_bin}")

    expected_sail_version = str(pins["sail"]["version"]).strip()
    sail_version = run_command([str(sail_bin), "--version"]).stdout.strip()
    if sail_version != expected_sail_version:
        raise RuntimeError(
            f"Sail version mismatch: expected pinned {expected_sail_version!r}, got {sail_version!r}"
        )

    out_dir.mkdir(parents=True, exist_ok=True)
    tmpl = run_command([str(sail_bin), "--print-default-config"]).stdout
    cfg_path = out_dir / "sail_m4a.json"
    cfg_path.write_text(json.dumps(derive_priv_m4a_sail_config(tmpl), indent=2), encoding="utf-8")

    src = SCRIPT_DIR / "priv_m4a_diff_tests" / "m4a_hypervisor_csrs_traps.S"
    elf = out_dir / "m4a_hypervisor_csrs_traps.elf"
    compile_guest(gcc_bin, src, elf)

    sail_sig = out_dir / "sail.sig"
    ruscv_sig = out_dir / "ruscv.sig"
    neg_sig = out_dir / "ruscv_no_h.sig"

    sail_sig.unlink(missing_ok=True)
    ruscv_sig.unlink(missing_ok=True)
    neg_sig.unlink(missing_ok=True)
    run_sail_signature(sail_bin, cfg_path, elf, sail_sig)
    res = run_ruscv_signature(sim_bin, elf, ruscv_sig, hypervisor=True)
    pos_outcome = classify_cli_output(
        res.stdout,
        res.stderr,
        res.returncode,
        timed_out=False,
        max_cycles=DEFAULT_MAX_CYCLES,
    )
    if res.returncode != 0 or pos_outcome["classification"] != "guest-pass":
        raise RuntimeError(
            f"ruscv-sim --hypervisor failed (exit={res.returncode}, "
            f"classification={pos_outcome['classification']}): {res.stderr}"
        )
    matched, first_diff = compare_signatures(
        sail_sig, ruscv_sig, expected_words=EXPECTED_M4A_SIGNATURE_WORDS
    )
    if not matched:
        s_lines = sail_sig.read_text(encoding="utf-8").splitlines() if sail_sig.is_file() else []
        r_lines = ruscv_sig.read_text(encoding="utf-8").splitlines() if ruscv_sig.is_file() else []
        raise AssertionError(
            f"Sail vs ruscv-sim M4-A signature mismatch at line {first_diff} "
            f"(sail_exists={sail_sig.is_file()}, ruscv_exists={ruscv_sig.is_file()}): "
            f"sail={s_lines[first_diff] if first_diff < len(s_lines) else '<EOF>'} "
            f"ruscv={r_lines[first_diff] if first_diff < len(r_lines) else '<EOF>'}"
        )

    # Negative control: omitting --hypervisor must terminate as a clean guest-fail
    # (or signature mismatch), never via NoProgress / simulator-error / timeout.
    neg_res = run_ruscv_signature(sim_bin, elf, neg_sig, hypervisor=False)
    neg_check_res = neg_res
    if (
        neg_res.returncode == 1
        and neg_res.stderr.strip()
        == "Error: --signature requested, but no signature data was produced"
    ):
        neg_check_res = run_ruscv_signature(sim_bin, elf, None, hypervisor=False)
    neg_outcome = classify_cli_output(
        neg_check_res.stdout,
        neg_check_res.stderr,
        neg_check_res.returncode,
        timed_out=False,
        max_cycles=DEFAULT_MAX_CYCLES,
    )
    neg_exec = neg_outcome.get("execution_result") or {}
    neg_ok, neg_reason = evaluate_negative_control(
        neg_outcome,
        sail_sig,
        neg_sig,
        max_cycles=DEFAULT_MAX_CYCLES,
        expected_words=EXPECTED_M4A_SIGNATURE_WORDS,
    )
    if not neg_ok:
        raise AssertionError(neg_reason)
    neg_diverged = True

    # Secondary differential check: hstatus.HUPMM (bits 49:48) + henvcfg.PMM under --pointer-masking=true.
    hupmm_cfg_path = out_dir / "sail_m4a_hupmm.json"
    hupmm_cfg_path.write_text(
        json.dumps(derive_priv_m4a_sail_config(tmpl, pointer_masking=True), indent=2),
        encoding="utf-8",
    )
    hupmm_src = SCRIPT_DIR / "priv_m4a_diff_tests" / "m4a_hupmm.S"
    hupmm_elf = out_dir / "m4a_hupmm.elf"
    compile_guest(gcc_bin, hupmm_src, hupmm_elf)
    hupmm_sail_sig = out_dir / "sail_hupmm.sig"
    hupmm_ruscv_sig = out_dir / "ruscv_hupmm.sig"
    hupmm_neg_sig = out_dir / "ruscv_hupmm_nopm.sig"
    hupmm_sail_sig.unlink(missing_ok=True)
    hupmm_ruscv_sig.unlink(missing_ok=True)
    hupmm_neg_sig.unlink(missing_ok=True)
    run_sail_signature(sail_bin, hupmm_cfg_path, hupmm_elf, hupmm_sail_sig)
    hupmm_res = run_ruscv_signature(
        sim_bin, hupmm_elf, hupmm_ruscv_sig, hypervisor=True, pointer_masking=True
    )
    hupmm_pos = classify_cli_output(
        hupmm_res.stdout,
        hupmm_res.stderr,
        hupmm_res.returncode,
        timed_out=False,
        max_cycles=DEFAULT_MAX_CYCLES,
    )
    if hupmm_res.returncode != 0 or hupmm_pos["classification"] != "guest-pass":
        raise RuntimeError(
            f"ruscv-sim --hypervisor --pointer-masking=true failed "
            f"(exit={hupmm_res.returncode}, classification={hupmm_pos['classification']}): "
            f"{hupmm_res.stderr}"
        )
    hupmm_matched, hupmm_diff = compare_signatures(
        hupmm_sail_sig, hupmm_ruscv_sig, expected_words=EXPECTED_HUPMM_SIGNATURE_WORDS
    )
    if not hupmm_matched:
        s_lines = (
            hupmm_sail_sig.read_text(encoding="utf-8").splitlines()
            if hupmm_sail_sig.is_file()
            else []
        )
        r_lines = (
            hupmm_ruscv_sig.read_text(encoding="utf-8").splitlines()
            if hupmm_ruscv_sig.is_file()
            else []
        )
        raise AssertionError(
            f"Sail vs ruscv-sim HUPMM signature mismatch at line {hupmm_diff} "
            f"(sail_exists={hupmm_sail_sig.is_file()}, ruscv_exists={hupmm_ruscv_sig.is_file()}): "
            f"sail={s_lines[hupmm_diff] if hupmm_diff < len(s_lines) else '<EOF>'} "
            f"ruscv={r_lines[hupmm_diff] if hupmm_diff < len(r_lines) else '<EOF>'}"
        )
    hupmm_neg_res = run_ruscv_signature(
        sim_bin, hupmm_elf, hupmm_neg_sig, hypervisor=True, pointer_masking=False
    )
    hupmm_neg_outcome = classify_cli_output(
        hupmm_neg_res.stdout,
        hupmm_neg_res.stderr,
        hupmm_neg_res.returncode,
        timed_out=False,
        max_cycles=DEFAULT_MAX_CYCLES,
    )
    hupmm_neg_ok, hupmm_neg_reason = evaluate_negative_control(
        hupmm_neg_outcome,
        hupmm_sail_sig,
        hupmm_neg_sig,
        max_cycles=DEFAULT_MAX_CYCLES,
        expected_words=EXPECTED_HUPMM_SIGNATURE_WORDS,
    )
    if not hupmm_neg_ok:
        raise AssertionError(f"HUPMM negative control failed: {hupmm_neg_reason}")

    gcc_version = run_command([str(gcc_bin), "--version"]).stdout.splitlines()[0].strip()
    words = len(sail_sig.read_text(encoding="utf-8").splitlines())
    hupmm_words = len(hupmm_sail_sig.read_text(encoding="utf-8").splitlines())
    report = {
        "suite": "priv-m4a-sail",
        "isa_profile": "rv64imafdc",
        "pmp_entries": 16,
        "ssstateen": True,
        "sscofpmf": True,
        "hypervisor": True,
        "sail_version": sail_version,
        "gcc_version": gcc_version,
        "signature_words": words,
        "exact_match": matched,
        "hupmm_signature_words": hupmm_words,
        "hupmm_exact_match": hupmm_matched,
        "hupmm_negative_control": hupmm_neg_reason,
        "negative_control_diverged": neg_diverged,
        "negative_control_status": neg_exec.get("status"),
        "negative_control_error": neg_exec.get("error"),
        "negative_control_cycles": neg_exec.get("cycles"),
    }
    (out_dir / "report.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="M4-A (H Hypervisor 1.0) Sail 0.17.1 differential runner."
    )
    parser.add_argument(
        "--workdir",
        type=Path,
        default=resolve_workdir(None),
        help="Override ACT4 cache/work directory (default: $ACT4_WORKDIR or target/act4)",
    )
    parser.add_argument(
        "--sim-bin",
        type=Path,
        default=ACT4_REPO_ROOT / "target/release/ruscv-sim",
        help="Path to ruscv-sim binary (default: target/release/ruscv-sim)",
    )
    parser.add_argument(
        "--skip-provision",
        action="store_true",
        help="Require cached upstream/tools offline",
    )
    args = parser.parse_args(argv)
    report = run_m4a_diff(args.workdir, args.sim_bin, skip_provision=args.skip_provision)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
