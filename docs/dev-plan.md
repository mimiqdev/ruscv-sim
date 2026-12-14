# Development Plan

**Current milestone:** Milestone 3: RVA23S64 Non-H Privileged Extensions (`Svinval` + `Svnapot` + `Ssstateen` + `Sscofpmf`)

**Status:** Current

**Authority:** Normative milestone contract for M3-A (`Svinval` 1.0 + `Svnapot` 1.0) and M3-B (`Ssstateen` 1.0 + `Sscofpmf` 1.0), constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Milestone 2: RVA23U64 Closure (`Zvbb` + `Zvfhmin` + `Supm` + `--isa rva23u64`) (M2-A `c3dd98d` / PR #310, M2-B `3aa876f` / PR #311; 6/6 Sail `0.17.1` RVV+Supm differential at VLEN=128/256 + `--isa rva23u64` preset), Milestone 1: RVA23 Privileged Foundation (`Sv48`/`Sv57` + `PMP(16)`) (Phase A `c5859ed` / PR #308, Phase B `b1564bd` / PR #309; total ACT4 compliance `945/945` with 0 exclusions + OpenSBI/Linux 6.12 PMP boot), ACT4 Compliance Expansion & Sail 0.17.1 Verification (C1–C3) (C1 `8b5c18a` / PR #304, C2-a `e44e383` / PR #305, C2-b `621b703` / PR #306, C3 `4544644` / PR #307, 601/601 ACT4 tests + 4/4 RVV 1.0 VLEN=128/256 Sail diff), Architectural Hardening Wave 2 (W2-1..W2-6) (W2-1 `a21d27c` / PR #298, W2-4 `09e4292` / PR #299, W2-2 `335aa18` / PR #300, W2-3 `3684bb6` / PR #301, W2-5 `05b9c88` / PR #302, W2-6 `cb72b0d` / PR #303), Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-14. Delivers the non-hypervisor `RVA23S64` privileged extensions (`Svinval`, `Svnapot`, `Ssstateen`, `Sscofpmf`) as orthogonal, capability-driven features on top of `RVA23U64` / `rva23-scalar`, `Sv48`/`Sv57`, and `PMP(16)` while keeping existing profile defaults and ACT4 suites intact.

## 1. Objective

Deliver `RVA23S64` non-H privileged extensions across two orthogonal phases without regressing existing `Sv39`/`Sv48`/`Sv57`, `PMP(16)`, `Supm`, or fast-path execution:

1. **M3-A (`Svinval` + `Svnapot`, completed `1492db6` / PR #312):** Capability-driven `svinval: bool` and `svnapot: bool` (both defaulting to `false` across existing profiles; opt-in via `--svinval` / `--svnapot` and `RiscvCore`/`MachineConfig`/`RiscVSimulator` builders), ratified `Svinval` 1.0 (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`), ratified `Svnapot` 1.0 (64 KiB contiguous NAPOT leaf PTEs with `N = 1` and `ppn[3:0] = 0b1000` at level 0 across `Sv39`/`Sv48`/`Sv57`, `SoftwareTlb` `page_shift = 16`, and fast-path `MiniTlbEntry` with 4 KiB PMP clipping), unit/integration tests, and 100% pass on ACT4 `svinval` & `svnapot` non-H RV64 suites.
2. **M3-B (`Smstateen`/`Ssstateen` 1.0 + `Sscofpmf` 1.0):** Capability-driven `ssstateen: bool` and `sscofpmf: bool` (both defaulting to `false` across existing profiles; opt-in via `--ssstateen` / `--sscofpmf` and `CsrFile`/`RiscvCore`/`MachineConfig`/`OwnedMachine`/`RiscVSimulator` builders), non-H `mstateen0..3` / `sstateen0..3` WARL & M->S->U trapping (`SE0`, `ENVCFG`), `scountovf` / `mhpmevent3..31` / `mhpmcounter3..31` / `hpmcounter3..31` / `mcountinhibit` & `LCOFI` (cause 13) overflow + delegation + priority order, fast-path bailout/parity & `ext::oracle` CSR ownership checks, and Sail `0.17.1` golden differential verification (ACT4 `0c9b3c9` ships no `Smstateen`/`Ssstateen`/`Sscofpmf` test suites).

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| M3-A. Ratified `Svinval` 1.0 & `Svnapot` 1.0 *(completed `1492db6` / PR #312)* | Orthogonal `svinval: bool` and `svnapot: bool` threaded through `CsrFile`, `RiscvCore`, `MachineConfig`, `Machine`/`OwnedMachine`, `RiscVSimulator`, and `--svinval`/`--svnapot` CLI flags (`src/main.rs`, `README.md`); `sinval.vma`, `sfence.w.inval`, and `sfence.inval.ir` in `src/isa/rv64i/system.rs` and `src/core/mod.rs`; `Svnapot` 64 KiB level-0 PTE validation/translation in `src/mmu/pte.rs` and `src/core/translation.rs` (`SoftwareTlb` `page_shift = 16`); ACT4 `svinval` & `svnapot` runner support and selections in `scripts/act4/`. | Rust unit & integration tests (all `Svinval` privilege/`TVM`/encoding/TLB/fast-cache/unmasked-`Supm` cases, all `Svnapot` `Sv39`/`Sv48`/`Sv57`/reserved-encoding/TLB-invalidation/PMP(16) fast-vs-single-step parity cases, and CLI flags), **100%** pass on ACT4 `svinval` and `svnapot` non-H RV64 suites with corrupt-ELF negative controls and 0 exclusions, zero regressions on `rva23-priv`/`sv48`/`sv57`, and `scripts/check.sh` passing. |
| M3-B. Ratified `Smstateen`/`Ssstateen` 1.0 & `Sscofpmf` 1.0 *(active)* | Orthogonal `ssstateen: bool` and `sscofpmf: bool` threaded through `CsrFile`, `RiscvCore`, `ext::oracle`, `MachineConfig`, `Machine`/`OwnedMachine`, `RiscVSimulator`, and `--ssstateen`/`--sscofpmf` CLI flags (`src/main.rs`, `README.md`, `README-zh.md`); `mstateen0..3` (`SE0`/`ENVCFG` WARL) & `sstateen0..3` gating/trapping; `scountovf`, `mhpmevent3..31` (`OF`/`MINH`/`SINH`/`UINH` & event selectors), `mhpmcounter3..31`/`hpmcounter3..31`, `mcountinhibit`, overflow -> `OF`/`LCOFIP` (cause 13) delegation (`mideleg[13]`) & priority order; `src/core/fast.rs` fast-batch exclusion when active HPM counters run; and Sail `0.17.1` differential suite `scripts/act4/run_priv_m3b_sail_diff.py`. | Rust CSR/core/ext/machine unit tests, `tests/rva23s64_stateen_sscofpmf.rs` public ELF & fast-vs-single-step parity + `set_hart_state` sanitization + `ext::oracle` tests, **100%** byte-for-byte signature match + negative control against Sail `0.17.1` (`scripts/act4/run_priv_m3b_sail_diff.py`, noting ACT4 `0c9b3c9` has no `Smstateen`/`Ssstateen`/`Sscofpmf` test suites), zero regressions on `rva23-priv` and `run_rvv_sail_diff.py`, and `scripts/check.sh` passing. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Hypervisor (`H`) extension (`Vs*`/`H*` CSRs, two-stage translation, `hfence.*`, `hsinval.*`) and debug triggers (`Sdtrig`)**: Remain outside Milestone 3.
- **Multi-Hart SMP, P-extension drafts, DV ISSCMP/RVVI, and JIT compilation**: Remain outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **`RVA23S64` hypervisor (`H`) and `Svade` / `Sdtrig` closure**.
- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `scripts/act4/run_act4.py`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
