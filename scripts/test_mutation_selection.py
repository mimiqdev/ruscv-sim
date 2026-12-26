#!/usr/bin/env python3
"""Tests for the mutation runner's change selection and sharding."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import verify_stage6_mutations as runner

CASES = json.loads((runner.CASES / "cases.json").read_text())


class Workspace(unittest.TestCase):
    def test_local_shards_have_separate_disposable_builds(self):
        with tempfile.TemporaryDirectory() as checkout, patch.dict(os.environ, clear=True), \
                patch.object(runner, "ROOT", Path(checkout)):
            with runner.mutation_workspace() as (work, first), \
                    runner.mutation_workspace() as (_, second):
                self.assertFalse(work.is_relative_to(checkout))
                self.assertEqual(first.parent, Path(checkout) / "target")
                self.assertNotEqual(first, second)
            self.assertFalse(first.exists())
            self.assertFalse(second.exists())

    def test_existing_target_file_is_left_intact(self):
        with tempfile.TemporaryDirectory() as checkout, patch.dict(os.environ, clear=True), \
                patch.object(runner, "ROOT", Path(checkout)):
            target = Path(checkout) / "target"
            target.write_text("existing file")
            with runner.mutation_workspace() as (work, cargo):
                self.assertEqual(cargo.parent, work)
            self.assertEqual(target.read_text(), "existing file")

    def test_read_only_checkout_uses_system_scratch(self):
        with patch.dict(os.environ, clear=True), patch.object(Path, "mkdir", side_effect=PermissionError), \
                runner.mutation_workspace() as (work, cargo):
            self.assertEqual(cargo.parent, work)

    def test_explicit_scratch_directory_takes_precedence(self):
        with tempfile.TemporaryDirectory() as scratch, patch.dict(os.environ, TMPDIR=scratch), \
                patch.object(tempfile, "tempdir", None), runner.mutation_workspace() as (work, cargo):
            self.assertEqual(work.parent, Path(scratch))
            self.assertEqual(cargo.parent, work)


class Seed(unittest.TestCase):
    def test_a_seed_never_supplies_this_crates_own_output(self):
        # The old build is newer than the source, as a cached one can be.
        with tempfile.TemporaryDirectory() as scratch:
            source, seed, target = (Path(scratch) / name for name in ("source", "seed", "target"))
            (source / "src").mkdir(parents=True)
            (source / "Cargo.toml").write_text(
                '[package]\nname = "ruscv-sim"\nversion = "0.1.0"\nedition = "2021"\n')
            main = source / "src/main.rs"
            environment = dict(os.environ, CARGO_TARGET_DIR=str(seed), RUSTC_WRAPPER="")

            def output():
                return subprocess.check_output(["cargo", "run", "--quiet", "--offline"],
                                               cwd=source, env=environment, text=True)

            main.write_text('fn main() { println!("old"); }')
            os.utime(main, (1, 1))
            self.assertEqual(output(), "old\n")
            main.write_text('fn main() { println!("new"); }')
            os.utime(main, (1, 1))
            environment["CARGO_TARGET_DIR"] = str(target)
            runner.seed_target(seed, source, environment)
            self.assertTrue(target.is_dir())
            self.assertEqual(output(), "new\n")


class Selection(unittest.TestCase):
    def select(self, *changed):
        return runner.affected(CASES, set(changed), CASES)

    def test_markdown_selects_nothing(self):
        self.assertEqual(self.select("README.md", "docs/dev-plan.md"), [])

    def test_untraceable_inputs_select_everything(self):
        for path in ("Cargo.toml", "Cargo.lock", ".github/workflows/ci.yml",
                     "scripts/verify_stage6_mutations.py", "tests/common/public_elf.rs",
                     "tools/zca/zca-reference-v1.tsv", "tools/a10/public-v1.json",
                     "tests/bare-metal-riscv-test/linker-s4.ld"):
            self.assertEqual(self.select(path), CASES, path)

    def test_source_patch_and_test_file_select_their_control(self):
        for unit in CASES:
            paths = [unit["source"], "scripts/debug/stage6-mutations/" + unit["patch"]]
            for path in paths:
                self.assertIn(unit, self.select(path), (unit["unit"], path))

    def test_every_lib_test_maps_to_a_file_that_defines_it(self):
        for unit in CASES:
            for case in unit["tests"]:
                name = case["test"].split("::")[-1]
                found = any(
                    (runner.ROOT / path).is_file()
                    and f"fn {name}" in (runner.ROOT / path).read_text()
                    for path in runner.test_files(case))
                self.assertTrue(found, case["test"])

    def test_new_registration_is_selected(self):
        self.assertEqual(runner.affected(CASES, set(), CASES[1:]), CASES[:1])

    def test_shards_cover_every_control_once(self):
        total = runner.shard_count(len(CASES))
        parts = [unit for index in range(total) for unit in CASES[index::total]]
        self.assertEqual(len(parts), len(CASES))
        self.assertEqual(runner.shard_count(0), 0)

    def test_workers_run_every_control_once_and_never_share_a_source(self):
        ran, busy, lock = [], set(), threading.Lock()

        def run(worker, unit):
            with lock:
                self.assertNotIn(worker, busy)
                busy.add(worker)
            time.sleep(0.001)
            with lock:
                ran.append(unit)
                busy.remove(worker)

        for jobs in (1, 2, 3):
            ran.clear()
            runner.run_all(list(range(20)), jobs, run)
            self.assertEqual(sorted(ran), list(range(20)))

    def test_a_failing_control_fails_the_run_and_stops_the_rest(self):
        for jobs in (1, 2):
            ran = []

            def run(worker, unit):
                ran.append(unit)
                if unit == 0:
                    raise RuntimeError("control 0")
                time.sleep(0.05)

            with self.assertRaisesRegex(RuntimeError, "control 0"):
                runner.run_all(list(range(20)), jobs, run)
            self.assertLessEqual(len(ran), jobs)


if __name__ == "__main__":
    unittest.main()
