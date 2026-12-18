"""Fail-closed CLI classification, corrupt-ELF control, and ACT4 accounting."""
from __future__ import annotations

import hashlib
import re
import struct
import subprocess
from pathlib import Path

HEADER = "========== Execution Result =========="
FOOTER = "====================================="
FAILURE = "simulator-or-runner-failure"


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_path(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def classify_cli_output(
    stdout: str,
    stderr: str,
    returncode: int | None,
    *,
    timed_out: bool = False,
    max_cycles: int = 1_000_000,
) -> dict:
    """Classify `ruscv-sim run` output fail-closed."""

    def reject(reason: str, result: dict | None = None) -> dict:
        return {"classification": FAILURE, "reason": reason, "execution_result": result}

    if timed_out:
        return reject("host-timeout")
    if returncode is None or returncode < 0:
        return reject("missing-returncode-or-process-signal")
    if stderr:
        return reject("simulator-stderr")

    lines = stdout.splitlines()
    if lines.count(HEADER) != 1 or lines.count(FOOTER) != 1:
        return reject("missing-or-duplicate-result-block")
    start, end = lines.index(HEADER), lines.index(FOOTER)
    if end <= start or any(line.strip() for line in lines[end + 1 :]):
        return reject("unterminated-or-nonterminal-result-block")

    match = re.fullmatch(
        r"Exit Code:  (0|[1-9][0-9]*)\n"
        r"Cycles:     (0|[1-9][0-9]*)\n"
        r"Final PC:   (0x[0-9a-f]{16})\n"
        r"Status:     (SUCCESS|FAILED|TIMEOUT)"
        r"(?:\nError:      ([^\n]+))?"
        r"(?:\nSignature:  (0x[0-9a-f]{16}) \((0|[1-9][0-9]*) bytes\))?",
        "\n".join(lines[start + 1 : end]),
    )
    if match is None:
        return reject("malformed-or-incomplete-result-fields")

    code_s, cycles_s, pc, status, error, _sig, size_s = match.groups()
    if len(code_s) > 10 or len(cycles_s) > 20 or (size_s and len(size_s) > 20):
        return reject("numeric-field-out-of-range")

    code, cycles = int(code_s), int(cycles_s)
    result = {
        "exit_code": code,
        "cycles": cycles,
        "final_pc": pc,
        "status": status,
        "error": error,
    }
    if code > 0xFFFFFFFF or cycles > 0xFFFFFFFFFFFFFFFF or cycles > max_cycles:
        return reject("numeric-field-out-of-range", result)
    if size_s and int(size_s) > 0xFFFFFFFFFFFFFFFF:
        return reject("numeric-field-out-of-range", result)
    if returncode != (code & 0xFF):
        return reject("exit-code-returncode-mismatch", result)
    if status == "TIMEOUT":
        return reject("cycle-timeout", result)
    if (status == "SUCCESS") != (code == 0):
        return reject("status-exit-code-mismatch", result)
    if error is not None:
        return reject("simulator-error", result)
    if status == "FAILED" and returncode == 0:
        return reject("guest-failure-with-zero-process-status", result)

    return {
        "classification": "guest-pass" if code == 0 else "guest-fail",
        "reason": None,
        "execution_result": result,
    }


def va_to_elf_file_offset(elf_bytes: bytes, va: int) -> int:
    """Translate a virtual address to an ELF64 little-endian PT_LOAD file offset."""
    if len(elf_bytes) < 64 or elf_bytes[:6] != b"\x7fELF\x02\x01":
        raise ValueError("Expected 64-bit little-endian ELF")
    phoff = struct.unpack_from("<Q", elf_bytes, 32)[0]
    phsize, phnum = struct.unpack_from("<HH", elf_bytes, 54)
    if phsize < 56 or phoff + phsize * phnum > len(elf_bytes):
        raise ValueError("Invalid ELF64 program header table")

    matches: list[int] = []
    for idx in range(phnum):
        kind, _flags, offset, vaddr, _paddr, filesz, _memsz, _align = struct.unpack_from(
            "<IIQQQQQQ", elf_bytes, phoff + idx * phsize
        )
        if kind == 1 and vaddr <= va < vaddr + filesz:
            file_offset = offset + (va - vaddr)
            if file_offset >= len(elf_bytes):
                raise ValueError(f"Translated offset {file_offset} exceeds ELF size {len(elf_bytes)}")
            matches.append(file_offset)

    if len(matches) != 1:
        raise ValueError(f"Expected 1 PT_LOAD segment for VA {hex(va)}, found {len(matches)}")
    return matches[0]


def _read_symbols(elf_path: Path, nm_exe: Path | str) -> dict[str, int]:
    output = subprocess.check_output(
        [str(nm_exe), "--special-syms", "-n", str(elf_path)],
        text=True,
        timeout=15,
    )
    symbols: dict[str, int] = {}
    for match in re.finditer(r"^([0-9a-fA-F]+)\s+\w\s+(\S+)$", output, re.M):
        symbols[match.group(2)] = int(match.group(1), 16)
    return symbols


def find_symbol_va(elf_path: Path, nm_exe: Path | str, symbol: str = "signature_base") -> int:
    symbols = _read_symbols(elf_path, nm_exe)
    if symbol not in symbols:
        raise ValueError(f"Missing symbol {symbol!r} in {elf_path}")
    return symbols[symbol]


def _read_u64_at_va(elf_bytes: bytes, va: int) -> int | None:
    try:
        start_off = va_to_elf_file_offset(elf_bytes, va)
        end_off = va_to_elf_file_offset(elf_bytes, va + 7)
    except ValueError:
        return None
    if end_off != start_off + 7 or start_off + 8 > len(elf_bytes):
        return None
    return struct.unpack_from("<Q", elf_bytes, start_off)[0]


def create_corrupt_elf(
    src_elf: Path,
    dst_elf: Path,
    nm_exe: Path | str,
    *,
    va_offset: int = 8,
    bit_mask: int = 1,
) -> dict:
    """Create a 1-bit mutated control ELF inside the checked signature region.

    Targets `signature_base + va_offset` when the ELF has regular signature
    entries beyond `va_offset`. For trap-only privileged tests whose checked
    regular signature ends at or before `va_offset` (`final_sig_offset <= va_offset`),
    falls back to the first checked trap signature word at `trap_sigptr` (or to
    the checked boot canary at `signature_base` / `final_sig_offset` when no trap
    signature entries exist).
    """
    symbols = _read_symbols(src_elf, nm_exe)
    if "signature_base" not in symbols:
        raise ValueError(f"Missing symbol 'signature_base' in {src_elf}")
    data = bytearray(src_elf.read_bytes())
    raw = bytes(data)

    target_va = symbols["signature_base"] + va_offset
    final_sig_va = symbols.get("final_sig_offset")
    regular_sig_bytes = _read_u64_at_va(raw, final_sig_va) if final_sig_va is not None else None
    if regular_sig_bytes is not None and regular_sig_bytes <= va_offset:
        trap_sig_va = symbols.get("trap_sigptr")
        final_trap_va = symbols.get("final_trap_sig_offset")
        trap_sig_bytes = _read_u64_at_va(raw, final_trap_va) if final_trap_va is not None else None
        if trap_sig_va is not None and (trap_sig_bytes is None or trap_sig_bytes > 0):
            target_va = trap_sig_va
        elif regular_sig_bytes > 0:
            target_va = symbols["signature_base"]
        else:
            target_va = final_sig_va

    file_offset = va_to_elf_file_offset(raw, target_va)
    before = data[file_offset]
    data[file_offset] ^= bit_mask
    after = data[file_offset]
    dst_elf.parent.mkdir(parents=True, exist_ok=True)
    dst_elf.write_bytes(data)
    return {
        "source_elf": str(src_elf),
        "corrupt_elf": str(dst_elf),
        "address": hex(target_va),
        "file_offset": file_offset,
        "before": before,
        "after": after,
        "sha256": sha256_bytes(bytes(data)),
    }


def run_sim_elf(
    sim_bin: Path,
    elf_path: Path,
    *,
    isa_profile: str,
    max_paging: str | None = None,
    pmp_entries: int | None = None,
    svinval: bool | None = None,
    svnapot: bool | None = None,
    svade: bool | None = None,
    svadu: bool | None = None,
    hypervisor: bool | None = None,
    max_cycles: int,
    timeout_s: int,
    diag_prefix: Path | None = None,
) -> dict:
    command = [
        str(sim_bin.resolve()),
        "run",
        str(elf_path.resolve()),
        "--isa",
        isa_profile,
        "--max-cycles",
        str(max_cycles),
    ]
    if max_paging is not None:
        command.extend(["--max-paging", max_paging])
    if pmp_entries is not None:
        command.extend(["--pmp-entries", str(pmp_entries)])
    if svinval is True:
        command.append("--svinval")
    elif svinval is False and isa_profile == "rva23s64":
        command.append("--svinval=false")
    if svnapot is True:
        command.append("--svnapot")
    elif svnapot is False and isa_profile == "rva23s64":
        command.append("--svnapot=false")
    if svade is not None:
        command.append(f"--svade={str(svade).lower()}")
    if svadu is not None:
        command.append(f"--svadu={str(svadu).lower()}")
    if hypervisor is not None:
        command.append(f"--hypervisor={str(hypervisor).lower()}")
    timed_out = False
    try:
        completed = subprocess.run(command, capture_output=True, text=True, timeout=timeout_s)
        stdout, stderr, rc = completed.stdout, completed.stderr, completed.returncode
    except subprocess.TimeoutExpired as error:
        stdout = error.stdout.decode(errors="replace") if isinstance(error.stdout, bytes) else (error.stdout or "")
        stderr = error.stderr.decode(errors="replace") if isinstance(error.stderr, bytes) else (error.stderr or "")
        rc = None
        timed_out = True
    except OSError as error:
        stdout, stderr, rc = "", str(error), None

    if diag_prefix is not None:
        diag_prefix.parent.mkdir(parents=True, exist_ok=True)
        Path(f"{diag_prefix}.stdout.txt").write_text(stdout, encoding="utf-8")
        Path(f"{diag_prefix}.stderr.txt").write_text(stderr, encoding="utf-8")

    outcome = classify_cli_output(stdout, stderr, rc, timed_out=timed_out, max_cycles=max_cycles)
    return {
        "command": command,
        "returncode": rc,
        "max_cycles": max_cycles,
        "host_timeout_s": timeout_s,
        "sha256": sha256_path(elf_path) if elf_path.is_file() else None,
        **outcome,
    }


def parse_test_list_md(test_list_path: Path) -> dict[str, int]:
    """Parse ACT4 0.3.0 `test_list.md` suite counts."""
    if not test_list_path.is_file():
        raise FileNotFoundError(f"Missing ACT4 test_list.md: {test_list_path}")
    suites: dict[str, int] = {}
    for line in test_list_path.read_text(encoding="utf-8").splitlines():
        match = re.match(r"^\|\s*([^|\s-]+[^|]*?)\s*\|\s*(\d+)\s*\|$", line)
        if match:
            suite, count = match.group(1).strip(), int(match.group(2))
            if suite != "Suite":
                suites[suite] = count
    if not suites:
        raise ValueError(f"No test suites found in {test_list_path}")
    return suites


def collect_generated_elfs(elfs_dir: Path) -> list[Path]:
    if not elfs_dir.is_dir():
        return []
    elfs = sorted(p for p in elfs_dir.rglob("*.elf"))
    for p in elfs:
        if p.is_symlink() or not p.is_file() or p.stat().st_size == 0:
            raise ValueError(f"Invalid generated ELF (symlink/non-file/empty): {p}")
    return elfs


def evaluate_report(
    *,
    selection: dict,
    act4_commit: str,
    sail_version: str,
    act_returncode: int,
    discovered: int,
    generated_elfs: list[str],
    results: list[dict],
    corrupt_control: dict | None,
    elapsed_s: float,
    extra_errors: list[str] | None = None,
) -> dict:
    """Build a fail-closed compliance report."""
    errors = list(extra_errors or [])
    if act_returncode != 0:
        errors.append(f"act invocation failed with exit code {act_returncode}")
    expected_tests = selection.get("expected_tests")
    if discovered <= 0:
        errors.append(f"no tests discovered for selection {selection['name']!r}")
    if isinstance(expected_tests, int) and not isinstance(expected_tests, bool) and discovered != expected_tests:
        errors.append(
            f"discovered test count mismatch for {selection['name']!r}: "
            f"expected={expected_tests}, discovered={discovered}"
        )
    if len(generated_elfs) != discovered:
        errors.append(f"generated ELF count mismatch: discovered={discovered}, generated={len(generated_elfs)}")

    test_dirs = selection.get("test_dirs") or []
    if test_dirs:
        allowed_prefixes = tuple(f"{d.removeprefix('tests/').rstrip('/')}/" for d in test_dirs)
        out_of_scope = [elf for elf in generated_elfs if not elf.startswith(allowed_prefixes)]
        if out_of_scope:
            errors.append(
                f"generated ELF(s) outside declared test_dirs {test_dirs!r}: {out_of_scope[:5]}"
            )

    executed_elfs = [r.get("elf") for r in results]
    if len(results) != len(generated_elfs) or set(executed_elfs) != set(generated_elfs):
        errors.append(
            f"executed ELF set mismatch: generated={len(generated_elfs)}, executed={len(results)}"
        )

    passed = 0
    failed = 0
    for r in results:
        if r.get("classification") == "guest-pass":
            passed += 1
        else:
            failed += 1
            errors.append(f"{r.get('elf')}: {r.get('classification')} ({r.get('reason')})")

    if corrupt_control is None:
        errors.append("missing corrupt-ELF negative control result")
        corrupt_passed_control = False
    else:
        corrupt_passed_control = corrupt_control.get("classification") == "guest-fail"
        if not corrupt_passed_control:
            errors.append(
                f"corrupt-ELF control did not fail as guest-fail: "
                f"{corrupt_control.get('classification')} ({corrupt_control.get('reason')})"
            )

    corrupt_summary = {
        **(corrupt_control or {}),
        "expected": "guest-fail",
        "control_ok": corrupt_passed_control,
    }

    return {
        "schema_version": 1,
        "selection": selection["name"],
        "isa_profile": selection["isa_profile"],
        "act4_commit": act4_commit,
        "sail_version": sail_version,
        "discovered": discovered,
        "generated": len(generated_elfs),
        "executed": len(results),
        "passed": passed,
        "failed": failed,
        "corrupt_control": corrupt_summary,
        "elapsed_s": round(elapsed_s, 3),
        "success": len(errors) == 0,
        "errors": errors,
        "results": results,
    }
