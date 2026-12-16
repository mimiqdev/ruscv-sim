#!/usr/bin/env python3
"""M4-B (Two-stage G-stage translation, GPFs, hfence/hinval, hlv/hlvx/hsv) Sail 0.17.1 differential runner."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from accounting import classify_cli_output
from config_gen import derive_sail_config
from provision import REPO_ROOT as ACT4_REPO_ROOT, load_pins, provision_all, resolve_workdir
from run_priv_m4a_sail_diff import (
    DEFAULT_MAX_CYCLES,
    compare_signatures,
    evaluate_negative_control,
    run_command,
    run_sail_signature,
)

EXPECTED_M4B_SIGNATURE_WORDS = 57


def derive_priv_m4b_sail_config(template_text: str) -> dict:
    """Derive a Sail 0.17.1 config matching `ruscv-sim --isa rva23-scalar --max-paging sv39 --pmp-entries 16 --svinval --svnapot --pointer-masking=true --ssstateen --sscofpmf --hypervisor`."""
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
        "memory": {
            "misaligned": {
                "exceptions": {
                    "load_store": {"None": None},
                }
            }
        },
        "extensions": {
            "M": {"supported": True, "mutable_misa": False},
            "A": {"supported": True, "mutable_misa": False},
            "F": {"supported": True, "mutable_misa": False},
            "D": {"supported": True, "mutable_misa": False},
            "C": {"supported": True, "mutable_misa": False},
            "Zca": {"supported": True},
            "Zcd": {"supported": True},
            "Zba": {"supported": True},
            "Zbb": {"supported": True},
            "Zbs": {"supported": True},
            "Zcb": {"supported": True},
            "Zfa": {"supported": True},
            "Zfhmin": {"supported": True},
            "Zicbom": {"supported": True},
            "Zicboz": {"supported": True},
            "Zicclsm": {"supported": True},
            "Zicond": {"supported": True},
            "Zimop": {"supported": True},
            "Zcmop": {"supported": True},
            "Zihintntl": {"supported": True},
            "Zihintpause": {"supported": True},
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
                "implicit_vs_pte_access_sets_gstage_d": False,
                "guest_page_fault_writes_htval": True,
                "transformed_instruction": {
                    "load_address_misaligned": False,
                    "load_access_fault": False,
                    "load_page_fault": False,
                    "load_guest_page_fault": False,
                    "samo_address_misaligned": False,
                    "samo_access_fault": False,
                    "samo_page_fault": False,
                    "samo_guest_page_fault": False,
                },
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
            "Sstvecd": {"supported": True},
            "Svbare": {"supported": True},
            "Sv39": {"supported": True},
            "Sv48": {"supported": False},
            "Sv57": {"supported": False},
            "Svade": {"supported": False},
            "Svadu": {"supported": False},
            "Svinval": {"supported": True},
            "Svnapot": {"supported": True},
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
    return derive_sail_config(template_text, overrides, pmp_entries=16)


def compile_m4b_guest(gcc: Path, src: Path, elf: Path) -> None:
    elf.unlink(missing_ok=True)
    link_ld = SCRIPT_DIR / "link.ld"
    run_command(
        [
            str(gcc),
            "-march=rv64imafdc_zicsr_zifencei_h_svinval",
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


def run_ruscv_m4b_signature(
    sim_bin: Path,
    elf: Path,
    sig_path: Path | None,
    max_cycles: int = DEFAULT_MAX_CYCLES,
    hypervisor: bool = True,
) -> object:
    cmd = [
        str(sim_bin),
        "run",
        str(elf),
        "--isa",
        "rva23-scalar",
        "--max-paging",
        "sv39",
        "--pmp-entries",
        "16",
        "--svinval",
        "--svnapot",
        "--pointer-masking=true",
        "--ssstateen",
        "--sscofpmf",
    ]
    if hypervisor:
        cmd.append("--hypervisor")
    cmd.extend(["--max-cycles", str(max_cycles)])
    if sig_path is not None:
        cmd.extend(["--signature", str(sig_path), "--signature-granularity", "8"])
    return run_command(cmd, check=False)


def run_m4b_diff(
    workdir: Path | None,
    sim_bin: Path,
    skip_provision: bool = False,
) -> dict:
    # Unlink stale artifacts immediately before provisioning or running so
    # any early failure fails closed instead of leaving prior success artifacts.
    root_guess = resolve_workdir(workdir)
    early_out = root_guess / "diff_m4b"
    for stale in (
        early_out / "report.json",
        early_out / "m4b_two_stage_hlv_hfence.elf",
        early_out / "sail.sig",
        early_out / "ruscv.sig",
        early_out / "ruscv_no_h.sig",
    ):
        stale.unlink(missing_ok=True)

    pins = load_pins()
    paths = provision_all(workdir, allow_network=not skip_provision)
    root = paths["workdir"]
    out_dir = root / "diff_m4b"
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
    cfg_path = out_dir / "sail_m4b.json"
    cfg_path.write_text(json.dumps(derive_priv_m4b_sail_config(tmpl), indent=2), encoding="utf-8")

    src = SCRIPT_DIR / "priv_m4b_diff_tests" / "m4b_two_stage_hlv_hfence.S"
    elf = out_dir / "m4b_two_stage_hlv_hfence.elf"
    sail_sig = out_dir / "sail.sig"
    ruscv_sig = out_dir / "ruscv.sig"
    neg_sig = out_dir / "ruscv_no_h.sig"
    for artifact in (elf, sail_sig, ruscv_sig, neg_sig):
        artifact.unlink(missing_ok=True)

    compile_m4b_guest(gcc_bin, src, elf)
    run_sail_signature(sail_bin, cfg_path, elf, sail_sig)
    res = run_ruscv_m4b_signature(sim_bin, elf, ruscv_sig, hypervisor=True)
    pos_outcome = classify_cli_output(
        res.stdout,
        res.stderr,
        res.returncode,
        timed_out=False,
        max_cycles=DEFAULT_MAX_CYCLES,
    )
    if res.returncode != 0 or pos_outcome["classification"] != "guest-pass":
        raise RuntimeError(
            f"ruscv-sim --hypervisor M4-B failed (exit={res.returncode}, "
            f"classification={pos_outcome['classification']}): {res.stderr}"
        )

    matched, first_diff = compare_signatures(
        sail_sig, ruscv_sig, expected_words=EXPECTED_M4B_SIGNATURE_WORDS
    )
    if not matched:
        s_lines = sail_sig.read_text(encoding="utf-8").splitlines() if sail_sig.is_file() else []
        r_lines = ruscv_sig.read_text(encoding="utf-8").splitlines() if ruscv_sig.is_file() else []
        raise AssertionError(
            f"Sail vs ruscv-sim M4-B signature mismatch at line {first_diff} "
            f"(sail_exists={sail_sig.is_file()}, ruscv_exists={ruscv_sig.is_file()}): "
            f"sail={s_lines[first_diff] if first_diff < len(s_lines) else '<EOF>'} "
            f"ruscv={r_lines[first_diff] if first_diff < len(r_lines) else '<EOF>'}"
        )

    neg_res = run_ruscv_m4b_signature(sim_bin, elf, neg_sig, hypervisor=False)
    neg_check_res = neg_res
    if (
        neg_res.returncode == 1
        and neg_res.stderr.strip() == "Error: --signature requested, but no signature data was produced"
    ):
        neg_check_res = run_ruscv_m4b_signature(sim_bin, elf, None, hypervisor=False)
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
        expected_words=EXPECTED_M4B_SIGNATURE_WORDS,
    )
    if not neg_ok:
        raise AssertionError(neg_reason)

    gcc_version = run_command([str(gcc_bin), "--version"]).stdout.splitlines()[0].strip()
    words = len(sail_sig.read_text(encoding="utf-8").splitlines())
    report = {
        "suite": "priv-m4b-sail",
        "isa_profile": "rva23-scalar",
        "max_paging": "sv39",
        "pmp_entries": 16,
        "svinval": True,
        "svnapot": True,
        "pointer_masking": True,
        "ssstateen": True,
        "sscofpmf": True,
        "hypervisor": True,
        "sail_version": sail_version,
        "gcc_version": gcc_version,
        "signature_words": words,
        "exact_match": matched,
        "negative_control_diverged": True,
        "negative_control_classification": neg_outcome.get("classification"),
        "negative_control_reason": neg_reason,
        "negative_control_status": neg_exec.get("status"),
        "negative_control_error": neg_exec.get("error"),
        "negative_control_cycles": neg_exec.get("cycles"),
    }
    report_path.write_text(json.dumps(report, indent=2), encoding="utf-8")
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="M4-B (Two-stage G-stage translation, hfence/hlv/hsv) Sail 0.17.1 differential runner."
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
    report = run_m4b_diff(args.workdir, args.sim_bin, skip_provision=args.skip_provision)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
