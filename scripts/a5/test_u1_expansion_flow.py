"""Offline checks for the U1 ACT4 expansion: M, A (Zaamo/Zalrsc) and priv/Sv39.

Mirrors test_zca_flow.py and test_fd_flow.py so every new selection is checked
fail-closed without needing the upstream ACT4 checkout during ordinary CI.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from accounting import (a5_allowed_a, a5_allowed_compressed, a5_allowed_fp,
                        a5_allowed_m, a5_allowed_priv, execute, make_plan,
                        summarize, verify_plan)
from inventory_a import selection as a_selection
from inventory_m import selection as m_selection
from inventory_priv import UPSTREAM_NORUN_EXCLUSIONS, selection as priv_selection
from linked_audit import a_mnemonics, audit, m_mnemonics, priv_mnemonics
from sail_config_priv import EXPECTED_EXTENSIONS as PRIV_SAIL_EXTENSIONS, derive_priv_config
from test_runner import PASS

M_MANIFEST = Path("docs/verification/a5-m-source-inventory.json")
A_MANIFEST = Path("docs/verification/a5-a-source-inventory.json")
PRIV_MANIFEST = Path("docs/verification/a5-priv-source-inventory.json")
M_CONFIG = "ruscv-rv64im"
A_CONFIG = "ruscv-rv64ia"
PRIV_CONFIG = "ruscv-rv64i-sv39"
PIN = "a7c99303516f4e668f7488f172043392e23b9dfd"


class SelectionEnv(unittest.TestCase):
    """Pin the accounting environment for one test and restore it after."""

    config = M_CONFIG
    manifest = M_MANIFEST

    def setUp(self):
        self.previous = {key: os.environ.get(key)
                         for key in ("A5_CONFIG", "A5_MANIFEST", "A5_PLAN", "A5_RUN_ISA")}
        os.environ["A5_CONFIG"] = self.config
        os.environ["A5_MANIFEST"] = str(self.manifest)
        os.environ.pop("A5_PLAN", None)
        os.environ.pop("A5_RUN_ISA", None)
        self.addCleanup(self.restore)

    def restore(self):
        for key, value in self.previous.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def source(path, extensions, march, params=None):
    """A synthetic parsed-inventory record for the fail-closed filter tests."""
    return {"source": path, "required_extensions": extensions, "march": march,
            "params": {"MXLEN": 64} if params is None else params,
            "disposition": "exclude", "reason": "other-extension",
            "coverage_consequence": "not selected"}


class FrozenSelectionTests(unittest.TestCase):
    def test_m_selection_shape_and_pins(self):
        manifest = json.loads(M_MANIFEST.read_text())
        self.assertEqual(manifest["status"], "approved-frozen")
        self.assertEqual(manifest["act4_commit"], PIN)
        self.assertEqual(manifest["profile"], "a5-rv64im-nontrapping-proposal-v1")
        self.assertEqual(manifest["counts"], {"required-m": 13})
        self.assertEqual(len(manifest["sources"]), 13)
        self.assertEqual(len(manifest["environment_headers"]), 11)
        for record in manifest["sources"]:
            self.assertTrue(record["source"].startswith("tests/rv64i/M/"), record)
            self.assertEqual(record["required_extensions"], ["I", "M"])
            self.assertEqual(record["march"], "rv64im_zicsr")
            self.assertEqual(record["params"], {"MXLEN": 64})
            self.assertEqual(record["disposition"], "include")
            self.assertEqual(record["reason"], "required-m")

    def test_a_selection_shape_and_explicit_exclusions(self):
        manifest = json.loads(A_MANIFEST.read_text())
        self.assertEqual(manifest["status"], "approved-frozen")
        self.assertEqual(manifest["act4_commit"], PIN)
        self.assertEqual(manifest["profile"], "a5-rv64ia-nontrapping-proposal-v1")
        self.assertEqual(manifest["counts"], {
            "required-zaamo": 18,
            "required-zalrsc": 2,
            "sail-lrsc-reservation-policy": 2,
        })
        self.assertEqual(len(manifest["sources"]), 22)
        self.assertEqual(len(manifest["environment_headers"]), 11)
        excluded = sorted(s["source"] for s in manifest["sources"] if s["disposition"] == "exclude")
        self.assertEqual(excluded, [
            "tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S",
            "tests/rv64i/Zalrsc/Zalrsc-sc.w-00.S",
        ])
        for record in manifest["sources"]:
            parts = Path(record["source"]).parts
            self.assertEqual(parts[:2], ("tests", "rv64i"))
            self.assertIn(parts[2], ("Zaamo", "Zalrsc"))
            self.assertEqual(record["params"], {"MXLEN": 64})

    def test_priv_selection_shape_and_explicit_exclusions(self):
        manifest = json.loads(PRIV_MANIFEST.read_text())
        self.assertEqual(manifest["status"], "approved-frozen")
        self.assertEqual(manifest["act4_commit"], PIN)
        self.assertEqual(manifest["profile"], "a5-rv64i-sv39-privileged-proposal-v1")
        self.assertEqual(manifest["counts"], {
            "required-s-tvm": 1,
            "required-sv39": 28,
            "required-svbare": 3,
            "sail-asid-width-mismatch": 1,
            "upstream-norun-sail-0.11": 2,
            "upstream-norun-sail-big-endian": 2,
            "upstream-norun-sail-svnapot": 1,
        })
        self.assertEqual(len(manifest["sources"]), 38)
        included = [s for s in manifest["sources"] if s["disposition"] == "include"]
        self.assertEqual(len(included), 32)
        self.assertEqual(len(manifest["environment_headers"]), 11)
        asid_excluded = [s["source"] for s in manifest["sources"]
                         if s["reason"] == "sail-asid-width-mismatch"]
        self.assertEqual(asid_excluded, ["tests/priv/Sv/sv39_satp_access_test.S"])
        norun_excluded = {
            s["source"]: s["reason"] for s in manifest["sources"]
            if s["reason"].startswith("upstream-norun-")
        }
        self.assertEqual(norun_excluded, {
            "tests/priv/Sv/sv39_mstatus_sbe_and_sum_set_Smode.S": "upstream-norun-sail-big-endian",
            "tests/priv/Sv/sv39_mstatus_sbe_set_Smode.S": "upstream-norun-sail-big-endian",
            "tests/priv/Sv/sv39_nleaf_pte_DAU_Smode.S": "upstream-norun-sail-0.11",
            "tests/priv/Sv/sv39_nleaf_pte_DAU_Umode.S": "upstream-norun-sail-0.11",
            "tests/priv/Sv/sv39_svnapot_not_supported_Smode.S": "upstream-norun-sail-svnapot",
        })
        self.assertEqual(
            {path: reason for path, (reason, _) in UPSTREAM_NORUN_EXCLUSIONS.items()},
            norun_excluded,
        )

    def test_udb_configs_and_priv_headers(self):
        m_yaml = Path("scripts/a5/ruscv-rv64im.yaml").read_text()
        self.assertEqual(m_yaml.count("{ name:"), 2)
        self.assertIn('{ name: I, version: "= 2.1.0" }', m_yaml)
        self.assertIn('{ name: M, version: "= 2.0.0" }', m_yaml)
        self.assertNotIn("arch_overlay", m_yaml)

        a_yaml = Path("scripts/a5/ruscv-rv64ia.yaml").read_text()
        self.assertEqual(a_yaml.count("{ name:"), 3)
        self.assertIn('{ name: Zaamo, version: "= 1.0.0" }', a_yaml)
        self.assertIn('{ name: Zalrsc, version: "= 1.0.0" }', a_yaml)
        self.assertIn("MISALIGNED_AMO: false", a_yaml)
        self.assertNotIn("arch_overlay", a_yaml)

        priv_yaml = Path("scripts/a5/ruscv-rv64i-sv39.yaml").read_text()
        self.assertEqual(priv_yaml.count("{ name:"), 6)
        for ext in ("I", "Zicsr", "Sm", "U", "S", "Sv39"):
            self.assertIn(f"name: {ext},", priv_yaml)
        self.assertIn("ASID_WIDTH: 0", priv_yaml)
        self.assertIn("NUM_PMP_ENTRIES: 0", priv_yaml)
        self.assertIn("MISALIGNED_LDST: false", priv_yaml)
        self.assertIn("MISALIGNED_LDST_EXCEPTION_PRIORITY: high", priv_yaml)
        self.assertIn("REPORT_VA_IN_MTVAL_ON_BREAKPOINT: false", priv_yaml)
        self.assertIn("REPORT_VA_IN_STVAL_ON_BREAKPOINT: false", priv_yaml)
        self.assertNotIn("arch_overlay", priv_yaml)

        priv_cfg = Path("scripts/a5/rvtest_config_priv.h").read_text()
        self.assertIn("#define S_SUPPORTED", priv_cfg)
        self.assertIn("#define SV39_SUPPORTED", priv_cfg)
        self.assertIn("#define RVMODEL_NUM_PMPS 0", priv_cfg)
        self.assertNotIn("F_SUPPORTED", priv_cfg)

        priv_macros = Path("scripts/a5/rvmodel_macros_priv.h").read_text()
        self.assertIn("RVMODEL_HALT_FAIL", priv_macros)
        self.assertNotIn(".error", priv_macros)
        # Non-priv rvmodel_macros.h remains untouched and fails assembly on interrupts.
        self.assertIn('.error "No external interrupts"', Path("scripts/a5/rvmodel_macros.h").read_text())

    def test_sail_config_priv_matches_dut_traps(self):
        # Synthetic Spike-like JSONC template with misaligned access and nonzero
        # breakpoint xtval enabled; derive_priv_config must align both with ruscv-sim.
        template = """{
            // comment stripped during JSONC load
            "$schema": "example",
            "base": {
                "writable_misa": true,
                "xtval_nonzero": {
                    "software_breakpoint": true,
                    "illegal_instruction": true
                }
            },
            "memory": {
                "pmp": { "count": 16, "usable_count": 16 },
                "misaligned": { "supported": true },
                "translation": { "dirty_update": false }
            },
            "extensions": {
                "M": { "supported": true },
                "S": { "supported": false },
                "U": { "supported": false },
                "Svbare": { "supported": false },
                "Sv39": { "supported": false },
                "Sv48": { "supported": true },
                "Svnapot": { "supported": true },
                "Zicsr": { "supported": false },
                "Zifencei": { "supported": false },
                "V": { "support_level": "Full" }
            }
        }"""
        config, enabled = derive_priv_config(template)
        self.assertEqual(enabled, PRIV_SAIL_EXTENSIONS)
        self.assertNotIn("$schema", config)
        self.assertFalse(config["base"]["writable_misa"])
        self.assertFalse(config["base"]["xtval_nonzero"]["software_breakpoint"])
        self.assertEqual(config["memory"]["pmp"], {"count": 0, "usable_count": 0})
        self.assertFalse(config["memory"]["misaligned"]["supported"])
        self.assertTrue(config["memory"]["translation"]["dirty_update"])
        self.assertEqual(config["extensions"]["V"]["support_level"], "Disabled")
        self.assertFalse(config["extensions"]["M"]["supported"])
        self.assertFalse(config["extensions"]["Sv48"]["supported"])
        self.assertFalse(config["extensions"]["Svnapot"]["supported"])


class SelectionFilterTests(unittest.TestCase):
    def test_m_filter_excludes_neighbours_and_fails_closed(self):
        sources = [
            source("tests/rv64i/M/M-mul-00.S", ["I", "M"], "rv64im_zicsr"),
            source("tests/rv64i/Zmmul/Zmmul-mul-00.S", ["I", "Zmmul"], "rv64i_zicsr_zmmul"),
            source("tests/rv64i/ZcbM/ZcbM-mul-00.S", ["I", "M", "Zcb"], "rv64im_zicsr_zcb"),
            source("tests/rv32i/M/M-mul-00.S", ["I", "M"], "rv32im_zicsr"),
        ]
        got = m_selection(sources)
        self.assertEqual([s["source"] for s in got], ["tests/rv64i/M/M-mul-00.S"])
        for bad in (
            source("tests/rv64i/M/M-mul-00.S", ["I"], "rv64im_zicsr"),
            source("tests/rv64i/M/M-mul-00.S", ["I", "M"], "rv64i_zicsr"),
            source("tests/rv64i/M/M-mul-00.S", ["I", "M"], "rv64im_zicsr", {"MXLEN": 32}),
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                m_selection([bad])
        with self.assertRaises(ValueError):
            m_selection([])

    def test_a_filter_excludes_neighbours_and_fails_closed(self):
        sources = [
            source("tests/rv64i/Zaamo/Zaamo-amoadd.d-00.S", ["I", "Zaamo"], "rv64i_zicsr_zaamo"),
            source("tests/rv64i/Zalrsc/Zalrsc-lr.d-00.S", ["I", "Zalrsc"], "rv64i_zicsr_zalrsc"),
            source("tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S", ["I", "Zalrsc"], "rv64i_zicsr_zalrsc"),
            source("tests/rv64i/Zabha/Zabha-amoadd.b-00.S", ["I", "Zabha"], "rv64i_zicsr_zabha"),
            source("tests/rv64i/Zacas/Zacas-amocas.d-00.S", ["I", "Zacas"], "rv64i_zicsr_zacas"),
            source("tests/rv32i/Zaamo/Zaamo-amoadd.w-00.S", ["I", "Zaamo"], "rv32i_zicsr_zaamo"),
        ]
        got = a_selection(sources)
        self.assertEqual([s["source"] for s in got], [
            "tests/rv64i/Zaamo/Zaamo-amoadd.d-00.S",
            "tests/rv64i/Zalrsc/Zalrsc-lr.d-00.S",
            "tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S",
        ])
        by_src = {s["source"]: s for s in got}
        self.assertEqual(by_src["tests/rv64i/Zaamo/Zaamo-amoadd.d-00.S"]["disposition"], "include")
        self.assertEqual(by_src["tests/rv64i/Zalrsc/Zalrsc-lr.d-00.S"]["disposition"], "include")
        self.assertEqual(by_src["tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S"]["disposition"], "exclude")
        self.assertEqual(by_src["tests/rv64i/Zalrsc/Zalrsc-sc.d-00.S"]["reason"],
                         "sail-lrsc-reservation-policy")
        with self.assertRaises(ValueError):
            a_selection([source("tests/rv64i/Zaamo/Zaamo-amoadd.d-00.S", ["I"], "rv64i_zicsr_zaamo")])

    def test_priv_filter_skips_other_sv_modes_and_fails_closed(self):
        sources = [
            source("tests/priv/Svbare/Svbare_Smode.S", ["I", "S"], "rv${XLEN}i_zicsr", {}),
            source("tests/priv/Sv/sv_mstatus_tvm_test.S", ["I", "S"], "rv${XLEN}i_zicsr", {}),
            source("tests/priv/Sv/sv39_canonical_Smode.S", ["I", "Sv39"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv39_satp_access_test.S", ["I", "Sv39"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv39_nleaf_pte_DAU_Smode.S", ["I", "NORUN", "Sv39"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv39_mstatus_sbe_set_Smode.S", ["I", "NORUN", "Sv39"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv39_svnapot_not_supported_Smode.S", ["I", "NORUN", "Sv39"], "rv64i_zicsr", {}),
            # Excluded paging modes and directories
            source("tests/priv/Sv/sv32_canonical_Smode.S", ["I", "Sv32"], "rv32i_zicsr", {}),
            source("tests/priv/Sv/sv48_canonical_Smode.S", ["I", "Sv48"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv57_canonical_Smode.S", ["I", "Sv57"], "rv64i_zicsr", {}),
            source("tests/priv/SvPMP/sv39_pmp.S", ["I", "Sm", "Sv39"], "rv64i_zicsr", {"NUM_PMP_ENTRIES": ">0"}),
            source("tests/priv/pmp/pmp_test.S", ["I"], "rv64i_zicsr", {"MXLEN": 64, "NUM_PMP_ENTRIES": ">0"}),
        ]
        got = priv_selection(sources)
        self.assertEqual(len(got), 7)
        by_src = {s["source"]: s for s in got}
        self.assertEqual(by_src["tests/priv/Svbare/Svbare_Smode.S"]["reason"], "required-svbare")
        self.assertEqual(by_src["tests/priv/Sv/sv_mstatus_tvm_test.S"]["reason"], "required-s-tvm")
        self.assertEqual(by_src["tests/priv/Sv/sv39_canonical_Smode.S"]["reason"], "required-sv39")
        self.assertEqual(by_src["tests/priv/Sv/sv39_satp_access_test.S"]["disposition"], "exclude")
        self.assertEqual(by_src["tests/priv/Sv/sv39_nleaf_pte_DAU_Smode.S"]["reason"], "upstream-norun-sail-0.11")
        self.assertEqual(by_src["tests/priv/Sv/sv39_mstatus_sbe_set_Smode.S"]["reason"],
                         "upstream-norun-sail-big-endian")
        self.assertEqual(by_src["tests/priv/Sv/sv39_svnapot_not_supported_Smode.S"]["reason"],
                         "upstream-norun-sail-svnapot")
        for bad in (
            source("tests/priv/Sv/sv39_new.S", ["I", "Sv39"], "rv64i_zicsr", {"NUM_PMP_ENTRIES": ">0"}),
            source("tests/priv/Sv/sv39_new.S", ["I", "Sv39", "Zicbom"], "rv64i_zicsr", {}),
            source("tests/priv/Sv/sv39_unreviewed_norun.S", ["I", "NORUN", "Sv39"], "rv64i_zicsr", {}),
            source("tests/priv/Svbare/Svbare_bad.S", ["I", "Sm"], "rv${XLEN}i_zicsr", {}),
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                priv_selection([bad])


class PlanTests(SelectionEnv):
    def check_plan(self, config, manifest_path, expected_count):
        os.environ["A5_CONFIG"] = config
        os.environ["A5_MANIFEST"] = str(manifest_path)
        plan = make_plan(json.loads(manifest_path.read_text()))
        self.assertEqual(len(plan["variants"]), expected_count)
        self.assertEqual(verify_plan(plan), plan["variants"])
        with self.assertRaises(ValueError):
            verify_plan({**plan, "variants": plan["variants"][:-1]})
        results = [{"source": v["source"], "variant": v["variant"], "elf": v["elf"],
                    "classification": "guest-pass", "sha256": "0" * 64} for v in plan["variants"]]
        summary = summarize(plan, {"errors": [], "generated_selfcheck_elfs": expected_count,
                                   "variants": [{**v, "artifacts": {}} for v in plan["variants"]]},
                            results)
        self.assertFalse(summary["success"])

    def test_m_a_and_priv_plans_are_exact_and_fail_closed(self):
        self.check_plan(M_CONFIG, M_MANIFEST, 13)
        self.check_plan(A_CONFIG, A_MANIFEST, 20)
        self.check_plan(PRIV_CONFIG, PRIV_MANIFEST, 32)


class AuditAndProfileGateTests(SelectionEnv):
    def audit(self, objdump, **kwargs):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            symbols = "0000000080001000 d signature_base"

            def fake_run(command, **_):
                return symbols if "nm" in command[0] else objdump
            original = subprocess.check_output
            subprocess.check_output = fake_run
            try:
                audit("elf", evidence, **kwargs)
            finally:
                subprocess.check_output = original
            return json.loads((evidence / "audit.json").read_text())

    def test_profile_gates_are_strictly_scoped(self):
        for cfg, exp in [
            ("ruscv-rv64i-smoke", (False, False, False, False, {})),
            (M_CONFIG, (True, False, False, False, {})),
            (A_CONFIG, (False, True, False, False, {})),
            (PRIV_CONFIG, (False, False, True, False, {})),
            ("ruscv-rv64imafd", (False, False, False, True, {})),
        ]:
            os.environ["A5_CONFIG"] = cfg
            self.assertEqual(
                (a5_allowed_m(), a5_allowed_a(), a5_allowed_priv(),
                 a5_allowed_fp(), a5_allowed_compressed()),
                exp, cfg,
            )

    def test_m_audit_gate(self):
        m_ops = "80000000: 022081b3 mul\n80000004: 0220c1bb divw\n"
        with self.assertRaises(ValueError):
            self.audit(m_ops)
        report = self.audit(m_ops, allowed_m=True)
        self.assertEqual(report["unsupported"], [])
        self.assertEqual(len(m_mnemonics()), 13)
        # Bitmanip sharing OP 0x33 stays rejected.
        with self.assertRaises(ValueError):
            self.audit("80000000: 2020a1b3 sh1add\n", allowed_m=True)

    def test_a_audit_gate(self):
        a_ops = "80000000: 100525af lr.w\n80000004: 042535af amoadd.d.aq\n"
        with self.assertRaises(ValueError):
            self.audit(a_ops)
        report = self.audit(a_ops, allowed_a=True)
        self.assertEqual(report["unsupported"], [])
        self.assertEqual(len(a_mnemonics()), 22 * 4)
        # Zabha and Zacas sharing AMO opcode 0x2f stay rejected.
        for op in ("amoadd.b", "amoswap.h", "amocas.w", "amocas.d"):
            with self.subTest(op=op), self.assertRaises(ValueError):
                self.audit(f"80000000: 0025052f {op}\n", allowed_a=True)

    def test_priv_audit_gate(self):
        priv_ops = (
            "80000000: 18051073 csrrw zero,satp,a0\n"
            "80000004: 12000073 sfence.vma\n"
            "80000008: 30200073 mret\n"
            "8000000c: 10200073 sret\n"
            "80000010: 00000073 ecall\n"
        )
        with self.assertRaises(ValueError):
            self.audit(priv_ops)
        report = self.audit(priv_ops, allowed_priv=True)
        self.assertEqual(report["unsupported"], [])
        self.assertIn("sfence.vma", priv_mnemonics())

        # Upstream ACT4 rvtest_trap_handler.h guards a single vsatp read behind
        # mstatus.MPV==1; that exact 5-instruction sequence is accepted only under allowed_priv.
        guarded_vsatp = (
            "80000c14: 300025f3 csrrs a1,mstatus,zero\n"
            "80000c18: 01859393 slli t2,a1,0x18\n"
            "80000c1c: 0003de63 bge t2,zero,80000c38\n"
            "80000c20: 280023f3 csrrs t2,vsatp,zero\n"
            "80000c24: 03c3d393 srli t2,t2,0x3c\n"
        )
        with self.assertRaises(ValueError):
            self.audit(guarded_vsatp)
        self.assertEqual(self.audit(guarded_vsatp, allowed_priv=True)["unsupported"], [])

        # Unguarded vsatp accesses (reads or writes outside the exact handler guard)
        # and other unapproved CSRs/SYSTEM instructions stay rejected.
        for snippet in (
            "80000000: 280023f3 csrrs t2,vsatp,zero\n",
            "80000000: 28039073 csrrw zero,vsatp,t2\n",
            "80000000: 280023f3 csrrs t2,0x280,zero\n",
            (
                "80000c14: 300025f3 csrrs a1,mstatus,zero\n"
                "80000c18: 01859393 slli t2,a1,0x18\n"
                "80000c1c: 0003de63 bge t2,zero,80000c38\n"
                "80000c38: 280023f3 csrrs t2,vsatp,zero\n"
                "80000c3c: 03c3d393 srli t2,t2,0x3c\n"
            ),
            (
                "80000c14: 300025f3 csrrs a1,mstatus,zero\n"
                "80000c18: 01859393 slli t2,a1,0x18\n"
                "80000c1c: 00039e63 bne t2,zero,80000c38\n"
                "80000c20: 280023f3 csrrs t2,vsatp,zero\n"
                "80000c24: 03c3d393 srli t2,t2,0x3c\n"
            ),
            "80000000: 3a002373 csrrs t1,pmpcfg0,zero\n",
            "80000000: 00302373 csrrs t1,fcsr,zero\n",
            "80000000: c2202373 csrrs t1,vtype,zero\n",
            "80000000: 10500073 wfi\n",
            "80000000: 22000073 hfence.vvma\n",
        ):
            with self.subTest(snippet=snippet), self.assertRaises(ValueError):
                self.audit(snippet, allowed_priv=True)

    def test_execute_passes_rv64ima_for_u1_profiles(self):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "sim"
            log = Path(directory) / "args.txt"
            script.write_text(f"#!{sys.executable}\nimport pathlib,sys\n"
                              f"pathlib.Path({str(log)!r}).write_text(' '.join(sys.argv[1:]))\n"
                              f"print({PASS!r})\n")
            script.chmod(0o755)
            result = execute(script, Path(directory) / "g.elf", Path(directory) / "d",
                             isa="rv64ima")
            self.assertEqual(result["classification"], "guest-pass")
            self.assertIn("--isa rv64ima", log.read_text())


if __name__ == "__main__":
    unittest.main()
