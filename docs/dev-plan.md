# Development Plan

**Current milestone:** RVA23 Scalar Extensions (Non-Vector Mandatory Subset)

**Status:** Current

**Authority:** Normative milestone contract, constrained by accepted ADR-0001–0004 (including the 2026-12-09 RVA23 scalar amendments to ADR-0002 and ADR-0004). Source code and passing tests establish implemented behavior; completed prior contracts (including VirtIO-MMIO Block Device (`virtio-blk`), completed at commit `c9b16aa` / PR #270, and OS Boot (OpenSBI & Linux Shell), completed at commit `cdfc108` / PR #269) remain in Git history.

**Approved:** 2026-12-09. Owner approved implementing the RVA23 non-vector mandatory scalar extension subset under an explicit `IsaProfile::Rva23Scalar` (`--isa rva23-scalar`) profile so modern RVA23 scalar user-space and kernel binaries execute across native, TLM, Sv39, and fast-path batching while preserving all four existing profiles unchanged.

## 1. Objective and inherited profile

Add an explicit opt-in `IsaProfile::Rva23Scalar` (`--isa rva23-scalar`) profile that inherits `rv64imafdc` (`IALIGN = 16`, `misa = 0x800000000014112D`) and implements the mandatory non-vector scalar extensions of RVA23U64/RVA23S64: `Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`, `Zicboz`, `Zicbop` (`Zic64b`), `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`, `Zihintntl`, and `Zicclsm` (misaligned scalar loads/stores).

The inherited profile includes the completed VirtIO-MMIO Block Device (`virtio-blk`) milestone (`c9b16aa`): RV64GC (`rv64imafdc`) default plus `rv64ima`, `rv64imac`, and `rv64imafd`; M, S, and U privilege modes; writable `medeleg` (`0xB3FF`), `mideleg` (`0x222`), `mcounteren`/`scounteren` (`0x7`), read-only-zero `mcountinhibit` (`0x320`), and `Sstc` (`menvcfg.STCE`, `stimecmp`); Sv39 translation with hardware A/D updates and unobserved native Hart software TLB; Zalrsc/Zaamo atomics; Debug Specification 1.0 (`remote_bitbang`, program buffer, SBA); selectable native or TLM RAM transport (`--dmi`, `--quantum`, non-blocking AT); CLINT (`0x0200_0000`), PLIC 1.0.0 (`0x0C00_0000`, sources `1..=31`, contexts 0 and 1), NS16550A UART (`0x1000_0000`, PLIC source `10`), VirtIO-MMIO v2 `virtio-blk` (`0x1000_1000`, PLIC source `8`, `--disk`/`--disk-ro`), SiFive Test Finisher syscon (`0x0010_0000`), HTIF (`0x4000_8000` plus RAM `fromhost`); configurable guest RAM, boot blobs, raw binary loader, and `a0`/`a1` boot handoff; the append-only C ABI (`include/ruscv_sim.h`); and the 4096-slot PA-tagged basic-block cache.

All work preserves [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), and [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md), with the bounded 2026-12-09 RVA23 scalar amendments to ADR-0002 and ADR-0004.

## 2. Selected decisions

| Decision | Accepted selection |
| --- | --- |
| D1. Explicit opt-in profile (`--isa rva23-scalar`) | Add `IsaProfile::Rva23Scalar` (`--isa rva23-scalar`) inheriting `rv64imafdc` (`IALIGN = 16`, `misa = 0x800000000014112D`). Do not name this profile `rva23u64` until RVV 1.0 lands. Keep `rv64imafdc` as the default profile and preserve all four existing profiles (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`), C ABI layouts/bounds, and all 183 `stage6-mutations` controls (re-anchoring context only where adding `IsaProfile::Rva23Scalar` shifts the enum's closing brace). |
| D2. Integer, compressed, MOP, HINT, and Zawrs scalar extensions | Under `Rva23Scalar`, decode and execute `Zba` (`add.uw`, `sh[123]add[.uw]`, `slli.uw`), `Zbb` (`andn`, `orn`, `xnor`, `clz[w]`, `ctz[w]`, `cpop[w]`, `max[u]`, `min[u]`, `sext.{b,h}`, `zext.h`, `rol[w]`, `ror[i][w]`, `orc.b`, `rev8`), `Zbs` (`bclr[i]`, `bext[i]`, `binv[i]`, `bset[i]`), `Zicond` (`czero.eqz`, `czero.nez`), `Zcb` (`c.lbu`, `c.lhu`, `c.lh`, `c.sb`, `c.sh`, `c.zext.{b,h,w}`, `c.sext.{b,h}`, `c.not`, `c.mul`), `Zimop` (`mop.r.*`, `mop.rr.*` writing zero to `rd`), `Zcmop` (`c.mop.1..15` executing as non-trapping no-ops writing no register), `Zihintpause` (`pause`), `Zihintntl` (`ntl.*`), and `Zawrs` (`wrs.nto`, `wrs.sto`). Wire pure-register integer/Zcb/MOP/HINT forms into the unobserved native fast-path basic-block cache. |
| D3. Floating-point `Zfa` and `Zfhmin` | Under `Rva23Scalar`, implement `Zfa` (`fli.{s,d}`, `fminm.{s,d}`, `fmaxm.{s,d}`, `fround[nx].{s,d}`, `fcvtmod.w.d`, `fleq.{s,d}`, `fltq.{s,d}`) and `Zfhmin` (`flh`, `fsh`, `fmv.x.h`, `fmv.h.x`, `fcvt.s.h`, `fcvt.h.s`, `fcvt.d.h`, `fcvt.h.d`) with exact pure-Rust IEEE-754 binary16 conversion, NaN-boxing, all five rounding modes, `fflags` updates, and `mstatus.FS` Off/Dirty enforcement. |
| D4. Cache-block ops (`Zicbom`/`Zicboz`/`Zicbop`, `Zic64b`), `Zicclsm`, and per-profile TLM turn bound | Extend `menvcfg`/`senvcfg` with `CBIE` (bits 5:4), `CBCFE` (bit 6), and `CBZE` (bit 7) under `Rva23Scalar`. Implement `cbo.zero` (64-byte aligned zeroing through the unified memory port so LR/SC, TLM, software TLB, and block cache stay coherent), `cbo.clean`/`cbo.flush`/`cbo.inval` (privilege/CSR/translation/access validation requiring read or write permission without setting PTE `D`), and `prefetch.{i,r,w}` (non-faulting HINT). Implement `Zicclsm` misaligned scalar loads/stores across regular RAM (including 4 KiB page-straddling accesses with pre-validated precise exceptions and zero committed bytes on fault across Native, Flat, and TLM), while keeping atomics naturally aligned and MMIO misaligned accesses faulted. Keep `TurnCompletionBound` at `18` transactions for existing profiles and `36` (`RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN`) for `Rva23Scalar`. |

## 3. Sequenced units and acceptance

| Unit | Scope | Required observable proof |
| --- | --- | --- |
| U1. Profile, CSR gating, and integer/compressed/MOP/HINT/Zawrs | Add `IsaProfile::Rva23Scalar` (`--isa rva23-scalar`), `menvcfg`/`senvcfg` CBO enable bits, and decode/execute + fast-path support for `Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zimop`, `Zcmop`, `Zihintpause`, `Zihintntl`, and `Zawrs`. | Unit and public ELF tests verify edge values (`x0`, sign extension, shift extremes, compressed encodings), legacy-profile illegal-instruction rejection, and fast-path vs single-step parity. |
| U2. Floating-point `Zfa` and `Zfhmin` | Implement pure-Rust IEEE-754 binary16 conversions, `flh`/`fsh`/`fmv.*.h`, and `Zfa` single/double operations in `src/fpu/` and `src/isa/fd/`, respecting `mstatus.FS`, NaN-boxing, rounding modes, and `fflags`. | Unit and public ELF tests verify ±0, subnormals, ±∞, sNaN/qNaN, all 5 rounding modes, `fcvtmod.w.d`, `FS=Off` traps, `FS=Dirty` transitions, and fast-path parity. |
| U3. Cache-block operations, `Zicclsm`, and per-profile TLM bounds | Implement `cbo.zero`/`cbo.clean`/`cbo.flush`/`cbo.inval`/`prefetch.*`, precise-exception `Zicclsm` misaligned scalar loads/stores (including Sv39 page-straddling), and per-profile `TurnCompletionBound` (`18` vs `36`). | Integration tests prove Native and TLM (`--dmi`, `--quantum`) parity, zero partial writes on Flat, TLM, and second-page Sv39 faults, `cbo.zero` invalidation of LR/SC + software TLB + block cache, `menvcfg`/`senvcfg` M/S/U privilege matrices, and `TurnCompletionBound` accounting. |
| U4. Documentation and full verification gates | Update `docs/dev-plan.md`, ADR-0002/0004 amendments, and `README.md`; run full local gates, C ABI smoke, 183 mutation dry-runs, container ELF/oracle suites, independent cross-provider review, and PR CI. | `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, 183/183 stage6 mutation dry-runs, container `a10_p0_oracles`, container `run_elf_tests.sh`, and PR CI pass cleanly. |

## 4. Exclusions and retained direction

Exclusions for this milestone:

- No RVV 1.0 (`V`, `Zvfhmin`, `Zvbb`) or full `Zfh` half-precision arithmetic (RVA23 mandates `Zfhmin` only).
- No `PMP`, `Sv48`/`Sv57`, `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, or Hypervisor (`H`).
- No new `virtio-mmio` devices, JIT compilation, Multi-Hart SMP, or C ABI struct/entry changes.

Retained direction for future milestones:

- **Additional `virtio-mmio` devices** *(unscheduled)*: Optional `virtio-rng`, `virtio-console`, and `virtio-net` sharing a common VirtIO-MMIO v2 slot/PLIC framework.
- **Phase 3 — JIT compilation** *(unscheduled)*: Compile hot pre-decoded basic blocks or traces to host native machine code on top of the scaled block cache and software TLB while preserving exact single-step fallback for traps, devices, debug mode, and observation.
- **RVV 1.0 vector engine (`V`, `Zvfhmin`, `Zvbb`)** *(unscheduled)*: Full RVV 1.0 architectural state (`VLEN >= 128`, 32 vector registers, `mstatus.VS`, `vtype`/`vl`/`vstart`/`vcsr`), vector arithmetic/mask/reduction/permutation, and precise-exception vector loads/stores across native and TLM routes to complete RVA23U64.
- **RVA23S64 advanced privileged & paging (`PMP`, `Sv48`/`Sv57`, `H`)** *(unscheduled)*: Real PMP enforcement, 4- and 5-level Sv48/Sv57 page-table walks and software TLB, `Svpbmt`/`Svinval`/`Svnapot`/`Sscofpmf`/`Supm`, and Hypervisor (`H`).
- **Host-served CLINT/PLIC targets, device host-time suspension, and Multi-Hart SMP** *(unscheduled)*: External SystemC CLINT/PLIC service, suspending device callbacks, and multi-Hart scheduling with cross-Hart CLINT IPI (`MSIP`), shared reservation coherence, and cross-Hart `SFENCE.VMA`/SMC invalidation.

## References

- [ADR-0001](architecture/decisions/0001-hart-execution-outcome-and-observation.md), [ADR-0002](architecture/decisions/0002-physical-access-transaction-and-fault.md), [ADR-0003](architecture/decisions/0003-runner-machine-and-platform-ownership.md), [ADR-0004](architecture/decisions/0004-interrupt-time-scheduling-and-stop-boundaries.md).
- ISA, CSR, FPU, Core, and TLM surfaces: `src/machine/mod.rs`, `src/decode/mod.rs`, `src/isa/`, `src/fpu/`, `src/csr/mod.rs`, `src/core/mod.rs`, `src/core/fast.rs`, `src/blocking/mod.rs`.
- Compliance and quality gates: `scripts/check.sh`, `scripts/test_capi_smoke.sh`, `scripts/run_elf_tests.sh`, `tests/repo_policy.rs`.
