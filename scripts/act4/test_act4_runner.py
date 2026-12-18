"""Offline unit tests for scripts/act4 declarative harness."""
from __future__ import annotations

import io
import json
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from accounting import (  # noqa: E402
    FAILURE,
    FOOTER,
    HEADER,
    classify_cli_output,
    create_corrupt_elf,
    evaluate_report,
    parse_test_list_md,
    run_sim_elf,
    va_to_elf_file_offset,
)
from config_gen import (  # noqa: E402
    build_udb_config,
    derive_sail_config,
    generate_selection_configs,
    load_selections,
    strip_jsonc_comments,
    validate_selection,
)
from provision import REPO_ROOT, ensure_tarball_tool, load_pins, sha256_file, verify_upstream  # noqa: E402


def _cli_stdout(
    *,
    exit_code: int = 0,
    cycles: int = 123,
    final_pc: str = "0x0000000080000040",
    status: str = "SUCCESS",
    error: str | None = None,
    prefix: str = "",
    suffix: str = "",
) -> str:
    body = [
        HEADER,
        f"Exit Code:  {exit_code}",
        f"Cycles:     {cycles}",
        f"Final PC:   {final_pc}",
        f"Status:     {status}",
    ]
    if error is not None:
        body.append(f"Error:      {error}")
    body.append(FOOTER)
    return prefix + "\n".join(body) + "\n" + suffix


def _synthetic_elf64(vaddr: int = 0x80000000, offset: int = 0x1000, payload: bytes = b"\x00" * 64) -> bytes:
    phoff = 64
    ehsize = 64
    phentsize = 56
    phnum = 1
    header = bytearray(ehsize)
    header[0:16] = b"\x7fELF\x02\x01\x01" + b"\x00" * 9
    struct.pack_into("<HHIQQQIHHHHHH", header, 16, 2, 0xF3, 1, vaddr, phoff, 0, 0, ehsize, phentsize, phnum, 64, 0, 0)
    phdr = struct.pack("<IIQQQQQQ", 1, 7, offset, vaddr, vaddr, len(payload), len(payload), 0x1000)
    pad = b"\x00" * (offset - (ehsize + phentsize))
    return bytes(header) + phdr + pad + payload


class PinsAndSelectionsTests(unittest.TestCase):
    def test_pins_schema_and_hashes(self) -> None:
        pins = load_pins()
        self.assertEqual(pins["schema_version"], 1)
        self.assertRegex(pins["act4"]["commit"], r"^[0-9a-f]{40}$")
        self.assertEqual(pins["act4"]["act_version"], "0.3.0")
        for rel, sha in pins["act4"]["dependency_files_sha256"].items():
            self.assertTrue(rel)
            self.assertRegex(sha, r"^[0-9a-f]{64}$")
        for tool in ("sail", "gcc"):
            self.assertRegex(pins[tool]["sha256"], r"^[0-9a-f]{64}$")
            self.assertTrue(pins[tool]["url"].startswith("https://"))

    def test_selections_cover_base_and_rva23(self) -> None:
        selections = load_selections()
        expected = {
            "rv64i",
            "rv64m",
            "rv64a",
            "rv64zca",
            "rv64fd",
            "rv64zcd",
            "rv64priv",
            "rva23-bitmanip",
            "rva23-cmop-cond",
            "rva23-fp",
            "rva23-sys-misalign",
            "rva23-priv",
            "sv48",
            "sv57",
            "pmp",
            "svinval",
            "svnapot",
            "svade",
            "svadu",
            "h-sv",
            "h-svinval",
            "h-svnapot",
            "h-svpbmt",
            "h-svadu",
        }
        self.assertEqual(set(selections.keys()), expected)

    def test_workflow_lists_all_selections(self) -> None:
        selections = load_selections()
        workflow = (REPO_ROOT / ".github" / "workflows" / "act4-compliance.yml").read_text(encoding="utf-8")
        for name in selections:
            self.assertIn(f"          - {name}\n", workflow, f"Missing workflow choice for {name}")

    def test_validate_selection_rejects_bad_max_paging(self) -> None:
        selections = load_selections()
        bad = dict(selections["sv48"], max_paging="sv64")
        with self.assertRaises(ValueError):
            validate_selection(bad)

    def test_validate_selection_rejects_bad_pmp_entries(self) -> None:
        selections = load_selections()
        for invalid in (8, 64, -1, True, "16"):
            bad = dict(selections["pmp"], pmp_entries=invalid)
            with self.assertRaises(ValueError):
                validate_selection(bad)

    def test_validate_selection_rejects_bad_svinval_and_svnapot(self) -> None:
        selections = load_selections()
        for key in ("svinval", "svnapot", "svade", "svadu", "hypervisor"):
            for invalid in (1, 0, "true", []):
                bad = dict(selections["svinval"], **{key: invalid})
                with self.assertRaises(ValueError):
                    validate_selection(bad)

    def test_svinval_and_svnapot_cli_flags(self) -> None:
        selections = load_selections()
        self.assertTrue(selections["svinval"]["svinval"])
        self.assertFalse(selections["svinval"].get("svnapot", False))
        self.assertTrue(selections["svnapot"]["svnapot"])
        self.assertFalse(selections["svnapot"].get("svinval", False))

        with tempfile.TemporaryDirectory() as tmp:
            sim_bin = Path(tmp) / "ruscv-sim"
            elf_path = Path(tmp) / "test.elf"
            sim_bin.write_bytes(b"")
            elf_path.write_bytes(b"")
            mock_proc = subprocess.CompletedProcess([], 0, _cli_stdout(), "")
            with mock.patch("accounting.subprocess.run", return_value=mock_proc):
                res_none = run_sim_elf(
                    sim_bin, elf_path, isa_profile="rva23-scalar", max_cycles=100, timeout_s=10
                )
                res_svinval = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23-scalar",
                    svinval=True,
                    max_cycles=100,
                    timeout_s=10,
                )
                res_svnapot = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23-scalar",
                    svnapot=True,
                    max_cycles=100,
                    timeout_s=10,
                )
            self.assertNotIn("--svinval", res_none["command"])
            self.assertNotIn("--svnapot", res_none["command"])
            self.assertIn("--svinval", res_svinval["command"])
            self.assertNotIn("--svnapot", res_svinval["command"])
            self.assertIn("--svnapot", res_svnapot["command"])
            self.assertNotIn("--svinval", res_svnapot["command"])

    def test_pmp_selection_config_and_cli_args(self) -> None:
        selections = load_selections()
        pmp_sel = selections["pmp"]
        self.assertEqual(pmp_sel["pmp_entries"], 16)
        udb = build_udb_config(pmp_sel)
        self.assertEqual(udb["params"]["NUM_PMP_ENTRIES"], 16)
        self.assertEqual(udb["params"]["NUM_USABLE_PMP_ENTRIES"], 16)
        self.assertEqual(udb["params"]["PMP_GRANULARITY"], 2)
        self.assertTrue(udb["params"]["PMP_NA4_SUPPORTED"])
        self.assertTrue(udb["params"]["PMP_NAPOT_SUPPORTED"])
        self.assertTrue(udb["params"]["PMP_TOR_SUPPORTED"])

        template_text = json.dumps(
            {
                "base": {
                    "xlen": 64,
                    "E": False,
                    "misa": {"implemented": True},
                    "medeleg": {"delegatable_bits": {"value": "0x0"}},
                    "xtval_nonzero": {"software_breakpoint": False},
                    "mstatus": {"fs_legal_states": "ExtContext_Off", "vs_legal_states": "ExtContext_Off"},
                },
                "memory": {
                    "pmp": {"grain": 0, "count": 64, "usable_count": 64, "tor_supported": False, "na4_supported": False, "napot_supported": False},
                    "asidlen": 16,
                    "misaligned": {"exceptions": {"load_store": {"None": None}, "amo": {"None": None}, "lrsc": {"None": None}}},
                },
                "extensions": {
                    "V": {"support_level": "Disabled"},
                    "Zicsr": {"supported": True},
                    "Zifencei": {"supported": True},
                    "Svbare": {"supported": False, "sfence_vma_illegal_if_svbare_only": False},
                    "S": {"supported": False, "interrupts": {}},
                    "F": {"supported": False},
                },
            }
        )
        sail_cfg = derive_sail_config(template_text, pmp_sel["sail_overrides"], pmp_entries=16)
        self.assertEqual(sail_cfg["memory"]["pmp"]["count"], 16)
        self.assertEqual(sail_cfg["memory"]["pmp"]["usable_count"], 16)
        self.assertEqual(sail_cfg["memory"]["pmp"]["grain"], 0)
        self.assertTrue(sail_cfg["memory"]["pmp"]["tor_supported"])
        self.assertTrue(sail_cfg["memory"]["pmp"]["na4_supported"])
        self.assertTrue(sail_cfg["memory"]["pmp"]["napot_supported"])

        seen_commands: list[list[str]] = []

        class _FakeCompleted:
            stdout = "STOP: tohost = 0x1\n"
            stderr = ""
            returncode = 0

        def _fake_run(cmd: list[str], **_kwargs: object) -> _FakeCompleted:
            seen_commands.append(cmd)
            return _FakeCompleted()

        with unittest.mock.patch("subprocess.run", side_effect=_fake_run):
            run_sim_elf(
                Path("/tmp/ruscv-sim"),
                Path("/tmp/test.elf"),
                isa_profile="rva23-scalar",
                max_paging="sv57",
                pmp_entries=16,
                max_cycles=1000,
                timeout_s=10,
            )
        self.assertEqual(len(seen_commands), 1)
        self.assertIn("--pmp-entries", seen_commands[0])
        idx = seen_commands[0].index("--pmp-entries")
        self.assertEqual(seen_commands[0][idx + 1], "16")

    def test_validate_selection_rejects_bad_profile(self) -> None:
        selections = load_selections()
        bad = dict(selections["rv64i"], isa_profile="rv64invalid")
        with self.assertRaises(ValueError):
            validate_selection(bad)

    def test_validate_selection_rejects_empty_extensions(self) -> None:
        selections = load_selections()
        bad = dict(selections["rv64i"], act_extensions=[])
        with self.assertRaises(ValueError):
            validate_selection(bad)


class CliClassificationTests(unittest.TestCase):
    def test_pass_and_fail_classification(self) -> None:
        ok = classify_cli_output(_cli_stdout(prefix="uart noise\n"), "", 0)
        self.assertEqual(ok["classification"], "guest-pass")
        fail = classify_cli_output(_cli_stdout(exit_code=1, status="FAILED"), "", 1)
        self.assertEqual(fail["classification"], "guest-fail")

    def test_fail_closed_rejections(self) -> None:
        self.assertEqual(classify_cli_output("", "", 0, timed_out=True)["reason"], "host-timeout")
        self.assertEqual(classify_cli_output(_cli_stdout(), "warn", 0)["reason"], "simulator-stderr")
        self.assertEqual(classify_cli_output(_cli_stdout(), "", -11)["reason"], "missing-returncode-or-process-signal")
        self.assertEqual(
            classify_cli_output(_cli_stdout(status="TIMEOUT", exit_code=1), "", 1)["reason"],
            "cycle-timeout",
        )
        self.assertEqual(
            classify_cli_output(_cli_stdout(exit_code=256, status="FAILED"), "", 0)["reason"],
            "guest-failure-with-zero-process-status",
        )
        self.assertEqual(
            classify_cli_output(_cli_stdout(exit_code=2, status="FAILED"), "", 1)["reason"],
            "exit-code-returncode-mismatch",
        )
        self.assertEqual(
            classify_cli_output(_cli_stdout(suffix="trailing\n"), "", 0)["reason"],
            "unterminated-or-nonterminal-result-block",
        )
        self.assertEqual(
            classify_cli_output(_cli_stdout(cycles=100), "", 0, max_cycles=50)["reason"],
            "numeric-field-out-of-range",
        )


class AccountingFailClosedTests(unittest.TestCase):
    def setUp(self) -> None:
        self.selection = {**load_selections()["rv64i"], "expected_tests": 2}

    def _base_kwargs(self) -> dict:
        return {
            "selection": self.selection,
            "act4_commit": "0c9b3c90f4b0e0bd4c9c86bfb86422cdb3779fa2",
            "sail_version": "0.17.1",
            "act_returncode": 0,
            "discovered": 2,
            "generated_elfs": ["rv64i/I/a.elf", "rv64i/I/b.elf"],
            "results": [
                {"elf": "rv64i/I/a.elf", "classification": "guest-pass", "reason": None},
                {"elf": "rv64i/I/b.elf", "classification": "guest-pass", "reason": None},
            ],
            "corrupt_control": {"classification": "guest-fail", "reason": None},
            "elapsed_s": 1.25,
        }

    def test_happy_path(self) -> None:
        report = evaluate_report(**self._base_kwargs())
        self.assertTrue(report["success"])
        self.assertEqual(report["passed"], 2)
        self.assertEqual(report["failed"], 0)
        self.assertTrue(report["corrupt_control"]["control_ok"])

    def test_rejects_missing_elf(self) -> None:
        kw = self._base_kwargs()
        kw["generated_elfs"] = ["a.elf"]
        kw["results"] = [{"elf": "a.elf", "classification": "guest-pass", "reason": None}]
        report = evaluate_report(**kw)
        self.assertFalse(report["success"])

    def test_rejects_corrupt_control_passing(self) -> None:
        kw = self._base_kwargs()
        kw["corrupt_control"] = {"classification": "guest-pass", "reason": None}
        report = evaluate_report(**kw)
        self.assertFalse(report["success"])
        self.assertFalse(report["corrupt_control"]["control_ok"])

    def test_rejects_guest_failure_and_act_failure(self) -> None:
        kw = self._base_kwargs()
        kw["act_returncode"] = 1
        kw["results"][1] = {"elf": "b.elf", "classification": FAILURE, "reason": "cycle-timeout"}
        report = evaluate_report(**kw)
        self.assertFalse(report["success"])
        self.assertEqual(report["passed"], 1)
        self.assertEqual(report["failed"], 1)

    def test_parse_test_list_md(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "test_list.md"
            p.write_text("# Selected tests for rv64i\n\n| Suite | Tests |\n| ----- | ----: |\n| I     |    51 |\n")
            self.assertEqual(parse_test_list_md(p), {"I": 51})

    def test_run_sim_elf_passes_max_paging_only_when_set(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sim_bin = Path(tmp) / "ruscv-sim"
            elf_path = Path(tmp) / "test.elf"
            sim_bin.write_bytes(b"")
            elf_path.write_bytes(b"")
            mock_proc = subprocess.CompletedProcess([], 0, _cli_stdout(), "")
            with mock.patch("accounting.subprocess.run", return_value=mock_proc) as mocked:
                res_default = run_sim_elf(
                    sim_bin, elf_path, isa_profile="rv64imafdc", max_cycles=100, timeout_s=10
                )
                res_sv48 = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23-scalar",
                    max_paging="sv48",
                    max_cycles=100,
                    timeout_s=10,
                )
            self.assertNotIn("--max-paging", res_default["command"])
            self.assertEqual(res_sv48["command"][-2:], ["--max-paging", "sv48"])
            self.assertEqual(mocked.call_count, 2)


class CorruptElfMutationTests(unittest.TestCase):
    def test_va_to_file_offset_and_bit_flip(self) -> None:
        payload = bytes(range(64))
        elf = _synthetic_elf64(vaddr=0x80000000, offset=0x1000, payload=payload)
        self.assertEqual(va_to_elf_file_offset(elf, 0x80000008), 0x1008)
        with self.assertRaises(ValueError):
            va_to_elf_file_offset(elf, 0x90000000)
        with self.assertRaises(ValueError):
            va_to_elf_file_offset(b"not an elf", 0x80000000)

        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "src.elf"
            dst = Path(tmp) / "corrupt.elf"
            src.write_bytes(elf)
            nm_out = "0000000080000000 d signature_base\n"
            with mock.patch("accounting.subprocess.check_output", return_value=nm_out):
                info = create_corrupt_elf(src, dst, "riscv64-unknown-elf-nm")
            self.assertEqual(info["address"], "0x80000008")
            self.assertEqual(info["file_offset"], 0x1008)
            self.assertEqual(info["before"] ^ 1, info["after"])
            self.assertEqual(src.read_bytes(), elf)
            self.assertEqual(dst.read_bytes()[0x1008], info["after"])

    def test_corrupt_elf_targets_trap_sigptr_for_trap_only_tests(self) -> None:
        payload = bytearray(64)
        # final_sig_offset at +0x10 = 8 (only boot canary), final_trap_sig_offset at +0x18 = 64
        struct.pack_into("<Q", payload, 0x10, 8)
        struct.pack_into("<Q", payload, 0x18, 64)
        payload[0x20] = 0x71  # first checked trap signature byte at trap_sigptr
        elf = _synthetic_elf64(vaddr=0x80000000, offset=0x1000, payload=bytes(payload))

        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "trap_only.elf"
            dst = Path(tmp) / "corrupt.elf"
            src.write_bytes(elf)
            nm_out = (
                "0000000080000000 d signature_base\n"
                "0000000080000010 d final_sig_offset\n"
                "0000000080000018 d final_trap_sig_offset\n"
                "0000000080000020 d trap_sigptr\n"
            )
            with mock.patch("accounting.subprocess.check_output", return_value=nm_out):
                info = create_corrupt_elf(src, dst, "riscv64-unknown-elf-nm")
            self.assertEqual(info["address"], "0x80000020")
            self.assertEqual(info["file_offset"], 0x1020)
            self.assertEqual(info["before"], 0x71)
            self.assertEqual(info["after"], 0x70)
            self.assertEqual(dst.read_bytes()[0x1020], 0x70)

            # When regular signature has entries (> 8 bytes), keep mutating signature_base + 8.
            struct.pack_into("<Q", payload, 0x10, 24)
            elf_reg = _synthetic_elf64(vaddr=0x80000000, offset=0x1000, payload=bytes(payload))
            src.write_bytes(elf_reg)
            with mock.patch("accounting.subprocess.check_output", return_value=nm_out):
                info_reg = create_corrupt_elf(src, dst, "riscv64-unknown-elf-nm")
            self.assertEqual(info_reg["address"], "0x80000008")
            self.assertEqual(info_reg["file_offset"], 0x1008)

            # When both regular and trap signatures have no entries past the canary,
            # mutate the checked boot canary at signature_base.
            struct.pack_into("<Q", payload, 0x10, 8)
            struct.pack_into("<Q", payload, 0x18, 0)
            elf_canary = _synthetic_elf64(vaddr=0x80000000, offset=0x1000, payload=bytes(payload))
            src.write_bytes(elf_canary)
            with mock.patch("accounting.subprocess.check_output", return_value=nm_out):
                info_canary = create_corrupt_elf(src, dst, "riscv64-unknown-elf-nm")
            self.assertEqual(info_canary["address"], "0x80000000")
            self.assertEqual(info_canary["file_offset"], 0x1000)

            # Non-PT_LOAD metadata symbols must not break default signature_base + 8 targeting.
            nm_bss = (
                "0000000080000000 d signature_base\n"
                "0000000090000010 b final_sig_offset\n"
                "0000000080000020 d trap_sigptr\n"
            )
            with mock.patch("accounting.subprocess.check_output", return_value=nm_bss):
                info_bss = create_corrupt_elf(src, dst, "riscv64-unknown-elf-nm")
            self.assertEqual(info_bss["address"], "0x80000008")
            self.assertEqual(info_bss["file_offset"], 0x1008)


class ConfigGenerationTests(unittest.TestCase):
    def _sample_sail_template(self) -> str:
        return """{
  // header comment with URL inside string below
  "$schema": "https://github.com/riscv/sail-riscv/releases/download/0.17.1/sail_riscv_config_schema.json",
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
    "misaligned": {
      "exceptions": {
        "load_store": {"None": null},
        "amo": {"None": null},
        "lrsc": {"Some": "AccessFault"}
      }
    }
  },
  "extensions": {
    "M": {"supported": true, "mutable_misa": true},
    "F": {"supported": true, "mutable_misa": true, "fflags_dirty_policy": "Fflags_Dirty_Precise"},
    "V": {"support_level": "Full", "mutable_misa": true},
    "S": {"supported": true, "mutable_misa": true, "interrupts": {"software": {"supported": true}, "external": {"supported": true}, "timer": {"supported": true}}},
    "Zicsr": {"supported": true},
    "Zifencei": {"supported": true},
    "Zicclsm": {"supported": true},
    "Svbare": {"supported": true, "sfence_vma_illegal_if_svbare_only": true}
  }
}"""

    def test_strip_jsonc_preserves_urls(self) -> None:
        stripped = strip_jsonc_comments(self._sample_sail_template())
        parsed = json.loads(stripped)
        self.assertTrue(parsed["$schema"].startswith("https://"))

    def test_derive_sail_config_rv64i_and_misaligned_tagged_union(self) -> None:
        selections = load_selections()
        rv64i_cfg = derive_sail_config(self._sample_sail_template(), selections["rv64i"]["sail_overrides"])
        self.assertNotIn("$schema", rv64i_cfg)
        self.assertFalse(rv64i_cfg["extensions"]["M"]["supported"])
        self.assertEqual(rv64i_cfg["extensions"]["V"]["support_level"], "Disabled")
        self.assertEqual(rv64i_cfg["base"]["mstatus"]["fs_legal_states"], "ExtContext_Off")
        self.assertEqual(rv64i_cfg["base"]["mstatus"]["vs_legal_states"], "ExtContext_Off")
        self.assertEqual(rv64i_cfg["base"]["medeleg"]["delegatable_bits"]["value"], "0x0000_0000_0000_B3FF")
        self.assertEqual(rv64i_cfg["memory"]["misaligned"]["exceptions"]["load_store"], {"Some": "AlignmentException"})

        misalign_cfg = derive_sail_config(
            self._sample_sail_template(),
            selections["rva23-sys-misalign"]["sail_overrides"],
        )
        self.assertEqual(misalign_cfg["memory"]["misaligned"]["exceptions"]["load_store"], {"None": None})
        self.assertEqual(misalign_cfg["base"]["mstatus"]["fs_legal_states"], "ExtContext_FourState")
        self.assertEqual(misalign_cfg["base"]["mstatus"]["vs_legal_states"], "ExtContext_Off")

    def test_generate_selection_configs_writes_all_files(self) -> None:
        selections = load_selections()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            upstream = root / "upstream"
            sail_json = upstream / "config" / "sail" / "sail-rv64-max" / "sail.json"
            sail_json.parent.mkdir(parents=True)
            sail_json.write_text(self._sample_sail_template(), encoding="utf-8")

            cfg_dir = root / "config" / "rv64i"
            tc = generate_selection_configs(
                selections["rv64i"],
                cfg_dir,
                upstream,
                compiler_exe=Path("/opt/gcc/bin/riscv64-unknown-elf-gcc"),
                objdump_exe=Path("/opt/gcc/bin/riscv64-unknown-elf-objdump"),
                ref_model_exe=Path("/opt/sail/bin/sail_riscv_sim"),
            )
            self.assertTrue(tc.is_file())
            for fname in ("dut.yaml", "sail.json", "rvmodel_macros.h", "link.ld", "test_config.yaml"):
                self.assertTrue((cfg_dir / fname).is_file(), fname)
            udb = build_udb_config(selections["rv64i"])
            self.assertEqual(udb["name"], "rv64i")
            self.assertEqual(udb["params"]["MXLEN"], 64)

    def test_evaluate_report_fails_closed_on_expected_tests_and_test_dirs_mismatch(self) -> None:
        sel = {
            "name": "rva23-fp",
            "isa_profile": "rva23-scalar",
            "expected_tests": 40,
            "test_dirs": ["tests/rv64i/Zfa", "tests/rv64i/Zfhmin"],
        }
        good_res = {"elf": "rv64i/Zfa/Zfa-fleq.s-00.elf", "classification": "guest-pass", "reason": "ok"}
        corrupt = {"classification": "guest-fail", "reason": "exit 1"}

        # Count mismatch (discovered 1 != expected 40) must fail closed.
        rep = evaluate_report(
            selection=sel,
            act4_commit="0c9b3c90f4b0e0bd4c9c86bfb86422cdb3779fa2",
            sail_version="0.17.1",
            act_returncode=0,
            discovered=1,
            generated_elfs=["rv64i/Zfa/Zfa-fleq.s-00.elf"],
            results=[good_res],
            corrupt_control=corrupt,
            elapsed_s=0.1,
        )
        self.assertFalse(rep["success"])
        self.assertTrue(any("expected=40, discovered=1" in e for e in rep["errors"]), rep["errors"])

        # Out-of-scope ELF outside declared test_dirs must fail closed.
        sel_one = {**sel, "expected_tests": 1}
        bad_elf = "rv64i/I/I-add-00.elf"
        rep2 = evaluate_report(
            selection=sel_one,
            act4_commit="0c9b3c90f4b0e0bd4c9c86bfb86422cdb3779fa2",
            sail_version="0.17.1",
            act_returncode=0,
            discovered=1,
            generated_elfs=[bad_elf],
            results=[{"elf": bad_elf, "classification": "guest-pass", "reason": "ok"}],
            corrupt_control=corrupt,
            elapsed_s=0.1,
        )
        self.assertFalse(rep2["success"])
        self.assertTrue(any("outside declared test_dirs" in e for e in rep2["errors"]), rep2["errors"])


class ProvisionSafetyTests(unittest.TestCase):
    def _init_upstream_repo(self, upstream: Path) -> dict:
        upstream.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", str(upstream)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(upstream), "config", "user.name", "Test"], check=True)
        subprocess.run(["git", "-C", str(upstream), "config", "user.email", "test@example.com"], check=True)
        (upstream / ".gitignore").write_text(".venv\n__pycache__\n", encoding="utf-8")
        dep = upstream / "pyproject.toml"
        dep.write_text("name = 'act'\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(upstream), "add", "."], check=True)
        subprocess.run(["git", "-C", str(upstream), "commit", "-m", "init"], check=True, capture_output=True)
        head = subprocess.check_output(["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True).strip()
        return {
            "act4": {
                "repository": "https://example.invalid/act4.git",
                "commit": head,
                "dependency_files_sha256": {"pyproject.toml": sha256_file(dep)},
            }
        }

    def test_verify_upstream_rejects_untracked_and_modified_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            upstream = Path(tmp) / "upstream"
            pins = self._init_upstream_repo(upstream)

            # Gitignored virtualenv / cache dirs are allowed.
            (upstream / ".venv").mkdir()
            (upstream / ".venv" / "marker").write_text("ok", encoding="utf-8")
            verify_upstream(upstream, pins, allow_clone=False)

            # Untracked .S file must be rejected.
            rogue = upstream / "tests" / "rv64i" / "I" / "rogue.S"
            rogue.parent.mkdir(parents=True)
            rogue.write_text(".globl _start\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "dirty"):
                verify_upstream(upstream, pins, allow_clone=False)
            rogue.unlink()

            # Modified tracked file must also be rejected.
            (upstream / ".gitignore").write_text(".venv\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "dirty"):
                verify_upstream(upstream, pins, allow_clone=False)

    def test_ensure_tarball_tool_reextracts_when_pin_marker_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive_dir = root / "tools"
            dest_dir = archive_dir / "sail"
            archive_dir.mkdir(parents=True)
            archive_path = archive_dir / "tool.tar.gz"

            payload = b"#!/bin/sh\necho fresh\n"
            with tarfile.open(archive_path, "w:gz") as tf:
                info = tarfile.TarInfo("pkg/bin/tool_exe")
                info.size = len(payload)
                info.mode = 0o755
                tf.addfile(info, io.BytesIO(payload))
            expected_sha = sha256_file(archive_path)
            tool_spec = {"url": "https://example.invalid/tool.tar.gz", "sha256": expected_sha}

            # Existing binary without `.act4-pin-sha256` marker must trigger clean re-extraction.
            (dest_dir / "bin").mkdir(parents=True)
            (dest_dir / "bin" / "tool_exe").write_bytes(b"stale")
            (dest_dir / "stale.txt").write_text("stale", encoding="utf-8")

            ensure_tarball_tool(tool_spec, dest_dir, archive_dir, "bin/tool_exe", allow_download=False)
            self.assertFalse((dest_dir / "stale.txt").exists())
            self.assertEqual((dest_dir / "bin" / "tool_exe").read_bytes(), payload)
            self.assertEqual((dest_dir / ".act4-pin-sha256").read_text(encoding="utf-8").strip(), expected_sha)

    def test_rva23s64_act4_pmp_and_optional_svinval_svnapot_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            upstream = root / "upstream"
            sail_tpl = upstream / "config" / "sail" / "sail-rv64-max" / "sail.json"
            sail_tpl.parent.mkdir(parents=True)
            sail_tpl.write_text(ConfigGenerationTests()._sample_sail_template(), encoding="utf-8")

            # 1. Omitted pmp_entries on rva23s64 resolves to 16 in BOTH dut.yaml and sail.json;
            #    explicit pmp_entries=0 resolves to 0 in BOTH.
            base_sel = {
                "name": "rva23s64-test",
                "description": "rva23s64 selection",
                "isa_profile": "rva23s64",
                "include_priv_tests": True,
                "udb_extensions": [{"name": "I", "version": "= 2.1"}],
                "sail_overrides": {},
            }
            cfg_default = root / "cfg_default"
            generate_selection_configs(
                base_sel,
                cfg_default,
                upstream,
                compiler_exe=Path("/bin/true"),
                objdump_exe=Path("/bin/true"),
                ref_model_exe=Path("/bin/true"),
            )
            dut_default = json.loads((cfg_default / "dut.yaml").read_text(encoding="utf-8"))
            sail_default = json.loads((cfg_default / "sail.json").read_text(encoding="utf-8"))
            self.assertEqual(dut_default["params"]["NUM_PMP_ENTRIES"], 16)
            self.assertEqual(sail_default["memory"]["pmp"]["count"], 16)

            cfg_zero = root / "cfg_zero"
            generate_selection_configs(
                {**base_sel, "pmp_entries": 0},
                cfg_zero,
                upstream,
                compiler_exe=Path("/bin/true"),
                objdump_exe=Path("/bin/true"),
                ref_model_exe=Path("/bin/true"),
            )
            dut_zero = json.loads((cfg_zero / "dut.yaml").read_text(encoding="utf-8"))
            sail_zero = json.loads((cfg_zero / "sail.json").read_text(encoding="utf-8"))
            self.assertEqual(dut_zero["params"]["NUM_PMP_ENTRIES"], 0)
            self.assertEqual(sail_zero["memory"]["pmp"]["count"], 0)

            # 2. run_sim_elf preserves omitted vs True vs False for svinval/svnapot on rva23s64.
            sim_bin = root / "ruscv-sim"
            elf_path = root / "test.elf"
            sim_bin.write_bytes(b"")
            elf_path.write_bytes(b"")
            mock_proc = subprocess.CompletedProcess([], 0, _cli_stdout(), "")
            with mock.patch("accounting.subprocess.run", return_value=mock_proc):
                res_omitted = run_sim_elf(
                    sim_bin, elf_path, isa_profile="rva23s64", max_cycles=100, timeout_s=10
                )
                res_false = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23s64",
                    svinval=False,
                    svnapot=False,
                    max_cycles=100,
                    timeout_s=10,
                )
                res_true = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23s64",
                    svinval=True,
                    svnapot=True,
                    max_cycles=100,
                    timeout_s=10,
                )
            self.assertNotIn("--svinval", res_omitted["command"])
            self.assertNotIn("--svinval=false", res_omitted["command"])
            self.assertNotIn("--svnapot", res_omitted["command"])
            self.assertNotIn("--svnapot=false", res_omitted["command"])
            self.assertIn("--svinval=false", res_false["command"])
            self.assertIn("--svnapot=false", res_false["command"])
            self.assertIn("--svinval", res_true["command"])
            self.assertIn("--svnapot", res_true["command"])

    def test_hypervisor_selections_config_and_cli_flags(self) -> None:
        selections = load_selections()
        h_names = ("h-sv", "h-svinval", "h-svnapot", "h-svpbmt", "h-svadu")
        sample_tpl = ConfigGenerationTests()._sample_sail_template()
        for name in h_names:
            sel = selections[name]
            self.assertEqual(sel["isa_profile"], "rva23s64")
            self.assertEqual(sel["exclude"], [])
            udb = build_udb_config(sel)
            params = udb["params"]
            self.assertEqual(params["NUM_PMP_ENTRIES"], 16)
            self.assertEqual(params["VMID_WIDTH"], 14)
            self.assertEqual(params["NUM_EXTERNAL_GUEST_INTERRUPTS"], 0)
            self.assertFalse(params["MUTABLE_MISA_H"])
            self.assertTrue(params["SV39X4_TRANSLATION"])
            self.assertTrue(params["SV48X4_TRANSLATION"])
            self.assertTrue(params["SV57X4_TRANSLATION"])
            self.assertTrue(params["MEDELEG_DELEGATABLE"][20])
            self.assertTrue(params["MEDELEG_DELEGATABLE"][23])
            for bit in (1, 2, 5, 6, 9, 10, 13):
                self.assertTrue(params["MIDELEG_DELEGATABLE"][bit], f"{name}: mideleg[{bit}]")
            self.assertFalse(params["MIDELEG_DELEGATABLE"][12])
            self.assertEqual(params["HCOUNTENABLE_EN"], [True] * 32)
            self.assertEqual(params["MCOUNTENABLE_EN"], [True] * 32)
            self.assertEqual(params["SCOUNTENABLE_EN"], [True] * 32)
            self.assertEqual(params["HPM_COUNTER_EN"], [False] * 3 + [True] * 29)
            self.assertEqual(params["COUNTINHIBIT_EN"], [True, False, True] + [True] * 29)
            self.assertTrue(params["TIME_CSR_IMPLEMENTED"])
            self.assertEqual(params["HPM_COUNTER3_WIDTH"], 64)
            self.assertEqual(params["HPM_COUNTER31_WIDTH"], 64)
            self.assertEqual(params["HPM_EVENTS"], [0, 1])
            self.assertEqual(params["MSTATEEN_ENVCFG_TYPE"], "rw")
            self.assertEqual(params["HSTATEEN_ENVCFG_TYPE"], "rw")

            sail_cfg = derive_sail_config(sample_tpl, sel["sail_overrides"], pmp_entries=16)
            self.assertEqual(sail_cfg["base"]["medeleg"]["delegatable_bits"]["value"], "0x0000_0000_00F0_B7FF")
            self.assertEqual(sail_cfg["base"]["mideleg"]["delegatable_bits"]["value"], "0x0000_0000_0000_2222")
            self.assertEqual(sail_cfg["memory"]["vmidlen"], 14)
            self.assertEqual(sail_cfg["memory"]["pmp"]["count"], 16)
            self.assertTrue(sail_cfg["extensions"]["H"]["supported"])
            self.assertTrue(sail_cfg["extensions"]["Sscofpmf"]["supported"])
            self.assertTrue(sail_cfg["extensions"]["Zicntr"]["supported"])
            self.assertTrue(sail_cfg["extensions"]["Zihpm"]["supported"])
            self.assertTrue(sail_cfg["extensions"]["Sscounterenw"]["supported"])
            self.assertTrue(sail_cfg["extensions"]["Shcounterenw"]["supported"])
            self.assertFalse(sail_cfg["extensions"]["H"]["mutable_misa"])
            self.assertEqual(sail_cfg["extensions"]["H"]["geilen"], 0)
            self.assertTrue(sail_cfg["extensions"]["H"]["hgatp_modes"]["Sv57x4"])
            self.assertTrue(sail_cfg["extensions"]["H"]["vsatp_modes"]["Sv57"])
            self.assertFalse(sail_cfg["extensions"]["H"]["transformed_instruction"]["load_guest_page_fault"])
            self.assertEqual(
                sail_cfg["extensions"]["Stateen"]["mstateen0"]["ENVCFG"],
                "CSRBit_Writable",
            )
            self.assertEqual(
                sail_cfg["extensions"]["Stateen"]["mstateen0"]["CONTEXT"],
                "CSRBit_ReadOnlyZero",
            )
            self.assertEqual(
                sail_cfg["extensions"]["Stateen"]["hstateen0"]["ENVCFG"],
                "CSRBit_Writable",
            )

        # Minimal H without Zicntr/Zihpm/Sscofpmf keeps UDB-compliant zero masks.
        minimal_h_sel = {
            "name": "minimal-h",
            "description": "Minimal H without counters",
            "isa_profile": "rva23s64",
            "udb_extensions": [
                {"name": "I", "version": "= 2.1"},
                {"name": "S", "version": "= 1.13.0"},
                {"name": "H", "version": "= 1.0.0"},
            ],
            "udb_params": {},
            "sail_overrides": {"extensions": {"S": {"supported": True}, "H": {"supported": True}}},
        }
        min_h_udb = build_udb_config(minimal_h_sel)
        self.assertEqual(min_h_udb["params"]["HCOUNTENABLE_EN"], [False] * 32)
        self.assertFalse(min_h_udb["params"]["MIDELEG_DELEGATABLE"][13])
        min_h_sail = derive_sail_config(sample_tpl, minimal_h_sel["sail_overrides"], pmp_entries=16)
        self.assertEqual(min_h_sail["base"]["mideleg"]["delegatable_bits"]["value"], "0x0000_0000_0000_0222")

        # H with Zicntr only (no Zihpm) enables HCOUNTENABLE_EN[0:2] only.
        zicntr_h_sel = {
            **minimal_h_sel,
            "udb_extensions": minimal_h_sel["udb_extensions"] + [{"name": "Zicntr", "version": "= 2.0"}],
        }
        zicntr_h_udb = build_udb_config(zicntr_h_sel)
        self.assertEqual(zicntr_h_udb["params"]["HCOUNTENABLE_EN"], [True, True, True] + [False] * 29)

        # Non-H selections must keep non-H medeleg/mideleg and omit H UDB params.
        svade_udb = build_udb_config(selections["svade"])
        self.assertNotIn("VMID_WIDTH", svade_udb["params"])
        self.assertNotIn("HCOUNTENABLE_EN", svade_udb["params"])
        self.assertFalse(svade_udb["params"]["MIDELEG_DELEGATABLE"][13])
        svade_sail = derive_sail_config(sample_tpl, selections["svade"]["sail_overrides"], pmp_entries=0)
        self.assertEqual(svade_sail["base"]["medeleg"]["delegatable_bits"]["value"], "0x0000_0000_0000_B3FF")

        # Smstateen without H must keep mstateen1..3 / hstateen0.ENVCFG read-only zero.
        no_h_stateen_sel = {
            "name": "smstateen-no-h",
            "description": "Smstateen without H",
            "isa_profile": "rva23-scalar",
            "udb_extensions": [
                {"name": "I", "version": "= 2.1"},
                {"name": "Smstateen", "version": "= 1.0.0"},
                {"name": "Ssstateen", "version": "= 1.0.0"},
            ],
            "udb_params": {},
            "sail_overrides": {
                "extensions": {
                    "Stateen": {
                        "Smstateen": {"supported": True},
                        "Ssstateen": {"supported": True},
                    }
                }
            },
        }
        no_h_udb = build_udb_config(no_h_stateen_sel)
        self.assertEqual(no_h_udb["params"]["MSTATEEN1_SE1_TYPE"], "read-only-0")
        self.assertEqual(no_h_udb["params"]["MSTATEEN2_SE2_TYPE"], "read-only-0")
        self.assertEqual(no_h_udb["params"]["MSTATEEN3_SE3_TYPE"], "read-only-0")
        self.assertNotIn("HSTATEEN_ENVCFG_TYPE", no_h_udb["params"])
        no_h_sail = derive_sail_config(sample_tpl, no_h_stateen_sel["sail_overrides"], pmp_entries=0)
        self.assertEqual(no_h_sail["extensions"]["Stateen"]["mstateen1"]["SE1"], "CSRBit_ReadOnlyZero")
        self.assertEqual(no_h_sail["extensions"]["Stateen"]["hstateen0"]["ENVCFG"], "CSRBit_ReadOnlyZero")

        # run_sim_elf passes explicit svade/svadu/hypervisor flags only when set.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sim_bin = root / "ruscv-sim"
            elf_path = root / "test.elf"
            sim_bin.write_bytes(b"")
            elf_path.write_bytes(b"")
            mock_proc = subprocess.CompletedProcess([], 0, _cli_stdout(), "")
            with mock.patch("accounting.subprocess.run", return_value=mock_proc):
                res_default = run_sim_elf(
                    sim_bin, elf_path, isa_profile="rva23s64", max_cycles=100, timeout_s=10
                )
                res_explicit = run_sim_elf(
                    sim_bin,
                    elf_path,
                    isa_profile="rva23s64",
                    svade=False,
                    svadu=True,
                    hypervisor=True,
                    max_cycles=100,
                    timeout_s=10,
                )
            self.assertNotIn("--svade=true", res_default["command"])
            self.assertNotIn("--svadu=true", res_default["command"])
            self.assertNotIn("--hypervisor=true", res_default["command"])
            self.assertIn("--svade=false", res_explicit["command"])
            self.assertIn("--svadu=true", res_explicit["command"])
            self.assertIn("--hypervisor=true", res_explicit["command"])


if __name__ == "__main__":
    unittest.main()
