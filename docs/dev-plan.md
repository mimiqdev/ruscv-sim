# Development Plan

**Current milestone:** Milestone 2: RVA23U64 Closure (`Zvbb` + `Zvfhmin` + `Supm` + `--isa rva23u64`)

**Status:** Current

**Authority:** Normative milestone contract for M2-A (`Zvbb` + `Zvfhmin` ratified vector sub-extensions) and M2-B (`Supm` pointer masking + `--isa rva23u64` preset recipe), constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Milestone 1: RVA23 Privileged Foundation (`Sv48`/`Sv57` + `PMP(16)`) (Phase A `c5859ed` / PR #308, Phase B `b1564bd` / PR #309; total ACT4 compliance `945/945` with 0 exclusions + OpenSBI/Linux 6.12 PMP boot), ACT4 Compliance Expansion & Sail 0.17.1 Verification (C1–C3) (C1 `8b5c18a` / PR #304, C2-a `e44e383` / PR #305, C2-b `621b703` / PR #306, C3 `4544644` / PR #307, 601/601 ACT4 tests + 4/4 RVV 1.0 VLEN=128/256 Sail diff), Architectural Hardening Wave 2 (W2-1..W2-6) (W2-1 `a21d27c` / PR #298, W2-4 `09e4292` / PR #299, W2-2 `335aa18` / PR #300, W2-3 `3684bb6` / PR #301, W2-5 `05b9c88` / PR #302, W2-6 `cb72b0d` / PR #303), Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-13. Closes the remaining `RVA23U64` mandatory ISA requirements on top of `rva23-scalar`, `RVV 1.0`, `Sv48`/`Sv57`, and `PMP(16)` while keeping legacy `rv64ima*` / `rv64imafd*` / plain `--rvv` defaults intact.

## 1. Objective

Deliver complete `RVA23U64` profile compliance across two orthogonal phases without regressing existing `RVV 1.0` or scalar fast-path execution:

1. **M2-A (`Zvbb` + `Zvfhmin`):** Capability-driven `RvvFeatures` (`zvbb`, `zvfhmin`) on `RvvExtension`, full ratified `Zvbb` 1.0 (`vandn`, `vbrev`, `vbrev8`, `vrev8`, `vclz`, `vctz`, `vcpop`, `vrol`, `vror`, `vwsll`) and `Zvfhmin` 1.0 (`vfwcvt.f.f.v` and `vfncvt.f.f.w` at `SEW = 16`, preserving illegal-instruction traps on non-`Zvfhmin` `SEW = 16` FP ops), opt-in CLI flags (`--zvbb`, `--zvfhmin`), unit/integration tests, and Sail `0.17.1` byte-for-byte golden differential verification at `VLEN=128` & `VLEN=256`.
2. **M2-B (`Supm` + `--isa rva23u64`):** Pointer Masking (`Smnpm`/`Ssnpm`/`Supm` via `menvcfg.PMM` & `senvcfg.PMM` + fast-path preservation), `--isa rva23u64` preset recipe (`rva23-scalar` + `RVV 1.0 (VLEN=128)` + `Zvbb` + `Zvfhmin` + `Supm` + `Sv57`), and Sail `0.17.1` verification.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| M2-A. Ratified `Zvbb` + `Zvfhmin` on `RvvExtension` *(complete, `c3dd98d` / PR #310)* | `RvvFeatures` (`NONE`, `RVA23`) and `RvvExtension::new_with_features` in `src/ext/rvv/mod.rs` and `src/ext/mod.rs`; all 10 ratified `Zvbb` 1.0 instruction families in `src/ext/rvv/zvbb.rs`; `Zvfhmin` 1.0 (`vfwcvt.f.f.v`, `vfncvt.f.f.w` at `SEW = 16`) in `src/ext/rvv/fp.rs`; `--zvbb` / `--zvfhmin` CLI flags in `src/main.rs` and `README.md`; bare-metal guest `scripts/act4/rvv_diff_tests/rvv_v5_zvbb_zvfhmin.S` and runner integration in `scripts/act4/run_rvv_sail_diff.py`. | Exhaustive encoding-disjointness & unit/integration tests (`Zvbb` + `Zvfhmin` positive/negative/trap/overlap/gating cases), **5/5** Sail `0.17.1` golden differential guests matching byte-for-byte at `VLEN=128` and `VLEN=256` with 1-bit negative controls, and `scripts/check.sh` passing. |
| M2-B. Pointer Masking (`Supm`) & `--isa rva23u64` *(complete)* | Capability-driven `pointer_masking: bool` (`Smnpm`/`Ssnpm`/`Supm` via `menvcfg.PMM` & `senvcfg.PMM` + fast-path preservation) in `src/csr/mod.rs`, `src/core/`, `src/machine/`, `src/executor/flat.rs`, and `--pointer-masking` CLI flag; `IsaProfile::Rva23U64` (`--isa rva23u64`) preset recipe in `src/isa/profile.rs` and `src/main.rs`; bare-metal guest `scripts/act4/rvv_diff_tests/rvv_v6_rva23u64_supm.S` and `--isa rva23u64` runner integration in `scripts/act4/run_rvv_sail_diff.py`. | Rust unit/integration tests (`tests/rva23u64_supm.rs`), fast-path A/B parity, **6/6** Sail `0.17.1` golden differential guests matching byte-for-byte under `--isa rva23u64` at `VLEN=128` and `VLEN=256` with 1-bit negative controls, and `scripts/check.sh` passing. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Full `Zvfh`, `Zvk*` vector crypto, `Zvbc`, `Zicond` vector variants, and Hypervisor (`H`) / `Svnapot` / `Svade`**: Remain outside Milestone 2 (`Zvfhmin` enables only `vfwcvt.f.f.v` and `vfncvt.f.f.w` at `SEW = 16`).
- **Multi-Hart SMP, P-extension drafts, DV ISSCMP/RVVI, and JIT compilation**: Remain outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **RVA23S64 full supervisor closure (`Svade` toggle, `Sha`/`Sh` hypervisor, debug triggers)**.
- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `scripts/act4/run_act4.py`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
