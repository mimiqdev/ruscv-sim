# Development Plan

**Current milestone:** Milestone 4: `RVA23S64` Closure (`H` Hypervisor 1.0 + `Sha` + `--isa rva23s64`)

**Status:** Current

**Authority:** Normative milestone contract for M4-A (`H` virtualization state, `h*`/`vs*` CSRs, traps & delegation, `V`-mode `xRET`), M4-B (two-stage G-stage translation + `hfence.*`/`hinval.*`/`hlv.*`/`hsv.*`), and M4-C (`Sha` + `--isa rva23s64` preset closure), constrained by accepted ADR-0001–0005. Source code and passing tests establish implemented behavior; completed milestone contracts—including Milestone 3: `RVA23S64` Non-H Privileged Extensions (`Svinval` 1.0 + `Svnapot` 1.0 `1492db6` / PR #312, `Smstateen`/`Ssstateen` 1.0 + `Sscofpmf` 1.0 `f9ec65d` / PR #313; 100% ACT4 `svinval`/`svnapot` + Sail `0.17.1` `Smstateen`/`Ssstateen`/`Sscofpmf` differential), Milestone 2: RVA23U64 Closure (`Zvbb` + `Zvfhmin` + `Supm` + `--isa rva23u64`) (M2-A `c3dd98d` / PR #310, M2-B `3aa876f` / PR #311; 6/6 Sail `0.17.1` RVV+Supm differential at VLEN=128/256 + `--isa rva23u64` preset), Milestone 1: RVA23 Privileged Foundation (`Sv48`/`Sv57` + `PMP(16)`) (Phase A `c5859ed` / PR #308, Phase B `b1564bd` / PR #309; total ACT4 compliance `945/945` with 0 exclusions + OpenSBI/Linux 6.12 PMP boot), ACT4 Compliance Expansion & Sail 0.17.1 Verification (C1–C3) (C1 `8b5c18a` / PR #304, C2-a `e44e383` / PR #305, C2-b `621b703` / PR #306, C3 `4544644` / PR #307, 601/601 ACT4 tests + 4/4 RVV 1.0 VLEN=128/256 Sail diff), Architectural Hardening Wave 2 (W2-1..W2-6) (W2-1 `a21d27c` / PR #298, W2-4 `09e4292` / PR #299, W2-2 `335aa18` / PR #300, W2-3 `3684bb6` / PR #301, W2-5 `05b9c88` / PR #302, W2-6 `cb72b0d` / PR #303), Architectural Hardening (P1-1..P1-5) (P1-5 `d6cb94c` / PR #293, P1-2 `d40bc9f` / PR #294, P1-1 `92f8314` / PR #295, P1-4 `36fc77c` / PR #296, P1-3 `d1c3b5e` / PR #297), Single-Source Extension Fast-Path Refactor (`da29ef8` / PR #289, `66a9ffd` / PR #291, `78effb9` / PR #292), Platform Bus Extraction & ADR-0003 Layering Gate (P0-1) (`651c4b5` / PR #288), Extension Slow-Path Zero-Clone & Indexed Dispatch (P0-2) (`b58b418` / PR #287), Linux 6.12 + RVV 1.0 Real-OS Verification (`7573bd2` / PR #286), RVV 1.0 Vector Extension V1–V5 (`45832dd` / PR #285), Pluggable ISA & CSR Extension Architecture Phase 1 (`23d8ba6` / PR #277) and Phase 2 RVA23 Scalar Plugin Migration (`ffda2b1` / PR #278, `10b3e0d` / PR #279, `94e35c7` / PR #280), Real OpenSBI + Linux 6.12 Boot Verification (`7270a04` / PR #274), Linux Boot Fast-Path Optimization (`41dacd4` / PR #275), RVA23 Scalar Extensions (`9ff2530` / PR #271), and VirtIO-MMIO Block Device (`c9b16aa` / PR #270)—remain in Git history.

**Approved:** 2026-12-16. Completes `RVA23S64` by delivering the ratified Hypervisor (`H` 1.0) extension across two orthogonal phases (M4-A state/CSRs/traps, M4-B two-stage G-stage translation and hypervisor memory/fence instructions) followed by `Sha` profile closure and the `--isa rva23s64` preset recipe (M4-C), while keeping existing profile defaults and ACT4 suites intact.

## 1. Objective

Deliver `RVA23S64` Hypervisor (`H` 1.0) and full `--isa rva23s64` profile closure across three sequential phases without regressing existing `RVA23U64`, `Svinval`, `Svnapot`, `Ssstateen`, `Sscofpmf`, `PMP(16)`, or fast-path execution:

1. **M4-A *(active)* (`H` Virtualization State, CSRs, Traps & `V`-mode `xRET`):** Capability-driven `hypervisor: bool` (defaulting to `false` across existing profiles; opt-in via `--hypervisor` and `CsrFile`/`RiscvCore`/`MachineConfig`/`OwnedMachine`/`RiscVSimulator` builders), `misa.H` (`1 << 7`) & `ext::oracle` H/VS CSR ownership, `CoreState::virtualized` (`V` bit), M-mode H additions (`mstatus.MPV`/`GVA`, `mtval2`, `mtinst`, `mideleg[2,6,10]` hardwired `1`, `mhpmevent` `VSINH`/`VUINH`), `h*`/`vs*` CSRs, `V=1` CSR substitution, virtual interrupts & priority order (`VSEI`/`VSSI`/`VSTI` vs `LCOFI`), `hedeleg`/`hideleg` trap routing, `VirtualInstruction` (cause 22) vs `IllegalInstruction` (cause 2), `V`-mode `mret`/`sret`/`wfi`/`sfence.vma`/`sinval.vma`, `vstimecmp`/`time`, `hstateen0..3` & `henvcfg`, `set_hart_state` sanitization, fast-batch exclusion when `V=1`, and Sail `0.17.1` golden differential verification.
2. **M4-B *(planned)* (Two-Stage G-Stage Address Translation & Hypervisor Instructions):** Two-stage G-stage address translation (`hgatp` `Sv39x4`/`Sv48x4`/`Sv57x4`), Guest Page Faults (`20`/`21`/`23` with `htval`/`mtval2` & `htinst`/`mtinst`), `hfence.vvma`/`hfence.gvma`/`hinval.vvma`/`hinval.gvma`/`hlv.*`/`hlvx.*`/`hsv.*`, `SoftwareTlb` VMID/`V` isolation, and ADR-0004 two-stage walk budget.
3. **M4-C *(planned)* (`Sha` Profile Closure & `--isa rva23s64` Preset):** `Sha` profile closure + `--isa rva23s64` declarative preset recipe + full Sail/ACT4/OS regression.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).

## 2. Scope and acceptance

| Item | Scope | Required observable proof |
| --- | --- | --- |
| M4-A. `H` Virtualization State, CSRs, Traps & `V`-mode `xRET` *(active)* | Orthogonal `hypervisor: bool` threaded through `IsaProfile`, `CsrFile`, `RiscvCore`, `ext::oracle`/`ExtensionRegistry`, `MachineConfig`, `Machine`/`OwnedMachine`, `RiscVSimulator`, and `--hypervisor` CLI flag (`src/main.rs`, `README.md`, `README-zh.md`); `virtualized` (`V`) state, `misa.H`, M-mode `MPV`/`GVA`/`mtval2`/`mtinst`/`mideleg`/`mhpmevent` `VSINH`/`VUINH`, `h*` and `vs*` CSRs, `V=1` substitution, `hedeleg`/`hideleg` trap routing, `VirtualInstruction` (22) & `EcallVs` (10), `VSEI`/`VSSI`/`VSTI` interrupt priority & enablement, `V`-mode `mret`/`sret`/`wfi`/`sfence.vma`/`sinval.vma`, `vstimecmp`/`time`, `hstateen0..3` & `henvcfg`, `src/core/fast.rs` `V=1` fast-batch exclusion, and Sail `0.17.1` differential suite `scripts/act4/run_priv_m4a_sail_diff.py`. | Rust CSR/core/ext/machine unit tests, `tests/rva23s64_hypervisor.rs` public ELF/CLI & fast-vs-single-step parity + `set_hart_state` sanitization + `ext::oracle` tests, **100%** byte-for-byte signature match + negative control against Sail `0.17.1` (`scripts/act4/run_priv_m4a_sail_diff.py`), zero regressions on `rva23-priv`/`svinval`/`svnapot` and `run_priv_m3b_sail_diff.py`/`run_rvv_sail_diff.py`, and `scripts/check.sh` passing. |
| M4-B. Two-Stage G-Stage Address Translation & Hypervisor Instructions *(planned)* | Two-stage G-stage address translation (`hgatp` `Sv39x4`/`Sv48x4`/`Sv57x4`), Guest Page Faults, `hfence.*`/`hinval.*`/`hlv.*`/`hsv.*`, `SoftwareTlb` VMID/`V` isolation, ADR-0004 2-stage walk budget. | Two-stage translation, `hfence.*`/`hlv.*`/`hsv.*`, `SoftwareTlb`, and Sail/ACT4 differential verification. |
| M4-C. `Sha` Profile Closure & `--isa rva23s64` Preset *(planned)* | `Sha` profile closure (`Shcounterenw`, `Shgatpa`, `Shtvala`, `Shvsatpa`, `Shvstvala`, `Shvstvecd`), `--isa rva23s64` declarative preset recipe, and full Sail/ACT4/OS regression. | `--isa rva23s64` preset tests, full Sail/ACT4 compliance, and OpenSBI/Linux regression. |

## 3. Exclusions and future roadmap

Exclusions for this milestone:

- **Debug triggers (`Sdtrig`)**, **Multi-Hart SMP**, **P-extension drafts**, **DV ISSCMP/RVVI**, and **JIT compilation**: Remain outside Milestone 4.

Retained directions for future milestones *(unscheduled, awaiting owner selection)*:

- **Debug triggers (`Sdtrig`) and `Svade` hardware-trap closure**.
- **P-extension drafts & declarative `build.rs` opcode tables**: Versioned P-extension draft modules via ADR-0005.
- **DV ISSCMP / RVVI co-simulation interface**, **Multi-Hart SMP / pluggable bus topology**, and **JIT compilation**.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), and [ADR-0005](architecture/decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md).
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `scripts/verify_linux_boot.sh`, `scripts/act4/run_act4.py`, `docs/verification/linux-boot.md`, `tests/repo_policy.rs`.
