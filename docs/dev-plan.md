# Development Plan

**Current milestone:** ACT4 Compliance Expansion & Sail 0.17.1 Verification (C1–C3)

**Status:** Current

**Authority:** Normative milestone contract for upgrading ACT4 compliance verification to `0c9b3c9` (`act 0.3.0` + Python `riscv-udb`) and Sail `0.17.1`, expanding compliance across all 184 UDB-selected implemented RVA23 scalar ACT4 tests (excluding 17 `Zfh`/`Zvfh`-dependent `Zfa` files not in `rva23-scalar`) and privileged paging suites, and adding Sail `0.17.1` golden differential verification for RVV 1.0, constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Architectural Hardening Wave 2 (W2-1..W2-6) (W2-1 `a21d27c` / PR #298, W2-4 `09e4292` / PR #299, W2-2 `335aa18` / PR #300, W2-3 `3684bb6` / PR #301, W2-5 `05b9c88` / PR #302, W2-6 `cb72b0d` / PR #303), Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-12. Replaces the legacy Ruby/Bundler ACT4 4.0.0 (`a7c9930`) + Sail 0.10 harness path for active compliance expansion with a pure-Python declarative harness (`scripts/act4/`) while preserving `scripts/a5/` historical evidence untouched.

## 1. Objective

Expand formal ISA compliance verification against pinned upstream ACT4 `0c9b3c90f4b0e0bd4c9c86bfb86422cdb3779fa2` (`act 0.3.0` + `riscv-udb`) and Sail `0.17.1` across base RV64GC, all 184 UDB-selected implemented RVA23 scalar ACT4 tests, expanded privileged suites (`Sv`/`Svadu`/`Svpbmt`), and Sail `0.17.1` RVV 1.0 golden differential runs.

Specifically:

1. **C1 (Declarative ACT4 `0c9b3c9` + Sail `0.17.1` runner & workflow):** Establish a pure-Python (no Ruby/Bundler) declarative ACT4 harness under `scripts/act4/` (`pins.json`, `selections.json`, `run_act4.py`, `provision.py`, `config_gen.py`, `accounting.py`, `rvmodel_macros.h`, `link.ld`, `test_act4_runner.py`) plus `.github/workflows/act4-compliance.yml`, preserve `scripts/a5/` and historical `docs/verification/a5-*`/`a6-*`/`a7-*` evidence untouched, and prove `rv64i` end-to-end against `target/release/ruscv-sim` with fail-closed accounting and a 1-bit corrupt-ELF negative control.
2. **C2 (RVA23 scalar & expanded privileged compliance):** Enable and pass all 184 UDB-selected implemented RVA23 scalar ACT4 tests (`rva23-bitmanip`: 40, `rva23-cmop-cond`: 62, `rva23-fp`: 40 excluding 17 `Zfh`/`Zvfh`-dependent `Zfa` files, `rva23-sys-misalign`: 42) plus expanded privileged suites (`rv64priv`: 44, `rva23-priv`: 51 across `Svbare`/`Sv`/`Svadu`/`Svpbmt`), fixing any specification gaps discovered with regression tests that fail without the fix.
3. **C3 (RVV 1.0 Sail `0.17.1` differential verification):** Establish Sail `0.17.1` golden differential verification for RVV 1.0 (`VLEN=128/256`, since upstream ACT4 `0c9b3c9` contains 0 checked-in RVV `.S` tests).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| C1. Declarative ACT4 `0c9b3c9` + Sail `0.17.1` runner & workflow | Pure-Python declarative harness under `scripts/act4/` pinned to ACT4 `0c9b3c9`, Sail `0.17.1`, and RISC-V GCC `2025.07.16`; manual `.github/workflows/act4-compliance.yml`; `scripts/a5/` and historical evidence preserved untouched. | `python3 -m unittest discover -s scripts/act4` passes, `python3 scripts/act4/run_act4.py --selection rv64i` proves 51/51 `rv64i` ELFs + corrupt-ELF `guest-fail` control, and `scripts/check.sh` passes. |
| C2. RVA23 scalar & expanded privileged compliance | Execute `rva23-bitmanip` (40), `rva23-cmop-cond` (62), `rva23-fp` (40, excluding 17 `Zfh`/`Zvfh`-dependent `Zfa` files), `rva23-sys-misalign` (42) (184 total) and `rv64priv` (44) / `rva23-priv` (51) under Sail `0.17.1` + `ruscv-sim`, fixing any spec gaps. | All selected ACT4 suites pass 100% with pinned `expected_tests`, fail-closed reports, and corrupt-ELF controls; any simulator fixes include regression tests and `scripts/check.sh` passes. |
| C3. RVV 1.0 Sail `0.17.1` differential verification | Add Sail `0.17.1` golden differential verification for RVV 1.0 (`--rvv`, `VLEN=128` and `VLEN=256`). | RVV 1.0 differential harness passes against Sail `0.17.1` across `VLEN=128` and `VLEN=256`, and `scripts/check.sh` passes. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Full `Sv48`/`Sv57` CSR/`satp.MODE` enablement and full `PMP` CSR implementation**: Remains outside this milestone.
- **Multi-Hart SMP, P-extension drafts, DV ISSCMP/RVVI, and JIT compilation**: Remain outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `scripts/act4/run_act4.py`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
