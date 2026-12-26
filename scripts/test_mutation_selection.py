#!/usr/bin/env python3
"""Tests for the mutation runner's change selection and sharding."""

import json
import os
from pathlib import Path
import tempfile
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


if __name__ == "__main__":
    unittest.main()
