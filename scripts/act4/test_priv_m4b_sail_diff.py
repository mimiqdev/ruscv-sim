import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import run_priv_m4b_sail_diff as m4b


class PrivM4BSailDiffTests(unittest.TestCase):
    def test_derive_priv_m4b_sail_config_sets_two_stage_capabilities(self) -> None:
        template = json.dumps(
            {
                "base": {
                    "xlen": 64,
                    "E": False,
                    "misa": {"implemented": True},
                    "mstatus": {},
                    "medeleg": {"delegatable_bits": {"len": 64, "value": "0x0"}},
                    "mideleg": {
                        "delegatable_bits": {"len": "xlen", "value": "0x0"},
                        "read_only_one_bits": {"len": "xlen", "value": "0x0"},
                    },
                    "xtval_nonzero": {"software_breakpoint": False},
                },
                "memory": {
                    "pmp": {"count": 0, "grain": 0},
                    "misaligned": {"exceptions": {"load_store": {}}},
                    "regions": [{"attributes": {"misaligned_exceptions": {}}}],
                },
                "extensions": {
                    "H": {
                        "supported": False,
                        "geilen": 63,
                        "implicit_vs_pte_access_sets_gstage_d": True,
                        "transformed_instruction": {
                            "load_guest_page_fault": True,
                            "samo_guest_page_fault": True,
                        },
                    },
                    "V": {"support_level": "Disabled"},
                    "Zicsr": {"supported": True},
                    "Zifencei": {"supported": True},
                    "Svbare": {"supported": True},
                    "S": {"supported": False},
                    "Sscofpmf": {"supported": False},
                    "Svinval": {"supported": False},
                    "Svnapot": {"supported": False},
                    "Svpbmt": {"supported": False},
                    "Svadu": {"supported": False},
                    "Zicclsm": {"supported": False},
                    "Smnpm": {"supported": False},
                    "Ssnpm": {"supported": False},
                    "Stateen": {
                        "Smstateen": {"supported": False},
                        "Ssstateen": {"supported": False},
                    },
                },
            }
        )
        cfg = m4b.derive_priv_m4b_sail_config(template)
        h = cfg["extensions"]["H"]
        self.assertTrue(h["supported"])
        self.assertEqual(h["geilen"], 0)
        self.assertFalse(h["implicit_vs_pte_access_sets_gstage_d"])
        self.assertFalse(h["transformed_instruction"]["load_guest_page_fault"])
        self.assertFalse(h["transformed_instruction"]["samo_guest_page_fault"])
        self.assertTrue(cfg["extensions"]["Svnapot"]["supported"])
        self.assertTrue(cfg["extensions"]["Svinval"]["supported"])
        self.assertTrue(cfg["extensions"]["Svpbmt"]["supported"])
        self.assertFalse(cfg["extensions"]["Svadu"]["supported"])
        self.assertTrue(cfg["extensions"]["Zicclsm"]["supported"])
        self.assertTrue(cfg["extensions"]["Smnpm"]["supported"])
        self.assertTrue(cfg["extensions"]["Ssnpm"]["supported"])
        self.assertEqual(cfg["memory"]["misaligned"]["exceptions"]["load_store"], {"None": None})

    def test_run_ruscv_m4b_signature_toggles_hypervisor(self) -> None:
        with mock.patch("run_priv_m4b_sail_diff.run_command") as run_cmd:
            m4b.run_ruscv_m4b_signature(
                Path("/tmp/sim"), Path("/tmp/test.elf"), Path("/tmp/out.sig"), hypervisor=True
            )
            with_h_cmd = run_cmd.call_args.args[0]
            self.assertIn("--hypervisor", with_h_cmd)
            self.assertIn("--svinval", with_h_cmd)
            self.assertIn("--svnapot", with_h_cmd)
            self.assertIn("--pointer-masking=true", with_h_cmd)

            m4b.run_ruscv_m4b_signature(
                Path("/tmp/sim"), Path("/tmp/test.elf"), Path("/tmp/out.sig"), hypervisor=False
            )
            without_h_cmd = run_cmd.call_args.args[0]
            self.assertNotIn("--hypervisor", without_h_cmd)

    def test_run_m4b_diff_unlinks_stale_report_before_provisioning_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workdir = Path(tmp)
            diff_dir = workdir / "diff_m4b"
            diff_dir.mkdir(parents=True)
            stale_report = diff_dir / "report.json"
            stale_report.write_text('{"exact_match": true}\n', encoding="utf-8")
            with mock.patch(
                "run_priv_m4b_sail_diff.provision_all", side_effect=RuntimeError("offline missing")
            ):
                with self.assertRaisesRegex(RuntimeError, "offline missing"):
                    m4b.run_m4b_diff(workdir, Path("/tmp/ruscv-sim"), skip_provision=True)
            self.assertFalse(stale_report.exists())

    def test_run_m4b_diff_enforces_pinned_sail_version_and_cleans_stale_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workdir = Path(tmp)
            diff_dir = workdir / "diff_m4b"
            diff_dir.mkdir(parents=True)
            stale_sig = diff_dir / "sail.sig"
            stale_sig.write_text("0000000000000001\n", encoding="utf-8")
            sail_bin = workdir / "sail_riscv_sim"
            gcc_bin = workdir / "riscv64-unknown-elf-gcc"
            sim_bin = workdir / "ruscv-sim"
            for bin_path in (sail_bin, gcc_bin, sim_bin):
                bin_path.write_text("", encoding="utf-8")
            paths = {
                "workdir": workdir,
                "sail_bin": workdir,
                "gcc_bin": workdir,
            }
            with (
                mock.patch("run_priv_m4b_sail_diff.load_pins", return_value={"sail": {"version": "0.17.1"}}),
                mock.patch("run_priv_m4b_sail_diff.provision_all", return_value=paths),
                mock.patch(
                    "run_priv_m4b_sail_diff.run_command",
                    return_value=mock.Mock(stdout="0.99.0\n", stderr="", returncode=0),
                ),
            ):
                with self.assertRaisesRegex(RuntimeError, "Sail version mismatch"):
                    m4b.run_m4b_diff(workdir, sim_bin, skip_provision=True)
            self.assertFalse(stale_sig.exists())


if __name__ == "__main__":
    unittest.main()
