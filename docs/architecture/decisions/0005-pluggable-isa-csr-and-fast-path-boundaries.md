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
and `rva23-scalar`) on native RAM at ~117–122 MIPS without JIT (matching the
pre-optimization baseline cycle-for-cycle), while cross-route native versus
TLM+DMI exact cycle parity is verified on the OpenSBI v1.9 shutdown payload
(`5,152,278` cycles; see [`docs/verification/linux-boot.md`](../../verification/linux-boot.md)).

Evolving the simulator into a long-term silicon-platform foundation — serving
SoC software/driver bring-up, DV lockstep co-simulation (ISSCMP/RVVI), optional
ratified standard extensions (such as RVV 1.0), versioned draft standard
extensions (such as P-extension drafts), and chip-specific `custom-0..3`
extensions — exposes three structural risks in the current Hart implementation:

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

- composable ISA extension registration, space-ownership validation, length
  legality, transaction-budget bounds, and conflict rejection;
- decode overlay precedence, single-source architectural execution, Debug Mode
  program-buffer execution, and per-Hart extension state (`misa.X`, `XS`, `SD`);
- table-driven CSR routing with independent read/write intent and custom CSR
  banks;
- hard fast-path (`fast.rs` and future JIT) eligibility and bail-out boundaries;
- declarative code-generation policy and retirement of `ruscv-macros`.

Out of scope for this ADR: multi-Hart SMP scheduling, pluggable bus/interconnect
topologies, per-Hart reset/power-domain state machines, RVVI/ISSCMP C ABI
extensions, and specific ISA feature implementations (RVV 1.0, RVA23S64
`PMP`/`Sv48`/`Sv57`/`H`, P-extension drafts, or vendor custom ISAs).

## 2. Decision

### 2.1 Composable ISA specification and composition-time validation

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
   - its **extension class**: either **custom (non-standard)** or
     **standard/draft** (citing its RISC-V specification name and version/draft
     tag);
   - its claimed encoding domain(s): each claim specifies a single fixed
     instruction length (`16-bit` or `32-bit`) and an exact `(mask, match)` bit
     pattern;
   - its claimed 12-bit CSR address(es) or address ranges, if any;
   - whether it owns per-Hart architectural extension state and whether that
     state participates in `mstatus.XS` user-context tracking;
   - its **Debug Mode program-buffer eligibility** (see §2.2.4);
   - its **worst-case explicit data-transaction count** per instruction
     (including any snapshot, forward, and rollback physical transactions,
     see §2.1.6).
4. **Space ownership, protected ranges, and instruction-length validation (before pairwise overlap).**
   An unused bit pattern or CSR address in the selected base profile does NOT
   confer vendor ownership. Before checking pairwise overlaps, composition
   MUST validate every claim individually:
   - **Custom (non-standard) instruction space:** on RV64 profiles, every
     custom extension's instruction claim MUST be a 32-bit encoding wholly
     inside RISC-V designated custom major opcodes (`custom-0` `0001011`,
     `custom-1` `0101011`, `custom-2` `1011011`, `custom-3` `1111011`). Because
     RV64C defines no general non-HINT custom 16-bit opcode slots (custom
     compressed shift slots with `shamt[5] = 1` are RV32C-only, and RV64
     compressed HINTs are already decoded by the primary decoder and cannot
     mutate architectural state), custom 16-bit claims on RV64 profiles are
     rejected at composition time.
   - **Custom CSR space:** every custom extension's CSR claim MUST fall wholly
     inside RISC-V Privileged Spec §2.1 designated custom CSR ranges:
     U-mode R/W `0x800–0x8FF`, U-mode RO `0xCC0–0xCFF`, S-mode R/W
     `0x5C0–0x5FF` and `0x9C0–0x9FF`, S-mode RO `0xDC0–0xDFF`, M-mode R/W
     `0x7C0–0x7FF` and `0xBC0–0xBFF`, M-mode RO `0xFC0–0xFFF`.
   - **Standard/draft extension space:** a standard/draft extension MAY claim
     only the designated standard/draft opcode and CSR slots defined by its
     named specification and version that are not already occupied by the
     selected base profile.
   - **Protected spaces (always rejected for custom claims and protected from accidental collision):**
     - Debug-reserved CSRs (`0x7B0–0x7BF`, including `dcsr`/`dpc`/`dscratch0`/`dscratch1`,
       and trigger CSRs `0x7A0–0x7AF`);
     - Hypervisor/VS CSR privilege class (`addr[9:8] == 0b10`), which remains
       unavailable and illegal throughout this H-excluded milestone;
     - Disabled standard instructions belonging to unenabled standard
       extensions (e.g., FP opcodes on `rv64ima`);
     - Standard `HINT` encodings (which retire as architecturally defined NOPs
       in base profiles and must not be silently hijacked by custom claims).
   - **Instruction-length prefix and profile legality across the entire masked domain:**
     - A `16-bit` claim MUST constrain `bits[1:0] != 0b11` for every bit pattern
       matched by `(mask, match)` AND MUST be **rejected** on `IALIGN = 32`
       profiles (`rv64ima`, `rv64imafd`), where word fetch (`src/core/mod.rs`)
       never decodes 16-bit parcels.
     - A `32-bit` claim MUST constrain `bits[1:0] == 0b11` and
       `bits[4:2] != 0b111` (standard 32-bit length prefix) for every bit
       pattern matched by `(mask, match)`. Any mask that spans compressed
       quadrants (`bits[1:0] != 0b11`) and 32-bit space (`bits[1:0] == 0b11`),
       or spans >32-bit prefixes (`bits[4:2] == 0b111`), MUST be rejected
       because it has no single valid instruction length.
5. **Deterministic conflict rejection — zero silent shadowing.**
   After individual space and length validation:
   - **Ratified base encodings and CSRs are immutable.** No registered
     extension may claim an instruction bit pattern or CSR address already
     implemented by the selected base profile.
   - **Registered extensions must be pairwise disjoint.** If two registered
     extensions claim overlapping encoding bit patterns (there exists at least
     one 16-bit or 32-bit word matching both `(mask, match)` specs) or claim
     the same 12-bit CSR address, composition MUST fail deterministically with
     a configuration error naming the conflicting extensions and encoding or
     CSR address. Registration order MUST NOT silently resolve conflicts.
6. **Turn transaction-budget validation (ADR-0004 alignment).**
   [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) relies on
   a fixed per-profile worst-case physical-transaction bound per turn (`18` for
   legacy profiles, `33` for `rva23-scalar`, covering fetch, Sv39 page walks,
   A/D updates, data accesses, and rollback). At composition time, the Machine
   MUST compute each extension's worst-case turn transaction total (instruction
   fetch + page walks + A/D updates + declared extension data/rollback
   transactions) and either verify it fits within the selected profile's
   `TurnCompletionBound` or **deterministically reject** that composition on
   bounded/TLM routes. An extension MUST NEVER exceed the active turn bound at
   runtime.
7. **Deterministic `misa.X` synthesis and WARL immutability.**
   - `misa.X` (bit 23) is **derived deterministically at composition time**:
     `1` if and only if at least one **custom (non-standard)** extension is
     registered on the Hart, and `0` otherwise.
   - Standard `misa` letter bits remain exclusively owned by the base profile
     and standard extensions; custom extensions never modify standard letter
     bits.
   - `misa` remains read-only WARL across guest writes (returning the fixed
     composed `misa` value unchanged) and retains that composed value across
     `RiscvCore::reset`, `Machine::fresh_reset`, and `ndmreset` reloads.

### 2.2 Decode overlay, single-source execution, and Debug Mode

1. **Two-tier decode precedence with zero standard hot-path tax.**
   Instruction decoding follows a strict two-tier order:
   1. The **standard primary decoder** resolves instructions belonging to the
      selected base profile (preserving current zero-allocation decode cost for
      standard instructions).
   2. Only when the standard primary decoder does not claim the raw encoding
      does the **registered extension decode overlay** inspect the raw bits
      (preserving the exact fetched 16-bit or 32-bit instruction length and
      `IALIGN` legality checks).
   - **Unclaimed vs owned-but-rejected distinction:** an encoding claimed by
     neither the base profile nor any registered extension is an unclaimed
     decode miss and traps `IllegalInstruction`. An encoding claimed by a
     registered extension that is rejected at execute time (due to privilege,
     disabled state such as `XS == Off`, custom feature gate, or invalid
     operand) also traps `IllegalInstruction` with the same profile-compliant
     original bits, instruction length, and `tval` (per `src/core/mod.rs`),
     while remaining distinct from an unclaimed decode miss.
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
   - **Fault precision, implicit translation effects, and failure boundaries:**
     - On an architectural exception (illegal operand, privilege violation,
       translation fault, or single-access target rejection), the instruction
       retires nothing and leaves **zero partial explicit architectural
       effects** (GPR, FPR, CSR, per-Hart extension state, or data store).
     - Consistent with [ADR-0001](0001-hart-execution-outcome-and-observation.md),
       an **implicit Sv39 hardware PTE A/D update** committed during address
       translation MUST remain visible (and reported in observation /
       reservation tracking) even when the subsequent data access faults.
     - Consistent with [ADR-0002](0002-physical-access-transaction-and-fault.md),
       if a multi-chunk physical write encounters a late target rejection and
       restoration succeeds, the guest trap enters with restored backing bytes
       and zero staged architectural write observations; if restoration fails
       or an external target reports unknown completion, the Hart MUST stop
       with `SimulatorFailure` (entering uncertain-completion quarantine when
       applicable) rather than promising backing memory was restored or
       entering a guest trap.
   - **Observation completeness (guest execution).** A guest extension
     instruction retiring or trapping after fetch produces the exact same
     Hart-owned `CommitRecord` / `TrapRecord` facts (PC, raw instruction bits,
     instruction length 2 or 4 when fetched, GPR/FPR/CSR/memory effects, plus
     any extension-reported architectural state changes) so observed execution
     (DV ISSCMP / commit logging) and unobserved execution remain
     architecturally identical. Fetch faults (including a second-parcel fetch
     fault on a page-straddling 32-bit instruction) preserve `src/core/mod.rs`
     semantics: `xepc = pc`, `xtval = pc + 2` for the faulting second parcel,
     and `None` for both raw instruction bits and instruction length.
3. **Per-Hart extension state lifecycle and `mstatus.XS` / `SD` synthesis.**
   - Any architectural state owned by an extension MUST live inside the Hart's
     per-Hart architectural state (never in process-global statics or thread
     locals), preserving multi-instance isolation and future multi-Hart
     instantiation.
   - `RiscvCore::reset`, `Machine::fresh_reset`, `ndmreset` reloads,
     staged-step rollback on trap/failure, and control-plane state replacement
     MUST reset or roll back extension state atomically with base Hart state.
   - **Deterministic `mstatus.XS` and `mstatus.SD` synthesis:**
     - Each stateful user-context extension reports its own 2-bit status
       (`Off = 0`, `Initial = 1`, `Clean = 2`, `Dirty = 3`), initialized at
       reset and transitioned to `Dirty` on architectural mutation.
     - `CsrFile` synthesizes `mstatus.XS` (bits 16:15) as a read-only aggregate
       across all registered stateful user-context extensions (`Off` when none
       are registered; otherwise the RISC-V Privileged Spec §3.1.6.6 aggregate:
       `Dirty` if any bank is `Dirty`, else `Clean` if any is `Clean`, else
       `Initial` if any is `Initial`, else `Off`).
     - `CsrFile` synthesizes `mstatus.SD` (bit 63) as `1` if and only if at
       least one of `FS == Dirty`, `XS == Dirty`, or (when implemented)
       `VS == Dirty`. Cleaning a custom extension bank while `FS` is already
       `Dirty` MUST leave `mstatus.SD == 1`. Extensions never write `mstatus`
       directly.
4. **Debug Mode program-buffer execution (separate from guest retirement).**
   Because the Hart decoder also serves DM-supplied program-buffer instructions
   while halted in Debug Mode ([ADR-0001 2026-10-28 amendment](0001-hart-execution-outcome-and-observation.md#2026-10-28-amendment-program-buffer-debug-execution),
   `src/core/mod.rs`), extension execution in the program buffer MUST follow
   Debug Mode semantics rather than guest-turn retirement:
   - Each extension explicitly declares whether its instructions and CSRs are
     **program-buffer eligible** (default: eligible for non-control-transfer
     register/CSR/data ops that obey Debug Mode rules; disallowed if the
     extension marks itself guest-only or performs control transfer).
   - A completed program-buffer extension instruction produces **no guest
     `CommitRecord` or `TrapRecord`**, does **not** increment `mcycle` or
     `minstret`, and commits its register/CSR/extension-state/memory effects
     under Debug Mode rules.
   - An exception or disallowed extension instruction in the program buffer
     terminates the debug command (`cmderr = 3`), preserves guest trap CSRs
     (`mcause`, `mepc`, `mtval`, `mstatus`), preserves any earlier completed
     program-buffer effects, and emits no guest trap or retirement record.

### 2.3 Table-driven CSR routing and custom CSR banks

1. **Separation of standard CSR core and routed CSR banks.**
   Monolithic CSR dispatch in [`src/csr/mod.rs`](../../../src/csr/mod.rs) splits
   into two layers:
   - **Standard CSR core**: owns all ratified M/S/U CSRs and cross-CSR
     invariants (`mstatus`/`sstatus` shadowing, `mip`/`sip`, `mie`/`sie`,
     `mcycle`/`minstret`, `satp` translation-epoch updates, `menvcfg`/`senvcfg`
     WARL rules, `misa` composed WARL value, and `fcsr`/`fflags`/`frm` +
     `mstatus.FS`/`XS`/`SD` synthesis).
   - **Routed CSR registry (custom/extension CSR banks)**: maps validated
     12-bit CSR addresses (per §2.1.4) to their owning bank handler.
2. **Centralized architectural access-control gate.**
   Before dispatching ANY CSR access to a registered bank, the Hart's CSR
   router MUST enforce the RISC-V architectural 12-bit CSR encoding rules:
   - **Privilege check (`addr[9:8]`):** current privilege MUST be at least the
     encoded minimum privilege (`00` = U, `01` = S, `11` = M; `10` = H/VS is
     always illegal in this H-excluded milestone).
   - **Read-only check (`addr[11:10] == 0b11`):** any CSR instruction with
     write intent (`CSRRW`/`CSRRWI`, or `CSRRS`/`CSRRC`/`CSRRSI`/`CSRRCI` with
     non-zero `rs1`/`uimm`, even when `regs[rs1] == 0`) MUST raise
     `IllegalInstruction` before reaching the bank; read-only `CSRRS`/`CSRRC`
     with `rs1 == x0` (or `uimm == 0`) remains permitted.
   - A registered CSR bank MAY enforce *stricter* preconditions (such as
     `menvcfg`/`senvcfg`/`mcounteren` enables, custom feature gates, or WARL
     field masking), and MUST NEVER weaken the centralized privilege or
     read-only rules.
3. **Independent read and write intent (Zicsr side-effect fidelity).**
   Per the RISC-V Zicsr specification, routed CSR banks MUST NOT be driven
   through a naive read-then-write wrapper that always reads before writing:
   - `CSRRW` / `CSRRWI` with `rd == x0` MUST **write without invoking a bank
     read** (zero read side effects).
   - `CSRRW` / `CSRRWI` with `rd != x0` invokes one read followed by one write.
   - `CSRRS` / `CSRRC` / `CSRRSI` / `CSRRCI` with `rs1 == x0` (or `uimm == 0`)
     invokes **one read and zero writes**.
   - `CSRRS` / `CSRRC` with `rs1 != x0` (even when `regs[rs1] == 0`) or
     `CSRRSI` / `CSRRCI` with `uimm != 0` invokes one read followed by one
     write (after passing the centralized read-only gate).
   - **Observation without extra reads:** `CsrAccess` observation metadata
     (`addr`, `wrote`, architectural values) MUST be populated directly from
     the values exchanged during the architectural read/write operations —
     enabling observation MUST NEVER issue additional reads to a CSR bank.
4. **Explicit side-effect signaling (no hidden back-doors).**
   A CSR bank write returns structured side-effect flags (such as
   `translation_epoch_changed`, `invalidate_fast_cache`, `xs_status_changed`)
   so the Hart updates its software TLB, fast block cache, and
   `mstatus.XS`/`SD` at one centralized point. Banks do not hold mutable
   references to the TLB, block cache, or Platform.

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
   (including across `fp_hint` / FP-retry transitions) so subsequent fast
   blocks never observe stale decoded instructions or stale translations.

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
| [ADR-0001](0001-hart-execution-outcome-and-observation.md) | Guest extension instructions and routed CSRs execute inside the atomic Hart step boundary, emit Hart-owned commit/trap facts (preserving committed implicit PTE A/D updates on late data faults), and leave zero partial explicit state on trap; program-buffer extension instructions follow the 2026-10-28 debug-execution rules with zero guest retirement records. |
| [ADR-0002](0002-physical-access-transaction-and-fault.md) | Extension memory accesses traverse standard translation, permission checks, and `PhysicalDataAccess` / `PhysicalAtomic` ports with identical fault normalization, reservation visibility, and multi-chunk rollback / unknown-completion `SimulatorFailure` quarantine. |
| [ADR-0003](0003-runner-machine-and-platform-ownership.md) | Extension registration, space/length validation, `misa.X` synthesis, and conflict checks happen at Machine/Hart composition time; Runners and Platforms remain unaware of extension decode/CSR internals. |
| [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | Every admitted extension's worst-case physical-transaction count fits within the selected profile's `TurnCompletionBound` (`18` or `33`) on bounded routes (or composition is rejected), preserving grant accounting, WFI, interrupt admission, and stop boundaries. |

## 4. Verification expectations for the implementation milestone

Implementation of this ADR is complete only when verified across component,
Machine, public ELF, and real OS boot levels:

1. **Composition, space-ownership, length, and turn-budget proofs:** unit and
   Machine tests proving disjoint registration succeeds, while all of the
   following fail deterministically at composition time:
   - custom claim outside designated custom opcode/CSR space (including
     protected debug/trigger CSRs `0x7A0–0x7BF`, `addr[9:8] == 0b10` H/VS CSRs,
     disabled standard opcodes, and standard `HINT`s);
   - 16-bit claim on `IALIGN = 32` profiles (`rv64ima`, `rv64imafd`), or a
     mask spanning compressed (`bits[1:0] != 0b11`) and 32-bit
     (`bits[1:0] == 0b11`) / >32-bit prefixes;
   - claiming a ratified base opcode or ratified base CSR;
   - pairwise overlapping `(mask, match)` domains or duplicate 12-bit CSR
     addresses;
   - an extension whose worst-case transaction count exceeds the selected
     profile's `TurnCompletionBound` on a bounded/TLM route.
2. **CSR routing, Zicsr side-effect counts, and `misa.X`/`XS`/`SD` proofs:**
   - counting-bank tests verifying exact `(read_count, write_count)` with zero
     extra reads when observation is enabled:
     - `CSRRW[I] rd=x0` on a writable CSR: `(0, 1)`;
     - `CSRRW[I] rd!=x0` on a writable CSR: `(1, 1)`;
     - `CSRRS/C rs1=x0` (or `CSRRSI/CI uimm=0`) on a writable or RO CSR: `(1, 0)`;
     - `CSRRS/C rs1!=x0` with `regs[rs1] == 0` on a writable CSR: `(1, 1)`;
     - `CSRRS/C rs1!=x0` with `regs[rs1] == 0` (or `CSRRW[I]`) on a read-only
       CSR (`addr[11:10] == 0b11`): `(0, 0)` with `IllegalInstruction` raised
       by the centralized gate before bank dispatch;
   - centralized privilege rejection before bank dispatch and coherent
     TLB/fast-cache invalidation on CSR side-effect flags;
   - two stateful custom banks aggregating into `mstatus.XS`, guest `misa`
     WARL writes and resets preserving composed `misa.X`, and `FS == Dirty`
     keeping `mstatus.SD == 1` when a custom bank transitions to `Clean`.
3. **End-to-end reference test extension (guest, fault, rollback, unknown completion, and Debug Mode):**
   a test-only reference extension (32-bit custom instructions in `custom-0..3`
   + custom CSR bank + per-Hart custom state) exercised on the public ELF path
   proving:
   - exact fast-vs-single-step parity, complete `CommitRecord`/`TrapRecord`/`CsrAccess`
     facts, `x0` immutability, original bits/length/profile-specific illegal
     `tval` (for both unclaimed and owned-but-rejected instructions), and a
     second-parcel fetch fault on a page-straddling 32-bit custom instruction
     recording `xepc = pc`, `xtval = pc + 2`, and `None` for both raw
     instruction bits and instruction length;
   - late guest data fault after a committed Sv39 PTE A/D update (verifying the
     A/D update persists in memory, observation, and reservation tracking while
     explicit extension state is untouched), multi-chunk target rejection with
     failed rollback (verifying `SimulatorFailure` before guest trap), and
     first-write unknown external completion (verifying `SimulatorFailure`,
     zero guest trap or retirement records, and blocking the next deterministic
     grant while completion remains unresolved);
   - DM program-buffer completion and rejection (`cmderr = 3`, guest trap CSRs
     and earlier debug effects preserved, zero guest commit/trap records).
4. **Observable fast-path fallback and zero throughput regression:**
   - direct native `run_fast_batch` proof retiring a standard prefix, stopping
     at the extension PC, executing the extension once in single-step (also
     verified with `fp_hint` set), and resuming fast execution cleanly across a
     cached-code rewrite and a translation-changing custom CSR write;
   - full `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, all 183
     mutation dry-runs, `./scripts/verify_linux_boot.sh --require-ext4`, and
     5-run interleaved release Linux 6.12 boot comparison (RV64GC and
     RVA23-scalar) with exact cycle counts and no regression against the
     pre-milestone baseline.
