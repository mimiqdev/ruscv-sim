# Development Plan

**Current milestone:** RVA23 Privileged Foundation (`Sv48`/`Sv57` + `PMP(16)`)

**Status:** Current

**Authority:** Normative milestone contract for capability-driven `Sv48`/`Sv57` paging enablement (Phase A) and capability-driven 16-entry PMP enforcement (`pmpcfg0/2`, `pmpaddr0..15`, Phase B), constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including ACT4 Compliance Expansion & Sail 0.17.1 Verification (C1–C3) (C1 `8b5c18a` / PR #304, C2-a `e44e383` / PR #305, C2-b `621b703` / PR #306, C3 `4544644` / PR #307, 601/601 ACT4 tests + 4/4 RVV 1.0 VLEN=128/256 Sail diff), Architectural Hardening Wave 2 (W2-1..W2-6) (W2-1 `a21d27c` / PR #298, W2-4 `09e4292` / PR #299, W2-2 `335aa18` / PR #300, W2-3 `3684bb6` / PR #301, W2-5 `05b9c88` / PR #302, W2-6 `cb72b0d` / PR #303), Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-13. Advances privileged compliance toward RVA23S64 while keeping legacy `rv64ima*` / `rv64imafd*` defaults and fast-path performance intact.

## 1. Objective

Deliver two orthogonal, capability-driven privileged architecture layers across Hart translation, CSR virtualization, fast-path caching, and ADR-0004 bounded-turn accounting:

1. **Phase A (`Sv48`/`Sv57` Paging Enablement):** Capability-driven `MaxPagingMode` (`Sv39` / `Sv48` / `Sv57`), `satp.MODE` WARL enforcement retaining the entire prior register value on unsupported mode writes, 4-level (`Sv48`) and 5-level (`Sv57`) page walks and 512 GiB / 256 TiB superpages, TLB and fast-path cache parity, ADR-0004 multi-level turn-budget amendment preserving `Sv39` bounds (`18` / `33` / `54`), and 100% pass on ACT4 `sv48` and `sv57` suites.
2. **Phase B (`PMP(16)` Physical Memory Protection):** Capability-driven 16-entry PMP (`pmpcfg0`/`pmpcfg2`, `pmpaddr0..15`, grain `G=0`), fast-path preservation (zero-overhead bypass when no PMP entries are active / page-uniform permission caching), 100% pass on ACT4 `pmp` non-H suite, and OpenSBI real PMP boot verification.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| Phase A. Capability-driven `Sv48`/`Sv57` paging enablement | `MaxPagingMode` (`Sv39`/`Sv48`/`Sv57`) in `src/isa/profile.rs`; `satp.MODE` WARL in `src/csr/mod.rs`; `PagingMode::Sv48` / `PagingMode::Sv57` + levels `0..5` PTE checks in `src/core/translation.rs` and `src/mmu/pte.rs`; fast-path & TLB audit; ADR-0004 parameterized turn-budget math; `--max-paging` CLI flag & `README.md`. | Rust unit & integration tests (4/5-level walks, superpages, WARL, non-canonical VAs, `Svpbmt`/`Svadu`, fast-path A/B parity, turn budgets), `sv48` & `sv57` ACT4 selections passing 100% alongside `rva23-priv` and `rv64priv`, and `scripts/check.sh` passing. |
| Phase B. Capability-driven `PMP(16)` enforcement *(implemented & verified)* | 16-entry PMP (`pmpcfg0`/`pmpcfg2`, `pmpaddr0..15`, `G=0`) permission enforcement across instruction fetch, loads/stores, CBOs, and page-table walks (`src/core/pmp.rs`, `src/csr/mod.rs`, `src/core/translation.rs`); page-uniform fast-path preservation & cache invalidation (`src/core/fast.rs`); `--pmp-entries <0|16>` CLI flag & OpenSBI real PMP + Linux 6.12 boot; ACT4 `pmp` non-H suite (128/128). | Targeted Rust unit & integration tests, fast-path regression checks, ACT4 `pmp` suite passing 100%, OpenSBI real PMP boot passing, and `scripts/check.sh` passing. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Hypervisor (`H` extension), `Svnapot`, `Svade` (`menvcfg.ADUE` trap-on-A/D-clear), and PMP grain `G > 0` or >16 entries**: Remain outside this milestone (`Svadu` hardware A/D updates remain enabled).
- **Multi-Hart SMP, P-extension drafts, DV ISSCMP/RVVI, and JIT compilation**: Remain outside this milestone.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **Hypervisor (`H`) & remaining RVA23S64 privileged extensions (`Svade` toggle, debug triggers)**.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `scripts/act4/run_act4.py`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
