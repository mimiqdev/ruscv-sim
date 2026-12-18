#!/usr/bin/env python3
"""Declarative ACT4 0c9b3c9 + Sail 0.17.1 compliance runner for ruscv-sim."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from accounting import (  # noqa: E402
    collect_generated_elfs,
    create_corrupt_elf,
    evaluate_report,
    parse_test_list_md,
    run_sim_elf,
)
from config_gen import generate_selection_configs, load_selections  # noqa: E402
from provision import REPO_ROOT, load_pins, provision_all  # noqa: E402


def build_act_command(
    upstream_dir: Path,
    test_config_path: Path,
    work_root: Path,
    selection: dict,
    *,
    jobs: int,
    verbose: bool,
) -> list[str]:
    cmd = [
        "uv",
        "run",
        "--directory",
        str(upstream_dir),
        "--frozen",
        "--package",
        "act",
        "act",
        str(test_config_path),
        "--workdir",
        str(work_root),
        "--extensions",
        ",".join(selection["act_extensions"]),
    ]
    if selection["exclude"]:
        cmd.extend(["--exclude", ",".join(selection["exclude"])])
    if jobs > 0:
        cmd.extend(["--jobs", str(jobs)])
    if verbose:
        cmd.append("--verbose")
    return cmd


def run_selection(
    selection_name: str,
    *,
    workdir: str | Path | None = None,
    sim_bin: Path | None = None,
    jobs: int = 0,
    allow_network: bool = True,
    verbose: bool = False,
) -> tuple[dict, Path]:
    start_t = time.monotonic()
    pins = load_pins()
    selections = load_selections()
    if selection_name not in selections:
        raise ValueError(f"Unknown selection {selection_name!r}; available: {', '.join(sorted(selections))}")
    selection = selections[selection_name]

    sim_path = (sim_bin or (REPO_ROOT / "target" / "release" / "ruscv-sim")).resolve()
    if not sim_path.is_file():
        raise FileNotFoundError(f"Missing simulator binary: {sim_path} (build with `cargo build --release`)")

    paths = provision_all(workdir, allow_network=allow_network)
    root = paths["workdir"]
    upstream_dir = paths["upstream"]
    sail_bin = paths["sail_bin"]
    gcc_bin = paths["gcc_bin"]

    config_dir = root / "config" / selection_name
    work_root = root / "work"
    sel_work_dir = work_root / selection_name
    evidence_dir = root / "evidence" / selection_name

    for stale in (config_dir, sel_work_dir, evidence_dir):
        if stale.exists():
            shutil.rmtree(stale)
    evidence_dir.mkdir(parents=True, exist_ok=True)

    test_config_path = generate_selection_configs(
        selection,
        config_dir,
        upstream_dir,
        compiler_exe=gcc_bin / "riscv64-unknown-elf-gcc",
        objdump_exe=gcc_bin / "riscv64-unknown-elf-objdump",
        ref_model_exe=sail_bin / "sail_riscv_sim",
    )

    env = os.environ.copy()
    env["UV_CACHE_DIR"] = str(paths["uv_cache"])
    env["UV_PYTHON_INSTALL_DIR"] = str(paths["uv_python"])
    env["PATH"] = f"{sail_bin}:{gcc_bin}:{env.get('PATH', '')}"

    act_cmd = build_act_command(upstream_dir, test_config_path, work_root, selection, jobs=jobs, verbose=verbose)
    act_proc = subprocess.run(
        act_cmd,
        cwd=str(REPO_ROOT),
        env=env,
        capture_output=True,
        text=True,
    )
    (evidence_dir / "act.log").write_text(act_proc.stdout + act_proc.stderr, encoding="utf-8")

    extra_errors: list[str] = []
    discovered = 0
    test_list_path = sel_work_dir / "test_list.md"
    if test_list_path.is_file():
        try:
            suites = parse_test_list_md(test_list_path)
            discovered = sum(suites.values())
        except (OSError, ValueError) as exc:
            extra_errors.append(f"failed to parse {test_list_path}: {exc}")
    else:
        extra_errors.append(f"missing {test_list_path}")

    elfs_dir = sel_work_dir / "elfs"
    elf_paths: list[Path] = []
    try:
        elf_paths = collect_generated_elfs(elfs_dir)
    except ValueError as exc:
        extra_errors.append(str(exc))

    results: list[dict] = []
    rel_elfs = [str(p.relative_to(elfs_dir)) for p in elf_paths]
    svinval = selection.get("svinval")
    svnapot = selection.get("svnapot")
    svade = selection.get("svade")
    svadu = selection.get("svadu")
    hypervisor = selection.get("hypervisor")
    for elf_path, rel_elf in zip(elf_paths, rel_elfs):
        outcome = run_sim_elf(
            sim_path,
            elf_path,
            isa_profile=selection["isa_profile"],
            max_paging=selection.get("max_paging"),
            pmp_entries=selection.get("pmp_entries"),
            svinval=svinval,
            svnapot=svnapot,
            svade=svade,
            svadu=svadu,
            hypervisor=hypervisor,
            max_cycles=selection["max_cycles"],
            timeout_s=selection["host_timeout_s"],
            diag_prefix=evidence_dir / "cli" / rel_elf,
        )
        results.append({"elf": rel_elf, **outcome})

    corrupt_control: dict | None = None
    if elf_paths:
        try:
            mutation = create_corrupt_elf(
                elf_paths[0],
                evidence_dir / "corrupt_control.elf",
                gcc_bin / "riscv64-unknown-elf-nm",
            )
            corrupt_outcome = run_sim_elf(
                sim_path,
                evidence_dir / "corrupt_control.elf",
                isa_profile=selection["isa_profile"],
                max_paging=selection.get("max_paging"),
                pmp_entries=selection.get("pmp_entries"),
                svinval=svinval,
                svnapot=svnapot,
                svade=svade,
                svadu=svadu,
                hypervisor=hypervisor,
                max_cycles=selection["max_cycles"],
                timeout_s=selection["host_timeout_s"],
                diag_prefix=evidence_dir / "corrupt_control",
            )
            corrupt_control = {"mutation": mutation, **corrupt_outcome}
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            extra_errors.append(f"corrupt-ELF control setup failed: {exc}")

    elapsed_s = time.monotonic() - start_t
    report = evaluate_report(
        selection=selection,
        act4_commit=pins["act4"]["commit"],
        sail_version=pins["sail"]["version"],
        act_returncode=act_proc.returncode,
        discovered=discovered,
        generated_elfs=rel_elfs,
        results=results,
        corrupt_control=corrupt_control,
        elapsed_s=elapsed_s,
        extra_errors=extra_errors,
    )
    report_path = evidence_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report, report_path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selection", help="Selection name from scripts/act4/selections.json")
    parser.add_argument("--list", action="store_true", help="List available selections and exit")
    parser.add_argument("--workdir", help="Override ACT4 cache/work directory (default: $ACT4_WORKDIR or target/act4)")
    parser.add_argument("--sim-bin", type=Path, help="Path to ruscv-sim binary (default: target/release/ruscv-sim)")
    parser.add_argument("--jobs", type=int, default=0, help="Parallel ACT4 build jobs (0 = auto)")
    parser.add_argument("--skip-provision", action="store_true", help="Require cached upstream/tools offline")
    parser.add_argument("--verbose", action="store_true", help="Enable verbose ACT4 build logging")
    args = parser.parse_args(argv)

    selections = load_selections()
    if args.list:
        for name, entry in selections.items():
            print(f"{name:18s} {entry['isa_profile']:12s} {entry['description']}")
        return 0
    if not args.selection:
        parser.error("--selection is required unless --list is set")

    report, report_path = run_selection(
        args.selection,
        workdir=args.workdir,
        sim_bin=args.sim_bin,
        jobs=args.jobs,
        allow_network=not args.skip_provision,
        verbose=args.verbose,
    )
    summary = {k: v for k, v in report.items() if k != "results"}
    summary["report_path"] = str(report_path)
    print(json.dumps(summary, indent=2))
    return 0 if report["success"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
