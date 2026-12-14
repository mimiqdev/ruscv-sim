"""Offline unit tests for scripts/act4/run_priv_m3b_sail_diff.py."""
from __future__ import annotations

from pathlib import Path
import sys
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from run_priv_m3b_sail_diff import (  # noqa: E402
    derive_priv_m3b_sail_config,
    discover_guests,
    evaluate_m3b_report,
)
from test_rvv_sail_diff import SAMPLE_SAIL_TEMPLATE  # noqa: E402


class PrivM3bSailDiffTests(unittest.TestCase):
    def test_derive_priv_m3b_sail_config_enables_stateen_sscofpmf_and_interrupts(self) -> None:
        cfg = derive_priv_m3b_sail_config(SAMPLE_SAIL_TEMPLATE)
        exts = cfg["extensions"]
        self.assertTrue(exts["S"]["interrupts"]["software"]["supported"])
        self.assertTrue(exts["S"]["interrupts"]["external"]["supported"])
        self.assertTrue(exts["S"]["interrupts"]["timer"]["supported"])
        self.assertTrue(exts["Sstc"]["supported"])
        self.assertTrue(exts["Sscofpmf"]["supported"])
        self.assertTrue(exts["Zihpm"]["supported"])
        self.assertTrue(exts["Zicntr"]["supported"])
        self.assertTrue(exts["Stateen"]["Smstateen"]["supported"])
        self.assertTrue(exts["Stateen"]["Ssstateen"]["supported"])
        self.assertEqual(exts["Stateen"]["mstateen0"]["SE0"], "CSRBit_Writable")
        self.assertEqual(exts["Stateen"]["mstateen0"]["ENVCFG"], "CSRBit_Writable")
        self.assertEqual(exts["Stateen"]["mstateen1"]["SE1"], "CSRBit_ReadOnlyZero")
        self.assertEqual(cfg["memory"]["pmp"]["count"], 16)
        self.assertEqual(cfg["base"]["mideleg"]["delegatable_bits"]["value"], "0x0000_0000_0000_2222")

    def test_discover_guests_finds_m3b_guest(self) -> None:
        names = [p.name for p in discover_guests()]
        self.assertEqual(names, ["m3b_stateen_sscofpmf.S"])

    def test_evaluate_m3b_report_fail_closed(self) -> None:
        ok_rep = evaluate_m3b_report(
            sail_version="0.17.1",
            gcc_version="2025.07.16",
            guests=["m3b_stateen_sscofpmf.S"],
            results=[{"guest": "m3b_stateen_sscofpmf.S", "passed": True, "error": None}],
            negative_control={"control_ok": True},
            elapsed_s=0.4,
        )
        self.assertTrue(ok_rep["success"])

        bad_ctrl = evaluate_m3b_report(
            sail_version="0.17.1",
            gcc_version="2025.07.16",
            guests=["m3b_stateen_sscofpmf.S"],
            results=[{"guest": "m3b_stateen_sscofpmf.S", "passed": True, "error": None}],
            negative_control={"control_ok": False},
            elapsed_s=0.4,
        )
        self.assertFalse(bad_ctrl["success"])


if __name__ == "__main__":
    unittest.main()
