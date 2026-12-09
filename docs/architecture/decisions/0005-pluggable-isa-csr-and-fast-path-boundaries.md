# ADR-0005: Pluggable ISA, Decode Overlay, CSR Routing, and Fast-Path Execution Boundaries

| Field | Value |
| --- | --- |
| Status | Draft |
| Authority | Proposed normative semantic contract; not an implementation-status claim |
| Date | 2026-12-09 |
| Owner | Hart ISA, decode, and CSR architecture |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) |
| Supersedes | None |

> This is a documentation-only decision. It defines semantic boundaries,
> registration and conflict rules, CSR routing guarantees, fast-path
> eligibility invariants, and code-generation policy for extensible ISA/CSR
> support. It does not change Rust code or public APIs, does not prescribe
> concrete trait signatures or wire formats, and does not claim that these
> boundaries are implemented yet.

## 1. Context and scope

With [ADR-0001](0001-hart-execution-outcome-and-observation.md) through
[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) implemented,
`ruscv-sim` boots real upstream OpenSBI v1.9 and Linux 6.12 LTS (`rv64imafdc`
and `rva23-scalar`) at ~117–122 MIPS without JIT while maintaining exact
cycle-for-cycle parity across native, observed single-step, and SystemC/TLM-2.0
routes.

Evolving the simulator into a long-term silicon-platform foundation — serving
SoC software/driver bring-up, DV lockstep co-simulation (ISSCMP/RVVI), draft
standard extensions (such as versioned P-extension drafts or RVV 1.0), and
chip-specific `custom-0..3` extensions — exposes three structural risks in the
current Hart implementation:

1. **Monolithic static ISA and CSR dispatch.** [`src/decode/mod.rs`](../../../src/decode/mod.rs)
   (42 KB), [`src/csr/mod.rs`](../../../src/csr/mod.rs) (47 KB),
   [`src/execute/mod.rs`](../../../src/execute/mod.rs), and
   [`src/core/mod.rs`](../../../src/core/mod.rs) (109 KB) hardcode standard
   profiles (`IsaProfile` in [`src/machine/mod.rs`](../../../src/machine/mod.rs)),
   primary opcodes, and CSR address matching in centralized enums and `match`
   arms. Adding multiple vendor extensions or competing draft-specification
   versions directly into these files couples unrelated extensions and invites
   encoding collisions and regressions.
2. **Dual-path semantic drift between fast execution and single-step.**
   [`src/core/fast.rs`](../../../src/core/fast.rs) (92 KB) and
   [`src/core/fast_fp.rs`](../../../src/core/fast_fp.rs) (15 KB) deliver
   high-throughput unobserved basic-block execution over native RAM alongside
   the normative single-step path in [`src/core/mod.rs`](../../../src/core/mod.rs).
   Duplicating instruction semantics across both paths creates recurring
   divergence risk (already demonstrated by unaligned `ram_base` fault parity
   fixes in PR #275) that becomes unmanageable once custom or draft extensions
   are added.
3. **Unused legacy proc-macro scaffolding.** [`ruscv-macros/src/lib.rs`](../../../ruscv-macros/src/lib.rs)
   is an early prototype targeting a superseded register/error API and is not
   used by any instruction in `src/` (only re-exported by [`src/lib.rs`](../../../src/lib.rs)).
   Expanding a Rust proc-macro DSL for large ISA/CSR tables would trade
   inspectability and build speed for fragile macro expansion.

This ADR defines the semantic contract for:

- composable ISA extension registration and composition-time conflict checks;
- decode overlay precedence and single-source architectural execution;
- table-driven CSR routing and custom CSR banks;
- hard fast-path (`fast.rs` and future JIT) eligibility and bail-out boundaries;
- declarative code-generation policy and retirement of `ruscv-macros`.

Out of scope for this ADR: multi-Hart SMP scheduling, pluggable bus/interconnect
topologies, per-Hart reset/power-domain state machines, RVVI/ISSCMP C ABI
extensions, and specific ISA feature implementations (RVV 1.0, RVA23S64
`PMP`/`Sv48`/`Sv57`/`H`, P-extension drafts, or vendor custom ISAs).

## 2. Decision

### 2.1 Composable ISA specification and composition-time ownership

1. **Base standard profiles remain first-class and backward-compatible.**
   The existing standard profiles (`rv64ima`, `rv64imac`, `rv64imafd`,
   `rv64imafdc`, `rva23-scalar`) keep their exact architectural contracts
   (`misa`, IALIGN, CSR masks, trap behavior, and defaults under
   [ADR-0003](0003-runner-machine-and-platform-ownership.md)).
2. **Extensions attach at composition time and are immutable while running.**
   In alignment with [ADR-0003](0003-runner-machine-and-platform-ownership.md),
   the Machine/Hart composition step assembles the base profile plus zero or
   more registered ISA extensions before execution starts. Extensions cannot be
   registered, unregistered, or mutated mid-turn or mid-run.
3. **Extension descriptor contract.** Every registered extension declares at
   composition time:
   - a unique identifier (name and version/draft tag);
   - its claimed encoding domain(s) (exact `(mask, match)` bit patterns for
     32-bit and/or 16-bit compressed encodings, if any);
   - its claimed 12-bit CSR address(es) or address ranges, if any;
   - whether it owns per-Hart architectural extension state (requiring reset,
     rollback, and optional `mstatus.XS` dirty tracking);
   - whether it declares non-standard architectural extension presence (such as
     `misa.X`, bit 23). Custom extensions MUST NOT silently alter standard
     letter bits in `misa` owned by the base profile.
4. **Deterministic conflict rejection — zero silent shadowing.**
   At composition time, the Machine/Hart validates every registered extension
   against both the base profile and every other registered extension:
   - **Ratified base encodings and CSRs are immutable.** A registered custom or
     draft extension MUST NOT claim an instruction bit pattern or CSR address
     already implemented by the selected base profile.
   - **Registered extensions must be pairwise disjoint.** If two registered
     extensions claim overlapping encoding bit patterns (i.e., there exists at
     least one 16-bit or 32-bit word matching both `(mask, match)` specs) or
     claim the same 12-bit CSR address, composition MUST fail deterministically
     with a configuration error naming the conflicting extensions and encoding
     or CSR address. Registration order MUST NOT silently resolve conflicts.
   - **Unclaimed spaces are open for overlays.** RISC-V standard custom spaces
     (`custom-0` `0001011`, `custom-1` `0101011`, `custom-2` `1011011`,
     `custom-3` `1111011`, standard custom compressed slots) and unclaimed
     draft-extension spaces (e.g., draft P-extension slots not occupied by the
     base profile) may be claimed by registered extensions subject to the
     disjointness rule above.
   - **Unclaimed instructions always trap.** Any bit pattern claimed by neither
     the base profile nor a registered extension raises `IllegalInstruction`
     with `tval` matching the selected profile under
     [ADR-0001](0001-hart-execution-outcome-and-observation.md).

### 2.2 Decode overlay and single-source architectural execution

1. **Two-tier decode precedence with zero standard hot-path tax.**
   Instruction decoding follows a strict two-tier order:
   1. The **standard primary decoder** resolves instructions belonging to the
      selected base profile (preserving current zero-allocation decode cost for
      standard instructions).
   2. Only when the standard primary decoder does not claim the raw encoding
      does the **registered extension decode overlay** inspect the raw bits
      (preserving the exact fetched 16-bit or 32-bit instruction length and
      `IALIGN` legality checks).
2. **Single-source architectural execution inside the Hart step boundary.**
   Every extension instruction executes through the Hart's single-step staged
   transition engine under [ADR-0001](0001-hart-execution-outcome-and-observation.md):
   - `x0` hardwiring to zero, fall-through vs branch PC updates, `IALIGN`
     checks, and `minstret`/`mcycle` accounting remain Hart-owned and explicit.
   - Extension memory accesses MUST pass through the Hart's normal Sv39
     address translation, permission checks, and `PhysicalDataAccess` /
     `PhysicalAtomic` boundary under
     [ADR-0002](0002-physical-access-transaction-and-fault.md). An extension
     MUST NEVER bypass translation or read/write host RAM pointers directly.
   - **All-or-nothing fault precision.** If an extension instruction raises an
     architectural exception or triggers a `SimulatorFailure`, it MUST leave no
     partial GPR, FPR, CSR, per-Hart extension state, or memory mutations
     behind (or obey [ADR-0002](0002-physical-access-transaction-and-fault.md)
     rollback / simulator-failure rules for multi-chunk physical writes).
   - **Observation completeness.** An extension instruction retiring or
     trapping produces the exact same Hart-owned `CommitRecord` / `TrapRecord`
     facts (PC, raw instruction bits, instruction length, GPR/FPR/CSR/memory
     effects, plus any extension-reported architectural state changes) so
     observed execution (DV ISSCMP / commit logging) and unobserved execution
     remain architecturally identical.
3. **Per-Hart extension state lifecycle.**
   - Any architectural state owned by an extension MUST live inside the Hart's
     per-Hart architectural state (never in process-global statics or thread
     locals), preserving multi-instance isolation and future multi-Hart
     instantiation.
   - `Hart::reset`, `Machine::reset`, staged-step rollback on trap/failure, and
     control-plane state replacement MUST reset or roll back extension state
     atomically with base Hart state.
   - When an extension participates in `mstatus.XS` (bits 16:15) state
     tracking, `CsrFile` owns `mstatus.XS` and `mstatus.SD` (bit 63) synthesis
     from extension-reported state status; extensions do not directly rewrite
     `mstatus`.

### 2.3 Table-driven CSR routing and custom CSR banks

1. **Separation of standard CSR core and routed CSR banks.**
   Monolithic CSR dispatch in [`src/csr/mod.rs`](../../../src/csr/mod.rs) splits
   into two layers:
   - **Standard CSR core**: owns all ratified M/S/U CSRs and cross-CSR
     invariants (`mstatus`/`sstatus` shadowing, `mip`/`sip`, `mie`/`sie`,
     `mcycle`/`minstret`, `satp` translation-epoch updates, `menvcfg`/`senvcfg`
     WARL rules, and `fcsr`/`fflags`/`frm` + `mstatus.FS` dirtying).
   - **Routed CSR registry (custom/extension CSR banks)**: maps registered
     12-bit CSR addresses (including RISC-V Privileged Spec standard custom
     ranges: U-mode R/W `0x800–0x8FF`, U-mode RO `0xCC0–0xCFF`, S-mode R/W
     `0x5C0–0x5FF` and `0x9C0–0x9FF`, S-mode RO `0xDC0–0xDFF`, M-mode R/W
     `0x7C0–0x7FF` and `0xBC0–0xBFF`, M-mode RO `0xFC0–0xFFF`, as well as
     unclaimed standard addresses for draft/optional extensions) to their owning
     bank handler.
2. **Centralized architectural access-control gate.**
   Before dispatching ANY CSR access to a registered bank, the Hart's CSR
   router MUST enforce the RISC-V architectural 12-bit CSR encoding rules:
   - **Privilege check (`addr[9:8]`):** current privilege MUST be at least the
     encoded minimum privilege (`00` = U, `01` = S, `11` = M; `10` = H/VS is
     illegal unless a Hypervisor extension is active).
   - **Read-only check (`addr[11:10] == 0b11`):** any CSR instruction with
     write intent (`CSRRW`/`CSRRWI`, or `CSRRS`/`CSRRC`/`CSRRSI`/`CSRRCI` with
     non-zero `rs1`/`uimm`) MUST raise `IllegalInstruction` before reaching the
     bank; read-only `CSRRS`/`CSRRC` with `rs1 == x0` (or `uimm == 0`) remains
     permitted.
   - A registered CSR bank MAY enforce *stricter* preconditions (such as
     `menvcfg`/`senvcfg`/`mcounteren` enables, custom feature gates, or WARL
     field masking), and MUST NEVER weaken the centralized privilege or
     read-only rules.
3. **Explicit side-effect signaling (no hidden back-doors).**
   A CSR bank write returns structured side-effect flags (such as
   `translation_epoch_changed`, `invalidate_fast_cache`, `xs_dirty`) so the
   Hart updates its software TLB, fast block cache, and `mstatus.SD` at one
   centralized point. Banks do not hold mutable references to the TLB, block
   cache, or Platform.
4. **Uniform CSR observation.**
   Every routed bank access produces the same Hart-owned `CsrAccess` metadata
   (`addr`, `wrote`, architectural read/write values) as standard CSRs,
   preserving [ADR-0001](0001-hart-execution-outcome-and-observation.md)
   observation parity and explicit `mcycle`/`minstret` write suppression.

### 2.4 Strict fast-path (`fast.rs` and future JIT) eligibility boundary

1. **Single semantic authority.**
   The single-step architectural path (`RiscvCore` + `Executor` + `CsrFile`) is
   the **sole normative semantic authority**. [`src/core/fast.rs`](../../../src/core/fast.rs)
   (and any future Phase 3 JIT compiler) is strictly an **unobserved,
   semantics-preserving accelerator** over a closed, frozen subset of hot
   standard instructions.
2. **Mandatory exclusion list (always bail to single-step).**
   The following instruction classes MUST NEVER be re-implemented in `fast.rs`
   or JIT and MUST always terminate/bail the fast basic block to single-step:
   - **All registered custom extensions and draft/experimental extensions**
     (e.g., `custom-0..3`, draft P-extension versions).
   - **All CSR instructions** and privileged/system control instructions
     (`ECALL`, `EBREAK`, `MRET`, `SRET`, `WFI`, `SFENCE.VMA`, `FENCE.I`), plus
     cache-block management instructions (`Zicbom`/`Zicboz`).
   - **All exceptions, traps, interrupts, debug-mode halts/single-steps, and
     atomic envelopes (`LR`/`SC`/`AMO`).**
   - **Any observed or non-native run** (commit logger, observer sink, boundary
     hook, remote bitbang/debugger attached, or TLM/custom physical port).
3. **Admission bar for future frozen standard instructions.**
   A future ratified standard instruction may be admitted to `fast.rs` ONLY if:
   - profiling proves it is a genuine hot-path limiter on a representative
     workload;
   - its pure computation is shared through **one single-source function**
     invoked by both single-step and `fast.rs` (zero duplicated arithmetic or
     edge-case logic); and
   - it ships with fast-vs-single-step parity tests covering normal execution,
     boundary inputs, and fault/trap equivalence.
4. **Coherence across fast/slow transitions.**
   When an extension instruction runs via single-step bail-out and writes RAM
   or signals a CSR/control side effect, the Hart runs the exact same
   `FastBlockCache` and `SoftwareTlb` coherence hooks as standard instructions
   so subsequent fast blocks never observe stale decoded instructions or stale
   translations.

### 2.5 Data-driven code generation and retirement of `ruscv-macros`

1. **Retire legacy `ruscv-macros`.**
   [`ruscv-macros/src/lib.rs`](../../../ruscv-macros/src/lib.rs) is an unused
   prototype targeting a superseded API and will be retired in the
   implementation milestone (rather than expanded into a proc-macro ISA DSL).
2. **Prefer declarative tables + `build.rs` when code generation is needed.**
   When future extensions (such as large P-extension draft matrices, RVV decode
   tables, or chip-vendor custom instruction catalogs) warrant code generation,
   `ruscv-sim` uses declarative data files (e.g., TOML or `riscv-opcodes`-style
   bit-pattern specifications) compiled via `build.rs` into plain, inspectable
   Rust decode/CSR/disassembly tables rather than opaque procedural macros.

## 3. Boundaries with ADR-0001 through ADR-0004

| Existing ADR | Contract preserved by ADR-0005 |
| --- | --- |
| [ADR-0001](0001-hart-execution-outcome-and-observation.md) | Extension instructions and routed CSRs execute inside the same atomic Hart step boundary, emit the same Hart-owned commit/trap observation facts, and leave zero partial architectural state on trap or `SimulatorFailure`. |
| [ADR-0002](0002-physical-access-transaction-and-fault.md) | Extension memory accesses traverse standard translation, permission checks, and `PhysicalDataAccess` / `PhysicalAtomic` ports with identical fault normalization and reservation visibility. |
| [ADR-0003](0003-runner-machine-and-platform-ownership.md) | Extension registration and conflict validation happen at Machine/Hart composition time; Runners and Platforms remain unaware of extension decode/CSR internals. |
| [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | Extension instructions retire on normal Hart turns with unchanged virtual-time, interrupt admission, WFI, and stop-boundary semantics. |

## 4. Verification expectations for the implementation milestone

Implementation of this ADR is complete only when verified across component,
Machine, public ELF, and real OS boot levels:

1. **Composition conflict proofs:** unit and Machine-level tests proving
   disjoint registration succeeds, while (a) claiming a ratified base opcode,
   (b) claiming a ratified base CSR, (c) two extensions with overlapping
   `(mask, match)` encodings, and (d) two extensions claiming the same CSR
   address all fail deterministically at composition time.
2. **End-to-end reference test extension:** a test-only custom extension
   (custom instruction + custom CSR bank + per-Hart custom state) exercised on
   the public ELF path proving:
   - exact parity between unobserved (fast-batch bail-out) and observed
     single-step execution;
   - complete ADR-0001 commit/trap observations (`CommitRecord`, `TrapRecord`,
     `CsrAccess`);
   - `x0` immutability, centralized CSR privilege/read-only enforcement before
     bank dispatch, precise trap with zero partial state leaks, and atomic
     reset/rollback;
   - coherent `FastBlockCache` and `SoftwareTlb` invalidation when a custom
     instruction writes code memory or signals a CSR side effect.
3. **Zero standard regression:** full `./scripts/check.sh`,
   `./scripts/test_capi_smoke.sh`, all 183 mutation dry-runs, and
   `./scripts/verify_linux_boot.sh --require-ext4` pass with unchanged cycle
   counts and no measurable regression on Linux 6.12 LTS boot throughput.
