import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import run_priv_m4a_sail_diff as m4a
import run_rvv_sail_diff as rvv


class PrivM4ASailDiffTests(unittest.TestCase):
    def _make_fake_m4a_env(
        self,
        root: Path,
        *,
        create_sim: bool = True,
        stale_report_text: str | None = None,
    ) -> tuple[dict[str, Path], Path, Path | None]:
        stale_report: Path | None = None
        if stale_report_text is not None:
            out_dir = root / "diff_m4a"
            out_dir.mkdir(parents=True, exist_ok=True)
            stale_report = out_dir / "report.json"
            stale_report.write_text(stale_report_text, encoding="utf-8")
        sail_bin = root / "tools/sail/bin/sail_riscv_sim"
        gcc_bin = root / "tools/gcc/bin/riscv64-unknown-elf-gcc"
        sail_bin.parent.mkdir(parents=True, exist_ok=True)
        gcc_bin.parent.mkdir(parents=True, exist_ok=True)
        sail_bin.write_text("", encoding="utf-8")
        gcc_bin.write_text("", encoding="utf-8")
        sim_bin = root / "sim"
        if create_sim:
            sim_bin.write_text("", encoding="utf-8")
        paths = {
            "workdir": root,
            "sail_bin": sail_bin.parent,
            "gcc_bin": gcc_bin.parent,
        }
        return paths, sim_bin, stale_report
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

            m4a.run_ruscv_signature(
                Path("/tmp/sim"),
                Path("/tmp/test.elf"),
                Path("/tmp/out.sig"),
                hypervisor=True,
                pointer_masking=True,
            )
            with_pm_cmd = run_cmd.call_args.args[0]
            self.assertIn("--pointer-masking=true", with_pm_cmd)

    def test_run_command_passes_explicit_timeout(self) -> None:
        with mock.patch("subprocess.run") as sub_run:
            sub_run.return_value = mock.Mock(returncode=0, stdout="", stderr="")
            m4a.run_command(["echo", "ok"], timeout_s=42)
            self.assertEqual(sub_run.call_args.kwargs["timeout"], 42)

    def test_evaluate_negative_control_rejects_noprogress_and_accepts_guest_fail(self) -> None:
        fake_sig = Path("/nonexistent/sig")
        ok, reason = m4a.evaluate_negative_control(
            {
                "classification": "guest-fail",
                "reason": "guest-fail",
                "execution_result": {"status": "FAILED", "cycles": 12, "error": None},
            },
            fake_sig,
            fake_sig,
        )
        self.assertTrue(ok)
        self.assertEqual(reason, "guest-fail")

        ok_np, reason_np = m4a.evaluate_negative_control(
            {
                "classification": "simulator-error",
                "reason": "simulator-error:NoProgress",
                "execution_result": {"status": "FAILED", "cycles": 1455, "error": "NoProgress"},
            },
            fake_sig,
            fake_sig,
        )
        self.assertFalse(ok_np)
        self.assertIn("NoProgress", reason_np)

        ok_err, _ = m4a.evaluate_negative_control(
            {
                "classification": "simulator-error",
                "reason": "simulator-stderr",
                "execution_result": None,
            },
            fake_sig,
            fake_sig,
        )
        self.assertFalse(ok_err)

    def test_compare_signatures_rejects_empty_malformed_and_truncated(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            a = d / "a.sig"
            b = d / "b.sig"

            # Empty files must be rejected.
            a.write_text("", encoding="utf-8")
            b.write_text("", encoding="utf-8")
            self.assertEqual(m4a.compare_signatures(a, b), (False, 0))

            # Truncated identical files must be rejected when expected_words is enforced.
            a.write_text("0000000000000001\n", encoding="utf-8")
            b.write_text("0000000000000001\n", encoding="utf-8")
            self.assertEqual(m4a.compare_signatures(a, b, expected_words=10), (False, 1))
            self.assertEqual(m4a.compare_signatures(a, b, expected_words=1), (True, None))

            # Malformed non-hex / wrong-width lines must be rejected.
            a.write_text("not_a_hex_word!!\n", encoding="utf-8")
            b.write_text("not_a_hex_word!!\n", encoding="utf-8")
            self.assertEqual(m4a.compare_signatures(a, b, expected_words=1), (False, 0))

    def test_evaluate_negative_control_rejects_malformed_guest_pass_signatures(self) -> None:
        import tempfile

        guest_pass = {
            "classification": "guest-pass",
            "reason": "guest-pass",
            "execution_result": {"status": "SUCCESS", "cycles": 50, "error": None},
        }
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            ref = d / "ref.sig"
            neg = d / "neg.sig"
            ref.write_text("0000000000000001\n0000000000000002\n", encoding="utf-8")

            # Empty negative signature must be rejected (not accepted as mismatch).
            neg.write_text("", encoding="utf-8")
            ok, _ = m4a.evaluate_negative_control(guest_pass, ref, neg, expected_words=2)
            self.assertFalse(ok)

            # Truncated negative signature must be rejected.
            neg.write_text("0000000000000009\n", encoding="utf-8")
            ok, _ = m4a.evaluate_negative_control(guest_pass, ref, neg, expected_words=2)
            self.assertFalse(ok)

            # Malformed negative signature must be rejected.
            neg.write_text("zzzzzzzzzzzzzzzz\n0000000000000002\n", encoding="utf-8")
            ok, _ = m4a.evaluate_negative_control(guest_pass, ref, neg, expected_words=2)
            self.assertFalse(ok)

            # Well-formed, full-length diverging signature must be accepted.
            neg.write_text("0000000000000009\n0000000000000002\n", encoding="utf-8")
            ok, reason = m4a.evaluate_negative_control(guest_pass, ref, neg, expected_words=2)
            self.assertTrue(ok)
            self.assertEqual(reason, "signature-mismatch")

            # Formatting-only differences (uppercase hex or CRLF) must NOT count as divergence.
            ref.write_bytes(b"00000000000000ab\n00000000000000cd\n")
            neg.write_bytes(b"00000000000000AB\r\n00000000000000CD\r\n")
            ok, _ = m4a.evaluate_negative_control(guest_pass, ref, neg, expected_words=2)
            self.assertFalse(ok)

    def test_compare_signatures_rejects_missing_file_after_unlink(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            ref = d / "sail.sig"
            sim = d / "ruscv.sig"
            ref.write_text("0000000000000001\n", encoding="utf-8")
            sim.write_text("0000000000000001\n", encoding="utf-8")
            sim.unlink(missing_ok=True)
            self.assertEqual(m4a.compare_signatures(ref, sim, expected_words=1), (False, 0))

    def test_failed_rerun_removes_stale_report_and_raises_assertion_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths, sim_bin, stale_report = self._make_fake_m4a_env(
                root, stale_report_text='{"exact_match": true}'
            )
            assert stale_report is not None

            def fake_sail(_sail: Path, _cfg: Path, _elf: Path, sig: Path) -> None:
                sig.write_text("0000000000000001\n" * m4a.EXPECTED_M4A_SIGNATURE_WORDS, encoding="utf-8")

            fake_ok = mock.Mock(
                returncode=0,
                stdout=(
                    "========== Execution Result ==========\n"
                    "Exit Code:  0\n"
                    "Cycles:     10\n"
                    "Final PC:   0x0000000080000000\n"
                    "Status:     SUCCESS\n"
                    "=====================================\n"
                ),
                stderr="",
            )

            def fake_run_command(cmd: list[str], **_kwargs: object) -> mock.Mock:
                if "--version" in cmd:
                    return mock.Mock(returncode=0, stdout="0.17.1\n", stderr="")
                return mock.Mock(returncode=0, stdout="{}", stderr="")

            with (
                mock.patch.object(
                    m4a, "load_pins", return_value={"sail": {"version": "0.17.1"}}
                ),
                mock.patch.object(m4a, "provision_all", return_value=paths),
                mock.patch.object(m4a, "run_command", side_effect=fake_run_command),
                mock.patch.object(m4a, "derive_priv_m4a_sail_config", return_value={}),
                mock.patch.object(m4a, "compile_guest"),
                mock.patch.object(m4a, "run_sail_signature", side_effect=fake_sail),
                mock.patch.object(m4a, "run_ruscv_signature", return_value=fake_ok),
            ):
                with self.assertRaises(AssertionError):
                    m4a.run_m4a_diff(root, sim_bin, skip_provision=True)
            self.assertFalse(stale_report.exists())

    def test_sail_version_mismatch_fails_before_compile_without_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths, sim_bin, stale_report = self._make_fake_m4a_env(
                root, stale_report_text='{"exact_match": true}'
            )
            assert stale_report is not None
            compile_mock = mock.Mock()
            with (
                mock.patch.object(
                    m4a, "load_pins", return_value={"sail": {"version": "0.17.1"}}
                ),
                mock.patch.object(m4a, "provision_all", return_value=paths),
                mock.patch.object(
                    m4a,
                    "run_command",
                    return_value=mock.Mock(returncode=0, stdout="0.17.0\n", stderr=""),
                ),
                mock.patch.object(m4a, "compile_guest", compile_mock),
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    m4a.run_m4a_diff(root, sim_bin, skip_provision=True)
            self.assertIn("Sail version mismatch", str(ctx.exception))
            compile_mock.assert_not_called()
            self.assertFalse(stale_report.exists())

    def test_early_missing_sim_removes_stale_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths, _sim_bin, stale_report = self._make_fake_m4a_env(
                root, create_sim=False, stale_report_text='{"exact_match": true}'
            )
            assert stale_report is not None
            with (
                mock.patch.object(m4a, "load_pins"),
                mock.patch.object(m4a, "provision_all", return_value=paths),
            ):
                with self.assertRaises(FileNotFoundError):
                    m4a.run_m4a_diff(root, root / "missing-sim", skip_provision=True)
            self.assertFalse(stale_report.exists())

    def test_rvv_compare_signatures_rejects_identical_malformed_hex(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            sail_sig = d / "sail.sig"
            dut_sig = d / "dut.sig"
            bad = "not_a_hex_word!!\n"
            sail_sig.write_text(bad, encoding="ascii")
            dut_sig.write_text(bad, encoding="ascii")
            res = rvv.compare_signatures(sail_sig, dut_sig, granularity=8)
            self.assertFalse(res["matched"])
            self.assertIn("malformed", res["reason"])

    def test_compare_signatures_requires_byte_for_byte_equality(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            ref = d / "sail.sig"
            sim = d / "ruscv.sig"
            ref.write_bytes(b"00000000000000ab\n00000000000000cd\n")

            # Identical bytes pass.
            sim.write_bytes(b"00000000000000ab\n00000000000000cd\n")
            self.assertEqual(m4a.compare_signatures(ref, sim, expected_words=2), (True, None))

            # Uppercase hex is not byte-identical and must fail.
            sim.write_bytes(b"00000000000000AB\n00000000000000cd\n")
            self.assertEqual(m4a.compare_signatures(ref, sim, expected_words=2), (False, 0))

            # CRLF line endings are not byte-identical and must fail.
            sim.write_bytes(b"00000000000000ab\r\n00000000000000cd\r\n")
            self.assertEqual(m4a.compare_signatures(ref, sim, expected_words=2), (False, 0))

    def test_negative_control_retry_rejects_signal_and_non_one_exit_code(self) -> None:
        for bad_rc in (-15, 2):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                paths, sim_bin, _stale = self._make_fake_m4a_env(root)

                def fake_run_command(cmd: list[str], **_kwargs: object) -> mock.Mock:
                    if "--version" in cmd:
                        return mock.Mock(returncode=0, stdout="0.17.1\n", stderr="")
                    return mock.Mock(returncode=0, stdout="{}", stderr="")

                def fake_sail(_sail: Path, _cfg: Path, _elf: Path, sig: Path) -> None:
                    sig.write_text(
                        "0000000000000001\n" * m4a.EXPECTED_M4A_SIGNATURE_WORDS,
                        encoding="utf-8",
                    )

                ruscv_calls: list[tuple[bool, Path | None]] = []

                def fake_ruscv(
                    _sim: Path,
                    _elf: Path,
                    sig_path: Path | None,
                    *,
                    hypervisor: bool = True,
                    **_kwargs: object,
                ) -> mock.Mock:
                    ruscv_calls.append((hypervisor, sig_path))
                    if hypervisor:
                        assert sig_path is not None
                        sig_path.write_text(
                            "0000000000000001\n" * m4a.EXPECTED_M4A_SIGNATURE_WORDS,
                            encoding="utf-8",
                        )
                        return mock.Mock(
                            returncode=0,
                            stdout=(
                                "========== Execution Result ==========\n"
                                "Exit Code:  0\n"
                                "Cycles:     10\n"
                                "Final PC:   0x0000000080000000\n"
                                "Status:     SUCCESS\n"
                                "=====================================\n"
                            ),
                            stderr="",
                        )
                    return mock.Mock(
                        returncode=bad_rc,
                        stdout="",
                        stderr="Error: --signature requested, but no signature data was produced\n",
                    )

                with (
                    mock.patch.object(
                        m4a, "load_pins", return_value={"sail": {"version": "0.17.1"}}
                    ),
                    mock.patch.object(m4a, "provision_all", return_value=paths),
                    mock.patch.object(m4a, "run_command", side_effect=fake_run_command),
                    mock.patch.object(m4a, "derive_priv_m4a_sail_config", return_value={}),
                    mock.patch.object(m4a, "compile_guest"),
                    mock.patch.object(m4a, "run_sail_signature", side_effect=fake_sail),
                    mock.patch.object(m4a, "run_ruscv_signature", side_effect=fake_ruscv),
                ):
                    with self.assertRaises(AssertionError):
                        m4a.run_m4a_diff(root, sim_bin, skip_provision=True)
                # Must NOT retry negative control when exit code != 1 (only 1 pos + 1 neg call).
                self.assertEqual(len(ruscv_calls), 2)
                self.assertFalse((root / "diff_m4a" / "report.json").exists())

    def test_hupmm_negative_control_retries_without_signature_on_no_data(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths, sim_bin, _stale = self._make_fake_m4a_env(root)

            def fake_run_command(cmd: list[str], **_kwargs: object) -> mock.Mock:
                if "--version" in cmd:
                    return mock.Mock(returncode=0, stdout="0.17.1\n", stderr="")
                return mock.Mock(returncode=0, stdout="{}", stderr="")

            def fake_sail(_sail: Path, _cfg: Path, elf: Path, sig: Path) -> None:
                words = (
                    m4a.EXPECTED_HUPMM_SIGNATURE_WORDS
                    if "hupmm" in str(elf)
                    else m4a.EXPECTED_M4A_SIGNATURE_WORDS
                )
                sig.write_text("0000000000000001\n" * words, encoding="utf-8")

            hupmm_neg_sigs: list[Path | None] = []

            def fake_ruscv(
                _sim: Path,
                elf: Path,
                sig_path: Path | None,
                *,
                hypervisor: bool = True,
                pointer_masking: bool = False,
                **_kwargs: object,
            ) -> mock.Mock:
                pass_out = (
                    "========== Execution Result ==========\n"
                    "Exit Code:  0\nCycles:     10\n"
                    "Final PC:   0x0000000080000000\nStatus:     SUCCESS\n"
                    "=====================================\n"
                )
                fail_out = (
                    "========== Execution Result ==========\n"
                    "Exit Code:  1\nCycles:     10\n"
                    "Final PC:   0x0000000080000000\nStatus:     FAILED\n"
                    "=====================================\n"
                )
                if "hupmm" in str(elf) and not pointer_masking:
                    hupmm_neg_sigs.append(sig_path)
                    if sig_path is not None:
                        return mock.Mock(
                            returncode=1,
                            stdout="",
                            stderr="Error: --signature requested, but no signature data was produced\n",
                        )
                    return mock.Mock(returncode=1, stdout=fail_out, stderr="")
                if not hypervisor:
                    return mock.Mock(returncode=1, stdout=fail_out, stderr="")
                assert sig_path is not None
                words = (
                    m4a.EXPECTED_HUPMM_SIGNATURE_WORDS
                    if "hupmm" in str(elf)
                    else m4a.EXPECTED_M4A_SIGNATURE_WORDS
                )
                sig_path.write_text("0000000000000001\n" * words, encoding="utf-8")
                return mock.Mock(returncode=0, stdout=pass_out, stderr="")

            with (
                mock.patch.object(
                    m4a, "load_pins", return_value={"sail": {"version": "0.17.1"}}
                ),
                mock.patch.object(m4a, "provision_all", return_value=paths),
                mock.patch.object(m4a, "run_command", side_effect=fake_run_command),
                mock.patch.object(m4a, "derive_priv_m4a_sail_config", return_value={}),
                mock.patch.object(m4a, "compile_guest"),
                mock.patch.object(m4a, "run_sail_signature", side_effect=fake_sail),
                mock.patch.object(m4a, "run_ruscv_signature", side_effect=fake_ruscv),
            ):
                report = m4a.run_m4a_diff(root, sim_bin, skip_provision=True)
            self.assertEqual(len(hupmm_neg_sigs), 2)
            self.assertIsNotNone(hupmm_neg_sigs[0])
            self.assertIsNone(hupmm_neg_sigs[1])
            self.assertEqual(report["hupmm_negative_control"], "guest-fail")

    def test_compile_guest_unlinks_stale_elf_and_rejects_no_output(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            elf = d / "guest.elf"
            elf.write_bytes(b"stale-elf-bytes")
            with mock.patch.object(
                m4a,
                "run_command",
                return_value=mock.Mock(returncode=0, stdout="", stderr=""),
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    m4a.compile_guest(d / "gcc", d / "guest.S", elf)
            self.assertIn("produced no output ELF", str(ctx.exception))
            self.assertFalse(elf.exists())


if __name__ == "__main__":
    unittest.main()
