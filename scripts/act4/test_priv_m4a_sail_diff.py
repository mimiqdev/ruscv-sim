import json
from pathlib import Path
import sys
import unittest
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import run_priv_m4a_sail_diff as m4a


class PrivM4ASailDiffTests(unittest.TestCase):
    def test_derive_priv_m4a_sail_config_sets_h_geilen_zero_and_stateen(self) -> None:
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
                    "regions": [
                        {"attributes": {"misaligned_exceptions": {}}}
                    ],
                },
                "extensions": {
                    "H": {"supported": False, "geilen": 63},
                    "V": {"support_level": "Disabled"},
                    "Zicsr": {"supported": True},
                    "Zifencei": {"supported": True},
                    "Svbare": {"supported": True},
                    "S": {"supported": False},
                    "Sscofpmf": {"supported": False},
                    "Stateen": {
                        "Smstateen": {"supported": False},
                        "Ssstateen": {"supported": False},
                    },
                },
            }
        )
        cfg = m4a.derive_priv_m4a_sail_config(template)
        self.assertTrue(cfg["extensions"]["H"]["supported"])
        self.assertEqual(cfg["extensions"]["H"]["geilen"], 0)
        self.assertFalse(cfg["extensions"]["H"]["mutable_misa"])
        self.assertEqual(
            cfg["base"]["mideleg"]["read_only_one_bits"]["value"],
            "0x0000_0000_0000_0000",
        )
        self.assertTrue(cfg["extensions"]["S"]["interrupts"]["timer"]["supported"])
        self.assertEqual(
            cfg["base"]["medeleg"]["delegatable_bits"]["value"],
            "0x0000_0000_00F0_B7FF",
        )
        self.assertTrue(cfg["extensions"]["Sscofpmf"]["supported"])
        self.assertTrue(cfg["extensions"]["Stateen"]["Smstateen"]["supported"])
        self.assertEqual(
            cfg["extensions"]["Stateen"]["mstateen1"]["SE1"],
            "CSRBit_Writable",
        )

    def test_run_ruscv_signature_includes_hypervisor_only_when_enabled(self) -> None:
        with mock.patch("run_priv_m4a_sail_diff.run_command") as run_cmd:
            m4a.run_ruscv_signature(
                Path("/tmp/sim"), Path("/tmp/test.elf"), Path("/tmp/out.sig"), hypervisor=True
            )
            with_h_cmd = run_cmd.call_args.args[0]
            self.assertIn("--hypervisor", with_h_cmd)

            m4a.run_ruscv_signature(
                Path("/tmp/sim"), Path("/tmp/test.elf"), Path("/tmp/out.sig"), hypervisor=False
            )
            without_h_cmd = run_cmd.call_args.args[0]
            self.assertNotIn("--hypervisor", without_h_cmd)

    def test_run_command_passes_explicit_timeout(self) -> None:
        with mock.patch("subprocess.run") as sub_run:
            sub_run.return_value = mock.Mock(returncode=0, stdout="", stderr="")
            m4a.run_command(["echo", "ok"], timeout_s=42)
            self.assertEqual(sub_run.call_args.kwargs["timeout"], 42)


if __name__ == "__main__":
    unittest.main()
