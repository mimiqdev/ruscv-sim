"""Offline unit tests for scripts/act4/run_rvv_sail_diff.py."""
from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from run_rvv_sail_diff import (  # noqa: E402
    compare_signatures,
    derive_rvv_sail_config,
    discover_guests,
    evaluate_rvv_report,
    run_negative_control,
    vlen_to_exp,
)

SAMPLE_SAIL_TEMPLATE = """{
  "base": {
    "xlen": 64,
    "E": false,
    "misa": {"implemented": true},
    "medeleg": {"delegatable_bits": {"len": 64, "value": "0x0000_0000_00fc_b7FF"}},
    "xtval_nonzero": {"software_breakpoint": true},
    "mstatus": {"fs_legal_states": "ExtContext_FourState", "vs_legal_states": "ExtContext_FourState"}
  },
  "memory": {
    "asidlen": 16,
    "pmp": {"count": 16, "usable_count": 16},
    "misaligned": {"exceptions": {"load_store": {"None": null}, "amo": {"None": null}, "lrsc": {"Some": "AccessFault"}}}
  },
  "extensions": {
    "M": {"supported": true, "mutable_misa": true},
    "F": {"supported": true, "mutable_misa": true},
    "V": {"support_level": "Full", "mutable_misa": true},
    "S": {"supported": true, "mutable_misa": true, "interrupts": {"software": {"supported": true}, "external": {"supported": true}, "timer": {"supported": true}}},
    "Zicsr": {"supported": true},
    "Zifencei": {"supported": true},
    "Zvbb": {"supported": false},
    "Zvfhmin": {"supported": false},
    "Svbare": {"supported": true, "sfence_vma_illegal_if_svbare_only": true}
  }
}"""


class RvvSailDiffConfigTests(unittest.TestCase):
    def test_vlen_to_exp_and_invalid_values(self) -> None:
        self.assertEqual(vlen_to_exp(128), 7)
        self.assertEqual(vlen_to_exp(256), 8)
        self.assertEqual(vlen_to_exp(65536), 16)
        for bad in (0, 64, 192, 131072, True, "128"):
            with self.assertRaises(ValueError):
                vlen_to_exp(bad)  # type: ignore[arg-type]

    def test_derive_rvv_sail_config_sets_vlen_and_rva23_extensions(self) -> None:
        cfg128 = derive_rvv_sail_config(SAMPLE_SAIL_TEMPLATE, 128)
        cfg256 = derive_rvv_sail_config(SAMPLE_SAIL_TEMPLATE, 256)

        self.assertEqual(cfg128["extensions"]["V"]["support_level"], "Full")
        self.assertEqual(cfg128["extensions"]["V"]["vlen_exp"], 7)
        self.assertEqual(cfg256["extensions"]["V"]["vlen_exp"], 8)
        self.assertEqual(cfg128["extensions"]["V"]["elen_exp"], 6)
        self.assertEqual(cfg128["base"]["mstatus"]["vs_legal_states"], "ExtContext_FourState")
        self.assertEqual(cfg128["base"]["mstatus"]["fs_legal_states"], "ExtContext_FourState")
        self.assertFalse(cfg128["extensions"]["V"]["vstart"]["zero_required"]["arith"])
        self.assertFalse(cfg128["extensions"]["V"]["vstart"]["zero_required"]["scalar_move"])
        self.assertEqual(cfg128["memory"]["misaligned"]["exceptions"]["vector"], {"None": None})
        self.assertTrue(cfg128["extensions"]["Sv39"]["supported"])
        self.assertTrue(cfg128["extensions"]["Sv48"]["supported"])
        self.assertTrue(cfg128["extensions"]["Sv57"]["supported"])
        self.assertTrue(cfg128["extensions"]["Smnpm"]["supported"])
        self.assertTrue(cfg128["extensions"]["Ssnpm"]["supported"])
        self.assertTrue(cfg128["extensions"]["Zvbb"]["supported"])
        self.assertTrue(cfg128["extensions"]["Zvfhmin"]["supported"])

    def test_discover_guests_finds_all_six_layers(self) -> None:
        names = [p.name for p in discover_guests()]
        self.assertEqual(
            names,
            [
                "rvv_v1_config_csr.S",
                "rvv_v2_mem.S",
                "rvv_v3_int_fixed_mask_perm.S",
                "rvv_v4_fp.S",
                "rvv_v5_zvbb_zvfhmin.S",
                "rvv_v6_rva23u64_supm.S",
            ],
        )


class SignatureComparisonTests(unittest.TestCase):
    def test_exact_match_and_negative_control(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sail_sig = root / "sail.sig"
            dut_sig = root / "dut.sig"
            ctrl_sig = root / "ctrl.sig"
            payload = "1122334455667788\ndeadbeefcafebabe\n"
            sail_sig.write_text(payload, encoding="ascii")
            dut_sig.write_text(payload, encoding="ascii")

            res = compare_signatures(sail_sig, dut_sig, begin_va=0x80004000, granularity=8)
            self.assertTrue(res["matched"])
            self.assertEqual(res["words"], 2)
            self.assertEqual(res["signature_bytes"], 16)
            self.assertEqual(res["ascii_bytes"], len(payload))

            ctrl = run_negative_control(sail_sig, ctrl_sig, dut_sig, begin_va=0x80004000, granularity=8)
            self.assertTrue(ctrl["control_ok"])
            self.assertFalse(ctrl["matched"])
            self.assertEqual(ctrl["mutation"]["word_index"], 1)
            self.assertIn("word 1", ctrl["reason"])
            self.assertEqual(sail_sig.read_text(encoding="ascii"), payload)

    def test_mismatch_reports_exact_word_offset_va_and_values(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sail_sig = root / "sail.sig"
            dut_sig = root / "dut.sig"
            sail_sig.write_text("0000000000000001\n0000000000000002\n", encoding="ascii")
            dut_sig.write_text("0000000000000001\n0000000000000003\n", encoding="ascii")

            res = compare_signatures(sail_sig, dut_sig, begin_va=0x80004000, granularity=8)
            self.assertFalse(res["matched"])
            self.assertEqual(res["mismatch"]["word_index"], 1)
            self.assertEqual(res["mismatch"]["byte_offset"], 8)
            self.assertEqual(res["mismatch"]["va"], "0x80004008")
            self.assertEqual(res["mismatch"]["sail_value"], "0000000000000002")
            self.assertEqual(res["mismatch"]["dut_value"], "0000000000000003")

    def test_rejects_empty_and_truncated_signatures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sail_sig = root / "sail.sig"
            dut_sig = root / "dut.sig"
            sail_sig.write_text("0000000000000001\n0000000000000002\n", encoding="ascii")
            dut_sig.write_text("", encoding="ascii")

            empty_res = compare_signatures(sail_sig, dut_sig)
            self.assertFalse(empty_res["matched"])
            self.assertIn("empty", empty_res["reason"])

            dut_sig.write_text("0000000000000001\n", encoding="ascii")
            trunc_res = compare_signatures(sail_sig, dut_sig, begin_va=0x80004000, granularity=8)
            self.assertFalse(trunc_res["matched"])
            self.assertEqual(trunc_res["mismatch"]["word_index"], 1)
            self.assertEqual(trunc_res["mismatch"]["dut_value"], "<EOF>")


class ReportEvaluationTests(unittest.TestCase):
    def test_evaluate_rvv_report_fail_closed(self) -> None:
        ok_rep = evaluate_rvv_report(
            vlen=128,
            sail_version="0.17.1",
            gcc_version="2025.07.16",
            guests=["a.S"],
            results=[{"guest": "a.S", "passed": True, "error": None}],
            negative_control={"control_ok": True},
            elapsed_s=0.5,
        )
        self.assertTrue(ok_rep["success"])

        bad_ctrl = evaluate_rvv_report(
            vlen=128,
            sail_version="0.17.1",
            gcc_version="2025.07.16",
            guests=["a.S"],
            results=[{"guest": "a.S", "passed": True, "error": None}],
            negative_control={"control_ok": False},
            elapsed_s=0.5,
        )
        self.assertFalse(bad_ctrl["success"])


if __name__ == "__main__":
    unittest.main()
