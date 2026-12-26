#!/usr/bin/env python3
"""Run debug mutation controls against a committed source tree.

Writable checkouts keep Cargo output under target unless TMPDIR, TEMP or
TMP selects a scratch location. Set CARGO_PROFILE_TEST_DEBUG=0 to omit debug
information from disposable builds, as CI does.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import queue
import re
import shutil
import subprocess
import tarfile
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
CASES = ROOT / "scripts/debug/stage6-mutations"


def test(source: Path, case: dict, environment: dict, mutated: bool) -> None:
    command = ["cargo", "test", "--offline", "--all-features", *case["target"],
               case["test"], "--", "--exact", "--nocapture"]
    result = subprocess.run(command, cwd=source, env=environment, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
    output = result.stdout
    expected = "FAILED. 0 passed; 1 failed" if mutated else "ok. 1 passed; 0 failed"
    valid = result.returncode == (101 if mutated else 0)
    valid = valid and "running 1 test" in output and f"test result: {expected}" in output
    if mutated:
        valid = valid and f"test {case['test']} ... FAILED" in output
        valid = valid and all(re.search(pattern, output) for pattern in case["failure"])
    if not valid:
        raise RuntimeError(f"Unexpected result for {case['test']}:\n{output[-6000:]}")
    if mutated:
        start = output.find("thread '")
        end = output.find("\nfailures:", start)
        print(f"Expected failure for {case['test']}:\n{output[start:end].strip()}", flush=True)


def run_unit(source: Path, unit: dict, environment: dict) -> None:
    patch = CASES / unit["patch"]
    original = (source / unit["source"]).read_bytes()
    for case in unit["tests"]:
        test(source, case, environment, False)
    apply = ["patch", "--batch", "--fuzz=0", "-p1", "--input", str(patch)]
    subprocess.run([*apply, "--dry-run"], cwd=source, check=True)
    try:
        subprocess.run(apply, cwd=source, check=True)
        for case in unit["tests"]:
            test(source, case, environment, True)
    finally:
        (source / unit["source"]).write_bytes(original)
    for case in unit["tests"]:
        test(source, case, environment, False)
    print(f"{unit['unit']}: original passes, intended defect fails, restored source passes", flush=True)


# Changes that can be traced to particular controls, or to none.  Anything else
# (manifests, this runner, the workflow, shared test helpers, test data, guest
# sources, tools) may feed any control, so it selects all of them.
TRACEABLE = re.compile(r"src/.*\.rs|tests/[^/]+\.rs|.*\.md|integration/.*"
                       r"|scripts/debug/stage6-mutations/(cases\.json|[^/]+\.patch)")
UNITS_PER_SHARD = 12
MAX_SHARDS = 10


def test_files(case: dict) -> set:
    """Files that may hold one control's test."""
    if case["target"][0] == "--test":
        return {f"tests/{case['target'][1]}.rs"}
    if case["target"][0] == "--bin":
        return {"src/main.rs"}
    modules = case["test"].split("::")[:-1]
    files = {"src/lib.rs"}
    for end in range(1, len(modules) + 1):
        path = "/".join(modules[:end])
        files |= {f"src/{path}.rs", f"src/{path}/mod.rs",
                  f"src/{'_'.join(modules[:end])}.rs"}
        if end > 1:
            # For example machine::inbound::tests in src/machine/inbound_tests.rs.
            parent = "".join(f"{part}/" for part in modules[:end - 2])
            files.add(f"src/{parent}{modules[end - 2]}_{modules[end - 1]}.rs")
    return files


def affected(cases: list, changed: set, previous: list) -> list:
    """Controls whose source, patch, test file or registration changed.

    This is a heuristic: a change elsewhere can still stop a control from
    failing.  Pushes to main run every control and catch that after the merge.
    """
    if any(not TRACEABLE.fullmatch(path) for path in changed):
        return cases
    support = any("test_support" in path for path in changed)
    prefix = "scripts/debug/stage6-mutations/"
    return [
        unit for unit in cases
        if unit not in previous
        or unit["source"] in changed
        or prefix + unit["patch"] in changed
        or any(test_files(case) & changed for case in unit["tests"])
        or (support and any(case["target"][0] == "--lib" for case in unit["tests"]))
    ]


def changed_since(cases: list, base: str, commit: str) -> list:
    git = ["git", "-C", str(ROOT)]
    changed = set(subprocess.check_output(
        [*git, "diff", "--name-only", "--no-renames", f"{base}...{commit}"],
        text=True).splitlines())
    previous = json.loads(subprocess.check_output(
        [*git, "show", f"{base}:scripts/debug/stage6-mutations/cases.json"], text=True))
    return affected(cases, changed, previous)


def shard_count(units: int) -> int:
    return min(MAX_SHARDS, -(-units // UNITS_PER_SHARD))


def seed_target(seed: Path, source: Path, environment: dict) -> None:
    """Start one worker's Cargo directory from the dependencies built in `seed`.

    The archived sources carry the commit's timestamps, so Cargo would accept
    this crate's own output from an older build as fresh and a control would
    test the wrong code.  Only dependencies may survive the copy.
    """
    if not seed.is_dir():
        return
    target = environment["CARGO_TARGET_DIR"]
    shutil.copytree(seed, target, symlinks=True, dirs_exist_ok=True)
    subprocess.run(["cargo", "clean", "--quiet", "--offline", "--package", "ruscv-sim"],
                   cwd=source, env=environment, check=True)


def run_all(cases: list, jobs: int, run) -> None:
    """Call run(worker, unit) once for every control, on up to `jobs` workers.

    A worker takes the next control when it finishes one.  After a failure no
    worker starts another control, and the first failure is raised.
    """
    pending: queue.SimpleQueue = queue.SimpleQueue()
    for unit in cases:
        pending.put(unit)
    failed = threading.Event()

    def work(worker: int) -> None:
        while not failed.is_set():
            try:
                unit = pending.get_nowait()
            except queue.Empty:
                return
            try:
                run(worker, unit)
            except BaseException:
                failed.set()
                raise

    with ThreadPoolExecutor(jobs) as pool:
        for future in [pool.submit(work, worker) for worker in range(jobs)]:
            future.result()


@contextmanager
def mutation_workspace():
    # Keep the archive outside the checkout so Cargo does not inherit its config.
    with tempfile.TemporaryDirectory(prefix="ruscv-debug-mutations-") as temporary:
        work = Path(temporary)
        target = ROOT / "target"
        if any(os.environ.get(key) for key in ("TMPDIR", "TEMP", "TMP")):
            yield work, work / "cargo"
            return
        # Only the large, disposable Cargo output needs disk-backed scratch.
        try:
            target.mkdir(exist_ok=True)
            build = tempfile.TemporaryDirectory(prefix="mutations-", dir=target)
        except OSError:
            # Read-only checkouts and existing non-directory targets still work.
            yield work, work / "cargo"
            return
        with build as cargo:
            yield work, Path(cargo)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--unit", action="append")
    parser.add_argument("--source-ref", default="HEAD")
    parser.add_argument("--changed-since", metavar="BASE",
                        help="run only the controls affected since BASE")
    parser.add_argument("--shard", metavar="I/N", help="run part I of N, counting from 1")
    parser.add_argument("--plan", action="store_true",
                        help="print the shard numbers needed as JSON and exit")
    parser.add_argument("--jobs", type=int, default=1, metavar="N",
                        help="run N controls at once, each worker with its own source and build")
    parser.add_argument("--seed-target", metavar="DIR", type=Path,
                        help="copy already built dependencies from this Cargo target directory")
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs needs N >= 1")
    cases = json.loads((CASES / "cases.json").read_text())
    units = {case["unit"] for case in cases}
    unknown = sorted(set(args.unit or ()) - units)
    if unknown:
        parser.error(f"unknown unit(s): {', '.join(unknown)}; choose from {', '.join(sorted(units))}")
    commit = subprocess.check_output(
        ["git", "-C", str(ROOT), "rev-parse", "--verify", "--end-of-options",
         f"{args.source_ref}^{{commit}}"], text=True).strip()
    if args.unit:
        cases = [unit for unit in cases if unit["unit"] in args.unit]
    if args.changed_since:
        cases = changed_since(cases, args.changed_since, commit)
    if args.plan:
        print(json.dumps(list(range(1, shard_count(len(cases)) + 1))))
        return
    if args.shard:
        index, total = (int(part) for part in args.shard.split("/"))
        if not 1 <= index <= total:
            parser.error("--shard needs 1 <= I <= N")
        cases = cases[index - 1::total]
    print(f"Mutation source: {commit} ({len(cases)} controls)", flush=True)
    if not cases:
        return
    with mutation_workspace() as (work, cargo):
        archive = work / "source.tar"
        with archive.open("wb") as stream:
            subprocess.run(["git", "-C", str(ROOT), "archive", commit], stdout=stream, check=True)
        workers = []
        for worker in range(min(args.jobs, len(cases))):
            # A control edits its source tree, so workers share nothing.
            source = work / f"source-{worker}"
            source.mkdir()
            with tarfile.open(archive) as stream:
                stream.extractall(source, filter="data")
            environment = dict(os.environ, CARGO_TARGET_DIR=str(cargo / str(worker)),
                               CARGO_TERM_COLOR="never")
            for key in ["RUSCV_S6_DMSTATUS_VERSION", "RUSCV_S6_DATACOUNT"]:
                environment.pop(key, None)
            if args.seed_target:
                seed_target(args.seed_target, source, environment)
            workers.append((source, environment))

        def run(worker: int, unit: dict) -> None:
            source, environment = workers[worker]
            run_unit(source, unit, environment)

        run_all(cases, len(workers), run)


if __name__ == "__main__":
    main()
