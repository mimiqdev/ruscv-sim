# ADR-0005: Pluggable ISA, Decode Overlay, CSR Routing, and Fast-Path Execution Boundaries

| Field | Value |
| --- | --- |
| Status | Accepted |
| Authority | Normative semantic contract; not an implementation-status claim |
| Date | 2026-12-09 |
| Accepted | 2026-12-09 |
| Owner | Hart ISA, decode, and CSR architecture |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) |
| Supersedes | None (extends [ADR-0003](0003-runner-machine-and-platform-ownership.md) Machine composition additively via a Rust-only registration seam) |

> This is a documentation-only decision. It defines semantic boundaries,
> registration and conflict rules, CSR routing guarantees, fast-path
> eligibility invariants, and code-generation policy for extensible ISA/CSR
> support. This documentation PR changes no code (the public Rust API
> additions and cleanups planned for the implementation milestone are
> summarized in §5); it does not prescribe concrete trait signatures or wire
> formats, and does not claim that these boundaries are implemented yet.

## 1. Context and scope

With [ADR-0001](0001-hart-execution-outcome-and-observation.md) through
[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) implemented,
`ruscv-sim` boots real upstream OpenSBI v1.9 and Linux 6.12 LTS (`rv64imafdc`
and `rva23-scalar`) on native RAM at ~120 MIPS without JIT, while cross-route
native versus TLM+DMI exact cycle parity is verified on the OpenSBI v1.9
shutdown payload (`5,152,278` cycles; see [`docs/verification/linux-boot.md`](../../verification/linux-boot.md)).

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
   arms. Today [`src/decode/mod.rs`](../../../src/decode/mod.rs) classifies by
   7-bit major opcode regardless of profile and defers sub-encoding rejection
   to execute time. Adding multiple vendor extensions or competing draft-spec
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
   used by any instruction in `src/` (only glob-re-exported by
   [`src/lib.rs`](../../../src/lib.rs)). Expanding a Rust proc-macro DSL for
   large ISA/CSR tables would trade inspectability and build speed for fragile
   macro expansion.

This ADR defines the semantic contract for:

- composable ISA extension registration (public Rust Machine/Hart composition
  API only), exact-encoding base-profile authority, space-ownership validation,
  length legality, per-turn transaction budgeting, and conflict rejection;
- two-tier decode overlay precedence, single-source architectural execution,
  Debug Mode program-buffer execution, and per-Hart extension state (`misa.X`,
  `mstatus`/`sstatus` `XS` & `SD`);
- table-driven CSR routing with independent read/write intent, returned
  legalized write values, and custom CSR banks;
- hard fast-path (`fast.rs` and future JIT) eligibility and bail-out boundaries;
- declarative code-generation policy and retirement of `ruscv-macros`.

Out of scope for this ADR: multi-Hart SMP scheduling, pluggable bus/interconnect
topologies, per-Hart reset/power-domain state machines, CLI `--isa` additions,
C ABI / RVVI extensions, and specific ISA feature implementations (RVV 1.0,
RVA23S64 `PMP`/`Sv48`/`Sv57`/`H`, P-extension drafts, or vendor custom ISAs).

## 2. Decision

### 2.1 Composable ISA specification and composition-time validation

1. **Base standard profiles remain first-class and backward-compatible.**
   The existing standard profiles (`rv64ima`, `rv64imac`, `rv64imafd`,
   `rv64imafdc`, `rva23-scalar`) keep their exact architectural contracts
   (`misa`, IALIGN, CSR masks, trap behavior, CLI `--isa` surface, and defaults
   under [ADR-0003](0003-runner-machine-and-platform-ownership.md)).
2. **Rust-only composition-time registration, immutable while running.**
   In alignment with [ADR-0003](0003-runner-machine-and-platform-ownership.md),
   extensions attach through a **public Rust Machine/Hart composition API**
   (no CLI flags or C ABI changes in this milestone) before execution starts.
   Once composed, the extension set is immutable for the lifetime of that
   installed configuration and cannot be mutated mid-turn or mid-run.
3. **Extension descriptor contract.** Every registered extension declares at
   composition time:
   - a unique identifier (name and version/draft tag);
   - its **extension class**: either **custom (non-standard)** or
     **standard/draft** (citing its RISC-V specification name and version/draft
     tag, plus any standard `misa` letter bit if ratified and applicable);
   - its claimed encoding domain(s): each claim specifies a single fixed
     instruction length (`16-bit` or `32-bit`) and an exact `(mask, match)` bit
     pattern;
   - its claimed 12-bit CSR address(es) or address ranges, if any;
   - whether it owns per-Hart architectural extension state and whether that
     state participates in `mstatus.XS` user-context tracking;
   - its **Debug Mode program-buffer eligibility** (see §2.2.4);
   - its **per-instruction worst-case physical-access footprint**:
     - `max_data_translations`: maximum number of **data-side Sv39
       translation invocations** one instruction can perform (counting every
       invocation, including repeated walks to the same page on bounded/TLM
       routes where no software TLB is active); and
     - `max_data_transactions`: maximum explicit data-access, snapshot, and
       rollback physical transactions one instruction can issue (see §2.1.6).
4. **Authoritative base-occupied oracle, space ownership, and length validation (before pairwise overlap).**
   An unused bit pattern or CSR address in the selected base profile does NOT
   confer vendor ownership. Composition relies on an explicit, testable
   **per-profile base-occupied encoding and CSR oracle** defined at
   **exact-encoding granularity** (not 7-bit major opcode granularity) for each
   `IsaProfile`. Before checking pairwise overlaps, composition validates every
   claim individually:
   - **Custom (non-standard) instruction space:** on RV64 profiles, every
     custom extension's instruction claim MUST be a 32-bit encoding wholly
     inside RISC-V designated custom major opcodes (`custom-0` `0001011`,
     `custom-1` `0101011`, `custom-2` `1011011`, `custom-3` `1111011`; note
     that the Unprivileged Spec marks `custom-2`/`custom-3` as reserved for
     possible future RV128 use, while permitting them on RV64). Because RV64C
     defines no general non-HINT custom 16-bit opcode slots (compressed shift
     slots with `shamt[5] = 1` are RV32C-only), custom 16-bit claims on RV64
     profiles are rejected at composition time. Excluding RV64I and RV64C
     custom `HINT` encodings from custom claims is a **deliberate policy
     choice** for this milestone because the primary decoder already retires
     standard and custom HINTs as NOPs without architectural state mutation.
   - **Custom CSR space:** every custom extension's CSR claim MUST fall wholly
     inside RISC-V Privileged Spec §2.1 designated custom CSR ranges:
     U-mode R/W `0x800–0x8FF`, U-mode RO `0xCC0–0xCFF`, S-mode R/W
     `0x5C0–0x5FF` and `0x9C0–0x9FF`, S-mode RO `0xDC0–0xDFF`, M-mode R/W
     `0x7C0–0x7FF` and `0xBC0–0xBFF`, M-mode RO `0xFC0–0xFFF`. Consequently,
     custom extensions can never claim standard CSRs, disabled standard
     opcodes, standard HINTs, debug/trigger CSRs (`0x7A0–0x7BF`), or
     Hypervisor/VS CSRs (`addr[9:8] == 0b10`).
   - **Standard / draft standard extension space:** a named standard or draft
     extension MAY claim ONLY the designated opcode and CSR slots defined by
     its cited specification and version that are NOT already occupied by the
     selected base profile's exact-encoding / CSR oracle (allowing future
     ratified/draft modules such as RVV in `OP-V`/`LOAD-FP`/`STORE-FP`, P-draft
     encodings in `OP`/`OP-IMM`, or `Sdtrig` trigger CSRs `0x7A0–0x7AF` to
     mount cleanly; standard `HINT` encodings such as `ORI`/`ADD` with `rd=x0`
     are base-occupied in the exact-encoding oracle and can be repurposed only
     by a base-profile change). Internal Debug Module CSRs (`0x7B0–0x7BF`,
     e.g., `dcsr`/`dpc`/`dscratch0`/`dscratch1`) remain exclusively owned by
     the Debug Module, and Hypervisor/VS CSRs (`addr[9:8] == 0b10`) remain
     unavailable/illegal until a dedicated Hypervisor milestone activates
     H-mode.
   - **Instruction-length prefix and profile legality across the entire masked domain:**
     - A `16-bit` claim (permitted only for standard/draft compressed
       extensions on RV64) MUST constrain `bits[1:0] != 0b11` for every bit
       pattern matched by `(mask, match)` AND MUST be **rejected** on
       `IALIGN = 32` profiles (`rv64ima`, `rv64imafd`), where word fetch
       (`src/core/mod.rs`) never decodes 16-bit parcels.
     - A `32-bit` claim MUST constrain `bits[1:0] == 0b11` and
       `bits[4:2] != 0b111` (standard 32-bit length prefix) for every bit
       pattern matched by `(mask, match)`. Any mask that spans compressed
       quadrants (`bits[1:0] != 0b11`) and 32-bit space (`bits[1:0] == 0b11`),
       or spans >32-bit prefixes (`bits[4:2] == 0b111`), MUST be rejected
       because it has no single valid instruction length.
5. **Deterministic conflict rejection — zero silent shadowing.**
   After individual space and length validation:
   - **Base-profile exact encodings and CSRs are immutable.** No registered
     extension may claim an exact instruction bit pattern or CSR address
     already present in the selected base profile's oracle.
   - **Registered extensions must be pairwise disjoint.** If two registered
     extensions claim overlapping encoding bit patterns (there exists at least
     one 16-bit or 32-bit word matching both `(mask, match)` specs) or claim
     the same 12-bit CSR address, composition MUST fail deterministically with
     a configuration error naming the conflicting extensions and encoding or
     CSR address. Registration order MUST NOT silently resolve conflicts.
6. **Per-turn physical-transaction budgeting (ADR-0004 alignment).**
   [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) computes
   `TurnCompletionBound` (a time bound in [`src/blocking/mod.rs`](../../../src/blocking/mod.rs))
   from the selected profile's maximum guest physical transactions per turn:
   `MAX_GUEST_TRANSACTIONS_PER_TURN = 18` for legacy profiles and
   `RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN = 33` for `rva23-scalar`.
   - **Composition-time arithmetic:** for every registered extension, the
     Machine computes the worst-case physical-transaction total per turn:
     `worst_case_fetch + max_data_translations * 5 + max_data_transactions`,
     where `worst_case_fetch` is `12` on `IALIGN = 16` profiles (two straddling
     parcels, each up to 3 walk reads + 2 A/D LR/SC + 1 fetch read) or `6` on
     `IALIGN = 32` profiles, and each data-side Sv39 translation invocation
     (including repeated walks to the same page) costs at most `5` transactions
     (3 walk reads + 2 A/D LR/SC).
   - **Bounded / TLM routes:** composition MUST reject any extension whose
     computed total exceeds the selected profile's per-turn transaction limit
     (`18` or `33`). Note that on `IALIGN = 16` legacy profiles (`18`), a
     straddling fetch (`12`) leaves at most `6` transactions (one translated
     single-chunk access); multi-access or snapshot/rollback extensions
     therefore require `rva23-scalar` (`33`) or an explicit future
     [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)
     amendment (for example, before mounting RVV on bounded routes).
   - **Runtime enforcement & unbounded native routes:** on bounded/TLM routes,
     the physical-access / grant accounting layer stops with `SimulatorFailure`
     if a turn exceeds either the extension's declared data-side transaction
     budget (`max_data_translations * 5 + max_data_transactions`) or the active
     per-turn profile limit (`18` or `33`). On unbounded native routes (where
     no `TurnCompletionBound` applies), an extension whose declared total
     exceeds the bounded limit may run only when explicitly composed for
     native-only execution; bounded/TLM composition rejects it
     deterministically.
7. **Deterministic `misa` synthesis and WARL immutability.**
   - **`misa.X` (bit 23):** derived deterministically at composition time as `1`
     if and only if at least one **custom (non-standard)** extension is
     registered on the Hart, and `0` otherwise. Draft standard extensions (such
     as P-extension drafts) do NOT set `misa.X` and do NOT set standard `misa`
     letter bits unless authorized by a dedicated profile/spec amendment.
   - **Standard `misa` letter bits:** owned exclusively by the base profile and
     ratified optional standard extensions (for example, a future RVV 1.0 module
     declaring `misa.V`); custom extensions never alter standard letter bits.
   - **WARL & reset invariance:** `misa` remains read-only WARL across guest
     writes (returning the fixed composed `misa` value unchanged) and preserves
     that composed value across `RiscvCore::reset`, `Machine::fresh_reset`, and
     `ndmreset` reloads.

### 2.2 Decode overlay, single-source execution, and Debug Mode

1. **Exact-encoding two-tier decode precedence with zero standard hot-path tax.**
   Instruction decoding operates at **exact-encoding, per-profile granularity**:
   1. The **standard primary decoder** resolves valid instructions belonging to
      the selected `IsaProfile` (preserving zero heap allocation and zero
      overlay lookup on the hot path of every enabled standard instruction).
   2. Whenever the raw fetched bits (16-bit or 32-bit, preserving `IALIGN`
      legality) are **not claimed as a valid, enabled instruction by the
      selected base profile** — whether because of an unmapped major opcode
      (`custom-0..3`) OR because of an unimplemented/reserved sub-encoding
      (`funct3`/`funct7`/`funct12`/format) inside a shared standard major
      opcode (`OP`, `OP-IMM`, `LOAD-FP`, `STORE-FP`, `SYSTEM`, etc.) — the Hart
      consults the **registered extension decode overlay**.
   - **Illegal-instruction trapping:** both an unclaimed encoding and a claimed
     extension encoding rejected at execute time (due to privilege, disabled
     extension state where the extension's own status is `Off` or its custom
     enable bit is clear, or an illegal operand) raise `IllegalInstruction`
     with the identical profile-compliant original bits, instruction length,
     and `tval` (per [`src/core/mod.rs`](../../../src/core/mod.rs)).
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
       or an external target reports unknown completion (including on the first
       write before rollback applies), the Hart MUST stop with
       `SimulatorFailure`, emit no guest trap or retirement record, and block
       the next deterministic grant while completion remains unresolved
       ([ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)).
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
3. **Per-Hart extension state lifecycle and `mstatus`/`sstatus` `XS` & `SD` synthesis.**
   - Any architectural state owned by an extension MUST live inside the Hart's
     per-Hart architectural state (never in process-global statics or thread
     locals), preserving multi-instance isolation and future multi-Hart
     instantiation.
   - `RiscvCore::reset`, `Machine::fresh_reset`, `ndmreset` reloads,
     staged-step rollback on trap/failure, and control-plane state replacement
     MUST reset or roll back extension state atomically with base Hart state.
   - **Deterministic `XS` and `SD` synthesis (both `mstatus` and `sstatus`):**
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
       `Dirty` MUST leave `SD == 1`. `sstatus.XS` and `sstatus.SD` mirror the
       synthesized `mstatus` values. Extensions never write `mstatus`/`sstatus`
       directly.
4. **Debug Mode program-buffer execution (separate from guest retirement).**
   Because the Hart decoder also serves DM-supplied program-buffer instructions
   while halted in Debug Mode ([ADR-0001 2026-10-28 amendment](0001-hart-execution-outcome-and-observation.md#2026-10-28-amendment-program-buffer-debug-execution),
   [`src/core/mod.rs`](../../../src/core/mod.rs)), extension execution in the
   program buffer MUST follow Debug Mode semantics rather than guest-turn
   retirement:
   - Each extension explicitly declares whether its instructions and CSRs are
     **program-buffer eligible**. Aligning with `debug_forbidden` in
     [`src/core/mod.rs`](../../../src/core/mod.rs), default eligibility covers
     register/CSR/data operations and **excludes control transfers,
     PC-dependent operations (such as `AUIPC`-like encodings), and
     privilege-changing operations** (as well as any extension explicitly
     marked guest-only).
   - A completed program-buffer extension instruction produces **no guest
     `CommitRecord` or `TrapRecord`**, does **not** auto-increment `mcycle` or
     `minstret` (because `dcsr.stopcount` is fixed at `1` in
     [`src/core/debug_mode.rs`](../../../src/core/debug_mode.rs); explicit
     counter writes from the program buffer still take effect), and commits its
     register/CSR/extension-state/memory effects under Debug Mode rules.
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
     `mstatus`/`sstatus` `FS`/`XS`/`SD` synthesis).
   - **Routed CSR registry (custom/extension CSR banks)**: maps validated
     12-bit CSR addresses (per §2.1.4) to their owning bank handler.
2. **Centralized architectural access-control gate.**
   Before dispatching ANY CSR access to a registered bank, the Hart's CSR
   router MUST enforce the RISC-V architectural 12-bit CSR encoding rules:
   - **Privilege check (`addr[9:8]`):** current privilege MUST be at least the
     encoded minimum privilege (`00` = U, `01` = S, `11` = M; `10` = H/VS is
     always illegal until a Hypervisor extension activates H-mode).
   - **Read-only check (`addr[11:10] == 0b11`):** any CSR instruction with
     write intent (`CSRRW`/`CSRRWI`, or `CSRRS`/`CSRRC`/`CSRRSI`/`CSRRCI` with
     non-zero `rs1`/`uimm`, even when `regs[rs1] == 0`) MUST raise
     `IllegalInstruction` before reaching the bank; read-only `CSRRS`/`CSRRC`
     with `rs1 == x0` (or `uimm == 0`) remains permitted.
   - A registered CSR bank MAY enforce *stricter* preconditions (such as
     `menvcfg`/`senvcfg`/`mcounteren` enables, custom feature gates, or WARL
     field masking), and MUST NEVER weaken the centralized privilege or
     read-only rules.
3. **Independent read/write intent, returned legalized write value, and observation representation.**
   Per the RISC-V Zicsr specification, routed CSR banks MUST NOT be driven
   through a read-before-write + post-write-re-read helper (such as the current
   wrapper in [`src/csr/mod.rs`](../../../src/csr/mod.rs)):
   - `CSRRW` / `CSRRWI` with `rd == x0` MUST **write without invoking a bank
     read** (`0` reads, `1` write — zero read side effects).
   - `CSRRW` / `CSRRWI` with `rd != x0` invokes **one read followed by one
     write** (`1` read, `1` write).
   - `CSRRS` / `CSRRC` / `CSRRSI` / `CSRRCI` with `rs1 == x0` (or `uimm == 0`)
     invokes **one read and zero writes** (`1` read, `0` writes).
   - `CSRRS` / `CSRRC` with `rs1 != x0` (even when `regs[rs1] == 0`) or
     `CSRRSI` / `CSRRCI` with `uimm != 0` on a writable CSR invokes **one read
     followed by one write** (`1` read, `1` write), after passing the
     centralized read-only gate; on a read-only CSR it invokes `(0, 0)` and
     traps `IllegalInstruction`.
   - **Write returns legalized value:** every bank write operation returns the
     WARL-legalized `new_value` it stored (alongside its structured side-effect
     flags), eliminating any post-write re-read.
   - **Observation without extra reads (`CsrAccess` refinement):** enabling
     observation MUST NEVER issue extra reads to a CSR bank. Because
     `CSRRW[I] rd == x0` performs no architectural read, there is no
     architectural pre-write value; `CsrAccess` in the Rust observation surface
     ([`src/csr/mod.rs`](../../../src/csr/mod.rs),
     [`src/core/observation.rs`](../../../src/core/observation.rs)) records
     `old_value` as `Option<u64>` (`None` when unread on `CSRRW[I] rd == x0`
     uniformly across both standard-core CSRs and routed banks, `Some(v)` when
     read) and `new_value` as the returned legalized write value (or `old_value`
     for a read-only access). This is a Rust-only observation refinement; the
     C ABI does not expose `CsrAccess` and remains unchanged.
4. **Explicit side-effect signaling (no hidden back-doors).**
   A CSR bank write returns structured side-effect flags (such as
   `translation_epoch_changed`, `invalidate_fast_cache`, `xs_status_changed`)
   so the Hart updates its software TLB, fast block cache, and
   `mstatus`/`sstatus` `XS`/`SD` at one centralized point. Banks do not hold
   mutable references to the TLB, block cache, or Platform.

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
3. **Grandfathered baseline vs future admission bar.**
   The existing frozen standard instruction subset in
   [`src/core/fast.rs`](../../../src/core/fast.rs) and
   [`src/core/fast_fp.rs`](../../../src/core/fast_fp.rs) is grandfathered under
   the repository's fast-vs-single-step parity tests and is not rewritten
   in-place by this milestone. Any **future** ratified standard instruction may
   be admitted to `fast.rs` ONLY if:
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

1. **Retire legacy `ruscv-macros` (explicit Rust public-surface cleanup).**
   [`ruscv-macros/src/lib.rs`](../../../ruscv-macros/src/lib.rs) is an unused
   prototype targeting a superseded API and is currently re-exported only via
   `pub use ruscv_macros::*;` in [`src/lib.rs`](../../../src/lib.rs). The
   implementation milestone retires the crate and removes that unused public
   Rust glob re-export (documented as an intentional public Rust API cleanup in
   the milestone PR and changelog).
2. **Prefer declarative tables + `build.rs` when code generation is needed.**
   When future extensions (such as large P-extension draft matrices, RVV decode
   tables, or chip-vendor custom instruction catalogs) warrant code generation,
   `ruscv-sim` uses declarative data files (e.g., TOML or `riscv-opcodes`-style
   bit-pattern specifications) compiled via `build.rs` into plain, inspectable
   Rust decode/CSR/disassembly tables rather than opaque procedural macros.

## 3. Boundaries with ADR-0001 through ADR-0004

| Existing ADR | Contract preserved by ADR-0005 |
| --- | --- |
| [ADR-0001](0001-hart-execution-outcome-and-observation.md) | Guest extension instructions and routed CSRs execute inside the atomic Hart step boundary, emit Hart-owned commit/trap facts (preserving committed implicit PTE A/D updates on late data faults, and refining Rust `CsrAccess::old_value` to `Option<u64>` so `CSRRW[I] rd=x0` performs zero reads), and leave zero partial explicit state on trap; program-buffer extension instructions follow the 2026-10-28 debug-execution rules with zero guest retirement records. |
| [ADR-0002](0002-physical-access-transaction-and-fault.md) | Extension memory accesses traverse standard translation, permission checks, and `PhysicalDataAccess` / `PhysicalAtomic` ports with identical fault normalization, reservation visibility, and multi-chunk rollback / first-write unknown-completion `SimulatorFailure` quarantine. |
| [ADR-0003](0003-runner-machine-and-platform-ownership.md) | Extension registration (Rust-only Machine/Hart composition API; standard CLI `--isa` profiles untouched), space/length validation, `misa` synthesis, and conflict checks happen at Machine/Hart composition time; Runners and Platforms remain unaware of extension decode/CSR internals. |
| [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | Every admitted extension's worst-case physical-transaction total (`fetch + max_data_translations * 5 + max_data_transactions`) fits within the selected profile's per-turn guest transaction limit (`18` or `33`) on bounded routes (or composition is rejected), preserving `TurnCompletionBound`, grant accounting, WFI, interrupt admission, and stop boundaries. |

## 4. Alternatives considered

1. **Extend static enums (`IsaProfile`, `Opcode`, `CsrFile`) directly per chip/draft.**
   Rejected: couples unrelated vendor extensions and draft versions in four
   already-large core files, prevents out-of-tree extension composition, and
   makes encoding/CSR collision detection manual.
2. **Allow custom extensions to execute inside `src/core/fast.rs` or expand `ruscv-macros`.**
   Rejected: duplicating semantics in `fast.rs` multiplies fast-vs-single-step
   drift (unacceptable for DV ISSCMP parity), and proc-macro DSLs obscure
   generated decode/CSR tables compared to declarative schemas + `build.rs`.
3. **Resolve overlapping extension registrations by priority / registration order.**
   Rejected: silent shadowing hides subtle encoding/CSR collisions across
   chip teams and breaks deterministic composition.
4. **Always read before write in routed CSR banks to keep `CsrAccess::old_value: u64`.**
   Rejected: violates RISC-V Zicsr semantics for `CSRRW[I] rd=x0` on
   read-side-effecting custom CSRs and forces an extra post-write re-read for
   WARL legalization.

## 5. Consequences

- **Positive:** Vendor `custom-0..3` extensions, versioned P-extension drafts,
  and future ratified optional extensions (such as RVV 1.0) isolate cleanly into
  independent modules without modifying core match trees or risking `fast.rs`
  drift; standard instructions retain zero overlay overhead and full ~120 MIPS
  native Linux boot throughput.
- **Trade-offs & explicit public Rust API changes:**
  - Adds a public Rust-only Machine/Hart composition API for registering
    pluggable ISA extensions and CSR banks (no CLI `--isa` or C ABI changes).
  - `CsrAccess::old_value` changes from `u64` to `Option<u64>` in the Rust
    observation API (C ABI unaffected).
  - Removing `pub use ruscv_macros::*;` removes nine unused legacy proc-macro
    re-exports from the crate root.
  - Custom instructions that need more than `18` (legacy) or `33` (`rva23-scalar`)
    worst-case physical transactions per turn on bounded TLM routes (or future
    RVV on bounded routes) require an explicit future ADR-0004 amendment.
  - Custom extensions run via single-step bail-out rather than `fast.rs`,
    trading raw custom-op speed for guaranteed single-source DV/ISSCMP fidelity.

## 6. Verification expectations for the implementation milestone

Implementation of this ADR is complete only when verified across component,
Machine, public ELF, and real OS boot levels:

1. **Composition, base-oracle, shared-opcode dispatch, space-ownership, length, and transaction-budget proofs:**
   unit and Machine tests proving disjoint registration succeeds (including a
   positive shared-major-opcode dispatch test exercising an adjacent valid base
   encoding and an eligible test standard/draft overlay encoding under the same
   major opcode such as `OP` or `LOAD-FP`, verifying that only the unclaimed
   sub-encoding reaches the overlay while the valid base encoding stays on the
   primary decoder), while all of the following fail deterministically at
   composition time:
   - custom claim outside designated RV64 32-bit `custom-0..3` / Privileged
     Spec §2.1 custom CSR space (including custom 16-bit claims on RV64,
     protected debug/trigger CSRs `0x7A0–0x7BF`, `addr[9:8] == 0b10` H/VS CSRs,
     disabled standard opcodes, and HINTs);
   - 16-bit standard/draft claim on `IALIGN = 32` profiles (`rv64ima`,
     `rv64imafd`), or a mask spanning compressed (`bits[1:0] != 0b11`) and
     32-bit (`bits[1:0] == 0b11`) / >32-bit prefixes;
   - claiming any exact encoding or CSR present in the selected base profile's
     oracle;
   - pairwise overlapping `(mask, match)` domains or duplicate 12-bit CSR
     addresses;
   - an extension whose `worst_case_fetch + max_data_translations * 5 + max_data_transactions`
     (including repeated data-side translation invocations to the same page,
     e.g., three independent loads on one page on `IALIGN = 32` costing
     `6 + 3 * 5 + 3 = 24 > 18`) exceeds the selected profile's per-turn guest
     transaction limit (`18` or `33`) on a bounded/TLM route, plus runtime
     `SimulatorFailure` enforcement if an extension attempts to exceed its
     declared budget or the active per-turn limit.
2. **CSR routing, Zicsr side-effect counts, and `misa`/`XS`/`SD` proofs:**
   - counting-bank tests verifying exact `(read_count, write_count)` with zero
     extra reads when observation is enabled, and verifying `CsrAccess::old_value`
     (`None` vs `Some`) and legalized `new_value` without post-write re-read:
     - `CSRRW[I] rd=x0` on a writable CSR: `(0, 1)`, `old_value = None`;
     - `CSRRW[I] rd!=x0` on a writable CSR: `(1, 1)`, `old_value = Some(...)`;
     - `CSRRS/C rs1=x0` (or `CSRRSI/CI uimm=0`) on a writable or RO CSR: `(1, 0)`;
     - `CSRRS/C rs1!=x0` with `regs[rs1] == 0` or `CSRRSI/CI uimm!=0` on a
       writable CSR: `(1, 1)`;
     - `CSRRS/C rs1!=x0` with `regs[rs1] == 0`, `CSRRSI/CI uimm!=0`, or
       `CSRRW[I]` on a read-only CSR (`addr[11:10] == 0b11`): `(0, 0)` with
       `IllegalInstruction` raised by the centralized gate before bank dispatch;
   - centralized privilege rejection before bank dispatch and coherent
     TLB/fast-cache invalidation on CSR side-effect flags;
   - two stateful custom banks aggregating into `mstatus.XS` and `sstatus.XS`,
     guest `misa` WARL writes and resets preserving composed `misa.X` (and
     verifying draft standard extensions do not set `misa.X`), and
     `FS == Dirty` keeping both `mstatus.SD == 1` and `sstatus.SD == 1` when a
     custom bank transitions to `Clean`.
3. **End-to-end reference test extension (guest, reset/rollback, fault, unknown completion, and Debug Mode):**
   a test-only reference extension (32-bit custom instructions in `custom-0..3`
   + custom CSR bank + per-Hart custom state, registered through the public
   Rust composition API) exercised on the public ELF path proving:
   - exact fast-vs-single-step parity, complete `CommitRecord`/`TrapRecord`/`CsrAccess`
     facts, `x0` immutability, original bits/length/profile-specific illegal
     `tval` (for both unclaimed encodings and owned-but-rejected instructions),
     and a second-parcel fetch fault on a page-straddling 32-bit custom
     instruction recording `xepc = pc`, `xtval = pc + 2`, and `None` for both
     raw instruction bits and instruction length;
   - atomic per-Hart extension state reset across `RiscvCore::reset`,
     `Machine::fresh_reset`, and `ndmreset`, plus zero partial extension-state
     mutation on staged trap rollback;
   - late guest data fault after a committed Sv39 PTE A/D update (verifying the
     A/D update persists in memory, observation, and reservation tracking while
     explicit extension state is untouched), multi-chunk target rejection with
     failed rollback (verifying `SimulatorFailure` before guest trap), and
     first-write unknown external completion (verifying `SimulatorFailure`,
     zero guest trap or retirement records, and blocking the next deterministic
     grant while completion remains unresolved);
   - DM program-buffer completion and rejection (`cmderr = 3`, guest trap CSRs
     and earlier debug effects preserved, zero guest commit/trap records, no
     `mcycle`/`minstret` auto-increment while explicit counter writes take
     effect, and default rejection of PC-dependent/control-transfer/privilege-changing
     extension ops).
4. **Observable fast-path fallback and zero throughput regression:**
   - direct native `run_fast_batch` proof retiring a standard prefix, stopping
     at the extension PC, executing the extension once in single-step (also
     verified with `fp_hint` set), and resuming fast execution cleanly across a
     cached-code rewrite and a translation-changing custom CSR write;
   - full `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, all stage6
     mutation patches (`scripts/debug/stage6-mutations/`, 183 patches / 184
     units in `cases.json`), `./scripts/verify_linux_boot.sh --require-ext4`,
     and a 5-run interleaved release comparison of the RV64GC and RVA23-scalar
     Linux 6.12 workloads against pre-milestone `main` showing exact cycle
     parity between pre- and post-change runs and no throughput regression.
