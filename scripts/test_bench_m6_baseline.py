#!/usr/bin/env python3
"""Unit tests for M7 KVM pair validation and gate enforcement in bench_m6_baseline.py."""

from __future__ import annotations

import json
import pathlib
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import bench_m6_baseline as bench  # noqa: E402


def make_full(cycles: int, tps: float) -> dict:
    return {"cycles": cycles, "wall_s": cycles / tps, "turns_per_s": tps}


def make_diag(cycles: int, v1_turns: int, v1_tps: float) -> dict:
    v1_wall_ns = int(round((v1_turns / v1_tps) * 1e9))
    return {
        "cycles": cycles,
        "wall_s": 1.0,
        "turns_per_s": float(cycles),
        "stats": {
            "execution": {
                "v1_turns": v1_turns,
                "v1_wall_ns": v1_wall_ns,
            }
        },
    }


class TestBenchKvmPair(unittest.TestCase):
    def test_valid_pair_passes(self) -> None:
        summary, failures = bench.evaluate_kvm_pair(
            baseline_rev="deadbeef",
            trials_per_side=2,
            kvm_tol=0,
            base_kvm_trials=[make_full(1000, 100.0), make_full(1000, 100.0)],
            cand_kvm_trials=[make_full(1000, 98.0), make_full(1000, 98.0)],
            base_kvm_diag_trials=[make_diag(1000, 500, 200.0), make_diag(1000, 500, 200.0)],
            cand_kvm_diag_trials=[make_diag(1000, 500, 196.0), make_diag(1000, 500, 196.0)],
        )
        self.assertEqual(failures, [])
        self.assertTrue(summary["full_gate_passed"])
        self.assertTrue(summary["v1_gate_passed"])
        self.assertTrue(summary["all_kvm_gates_passed"])
        self.assertAlmostEqual(summary["full_run"]["candidate_vs_baseline_tps_ratio"], 0.98)
        self.assertAlmostEqual(summary["v1_diag_guest_phase"]["candidate_vs_baseline_tps_ratio"], 0.98)

    def test_diag_completed_turns_mismatch_fails(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "diagnostic trial 0 completed_turns"):
            bench.evaluate_kvm_pair(
                baseline_rev="deadbeef",
                trials_per_side=1,
                kvm_tol=0,
                base_kvm_trials=[make_full(5, 100.0)],
                cand_kvm_trials=[make_full(5, 100.0)],
                base_kvm_diag_trials=[make_diag(5, 3, 100.0)],
                cand_kvm_diag_trials=[make_diag(4, 3, 100.0)],
            )

    def test_non_positive_v1_turns_fails(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "non-positive v1_turns"):
            bench.evaluate_kvm_pair(
                baseline_rev="deadbeef",
                trials_per_side=1,
                kvm_tol=0,
                base_kvm_trials=[make_full(100, 100.0)],
                cand_kvm_trials=[make_full(100, 100.0)],
                base_kvm_diag_trials=[make_diag(100, 0, 100.0)],
                cand_kvm_diag_trials=[make_diag(100, 0, 100.0)],
            )

    def test_v1_turns_mismatch_fails(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "v1_turns mismatch"):
            bench.evaluate_kvm_pair(
                baseline_rev="deadbeef",
                trials_per_side=1,
                kvm_tol=0,
                base_kvm_trials=[make_full(100, 100.0)],
                cand_kvm_trials=[make_full(100, 100.0)],
                base_kvm_diag_trials=[make_diag(100, 60, 100.0)],
                cand_kvm_diag_trials=[make_diag(100, 55, 100.0)],
            )

    def test_half_throughput_ratio_fails_gates(self) -> None:
        summary, failures = bench.evaluate_kvm_pair(
            baseline_rev="deadbeef",
            trials_per_side=1,
            kvm_tol=0,
            base_kvm_trials=[make_full(1000, 100.0)],
            cand_kvm_trials=[make_full(1000, 50.0)],
            base_kvm_diag_trials=[make_diag(1000, 500, 200.0)],
            cand_kvm_diag_trials=[make_diag(1000, 500, 100.0)],
        )
        self.assertFalse(summary["full_gate_passed"])
        self.assertFalse(summary["v1_gate_passed"])
        self.assertFalse(summary["all_kvm_gates_passed"])
        self.assertEqual(len(failures), 2)

    def _run_main_with_mocks(
        self,
        tmp_dir: pathlib.Path,
        cand_full_tps: float,
        cand_v1_tps: float,
        cand_diag_cycles: int,
        extra_args: list[str],
    ) -> tuple[int | None, Exception | None, dict]:
        base_bin = tmp_dir / "base"
        cand_bin = tmp_dir / "cand"
        base_bin.write_text("#!/bin/sh\nexit 0\n")
        cand_bin.write_text("#!/bin/sh\nexit 0\n")
        out_json = tmp_dir / "out.json"
        fake_wl = {
            "rva23u64_native": {"args": []},
            "rva23s64_native": {"args": []},
            "rva23s64_kvm": {"args": []},
            "rva23s64_tlm_dmi": {"args": []},
        }
        fake_pins = {"generated_artifacts": {}}

        def fake_run_once(bpath: pathlib.Path, wl: dict, log_path: pathlib.Path, stats_path: pathlib.Path | None = None) -> dict:
            is_cand = bpath == cand_bin
            name = log_path.name
            if "kvmdiag" in name:
                return make_diag(
                    cand_diag_cycles if is_cand else 1000,
                    500,
                    cand_v1_tps if is_cand else 200.0,
                )
            if "kvmpair" in name:
                return make_full(1000, cand_full_tps if is_cand else 100.0)
            if stats_path is not None:
                return {
                    "cycles": 1000,
                    "wall_s": 1.0,
                    "turns_per_s": 1000.0,
                    "stats": {
                        "total_retired_instructions": 1000,
                        "v1_coincident_hpm_cy_ir": 0,
                        "v1_coincident_hpm_event_fence": 0,
                        "v1_coincident_pending_interrupt": 0,
                        "execution": {
                            "v1_turns": 0,
                            "v1_wall_ns": 0,
                            "v0_turns": 1000,
                            "v0_wall_ns": 1_000_000_000,
                            "fast_retired_instructions_v1": 0,
                            "single_step_retired_instructions_v1": 0,
                            "single_step_turns_v0": 0,
                            "single_step_turns_v1": 0,
                            "fast_retired_instructions_v0": 1000,
                            "single_step_retired_instructions_v0": 0,
                        },
                    },
                }
            return make_full(1000, 1000.0)

        argv = [
            "bench_m6_baseline.py",
            "--baseline-bin", str(base_bin),
            "--candidate-bin", str(cand_bin),
            "--trials", "1",
            "--overhead-trials", "1",
            "--skip-tlm",
            "--pair-kvm",
            "--output-json", str(out_json),
            *extra_args,
        ]
        rc: int | None = None
        err: Exception | None = None
        with (
            mock.patch.object(sys, "argv", argv),
            mock.patch.object(bench, "prepare_workloads", return_value=(fake_wl, fake_pins)),
            mock.patch.object(bench, "cycle_tolerance_for", return_value=0),
            mock.patch.object(bench, "run_once", side_effect=fake_run_once),
            mock.patch.object(bench, "summarize_workload", return_value={"completed_turns": {"median": 1000.0}}),
            mock.patch.object(bench, "host_info", return_value={"mock": True}),
        ):
            try:
                rc = bench.main()
            except Exception as exc:  # noqa: BLE001
                err = exc
        data = json.loads(out_json.read_text()) if out_json.exists() else {}
        return rc, err, data

    def test_main_rejects_half_ratio_even_with_allow_overhead_fail(self) -> None:
        tmp_root = pathlib.Path(__file__).resolve().parent.parent / "target" / "tmp"
        tmp_root.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=tmp_root) as d:
            rc, err, data = self._run_main_with_mocks(
                pathlib.Path(d), 50.0, 100.0, 1000, ["--allow-overhead-fail"]
            )
            self.assertIsNone(rc)
            self.assertIsNotNone(err)
            self.assertIn("kvm gate failed", str(err))
            self.assertTrue(data["default_build_overhead"]["all_gates_passed"])
            self.assertFalse(data["kvm_paired_comparison"]["all_kvm_gates_passed"])

    def test_main_rejects_diag_cycle_mismatch(self) -> None:
        tmp_root = pathlib.Path(__file__).resolve().parent.parent / "target" / "tmp"
        tmp_root.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=tmp_root) as d:
            rc, err, _ = self._run_main_with_mocks(
                pathlib.Path(d), 99.0, 198.0, 999, []
            )
            self.assertIsNone(rc)
            self.assertIsNotNone(err)
            self.assertIn("completed_turns", str(err))

    def test_main_passes_valid_pair(self) -> None:
        tmp_root = pathlib.Path(__file__).resolve().parent.parent / "target" / "tmp"
        tmp_root.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=tmp_root) as d:
            rc, err, data = self._run_main_with_mocks(
                pathlib.Path(d), 98.0, 196.0, 1000, []
            )
            self.assertIsNone(err)
            self.assertEqual(rc, 0)
            self.assertTrue(data["kvm_paired_comparison"]["all_kvm_gates_passed"])


if __name__ == "__main__":
    unittest.main()
