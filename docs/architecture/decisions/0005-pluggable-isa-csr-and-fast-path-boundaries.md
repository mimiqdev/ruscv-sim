# ADR-0005: Unified Pluggable ISA, CSR Routing, Context-State, and Optional Fast-Path Architecture

| Field | Value |
| --- | --- |
| Status | Accepted |
| Authority | Normative semantic contract; not an implementation-status claim |
| Date | 2026-12-09 |
| Accepted | 2026-12-09 |
| Owner | Hart ISA, decode, CSR, and fast-path architecture |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) |
| Supersedes | Replaces initial ADR-0005 (`58b85dc`) to unify incremental standard extensions (ratified and draft) with custom extensions under one modular contract |

> This is a normative architecture decision record. It defines semantic
> boundaries, transactional composition and validation rules, context-status
> (`FS`/`VS`/`XS`/`SD`) ownership, CSR routing guarantees, per-instruction
> atomicity and device-reversibility rules, optional same-module fast-path
> lowering, and phased verification gates.

**2026-12-19 amendment (ADR-0006):** Accepted [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) (§3.4.2) amends §2.4 with an additive defaulted `IsaExtension::yields_smp_slice` hook so spin-wait extension instructions (`Zawrs` `wrs.nto`/`wrs.sto`) exit `run_fast_batch` and yield the active SMP slice under `num_harts > 1` without coupling `src/core/fast.rs` to concrete `src/ext/*` modules, under the [Milestone 7 contract](../../dev-plan.md).

---

## 1. Context, Scope, and Architectural Taxonomy

`ruscv-sim` boots upstream OpenSBI v1.9 and Linux 6.12 LTS (`rv64imafdc` and
`rva23-scalar`) on native RAM at ~120 MIPS without JIT, while maintaining exact
cycle parity between native and TLM+DMI co-simulation.

The initial ADR-0005 (`58b85dc`) introduced a dual-track split: built-in
extensions lived monolithically in `src/isa/` + `src/core/fast.rs`, while
pluggable extensions were limited to single-step bail-out and read-only
`mstatus.XS`. That split forces code relocation whenever a draft extension (such
as P-extension) is ratified and needs fast-path throughput, and leaves ratified
vector extensions (RVV 1.0) unable to share the modular architecture due to
missing writable `mstatus.VS`, per-instruction `vstart` resumability, and
fast-path lowering hooks.

This revision partitions Hart functionality into **three explicit tiers**,
qualified by architectural ownership:

| Tier | What Belongs Here | Ownership & Dispatch Mechanism |
| --- | --- | --- |
| **1. Core Scalar Nucleus** | `RV64IMAFDC` (`I`, `M`, `A`, `F`, `D`, `C`/`Zca`/`Zcd`), trap/interrupt/debug core, base M/S/U CSRs, and Hart-owned `mstatus.FS`/`VS`/`XS`/`SD` | Frozen built-in Hart core (`src/isa/rv64*`, `src/core/fast.rs`, `src/core/fast_fp.rs`). Zero dynamic dispatch overhead. |
| **2. Unified Extension Modules** | **All** incremental instruction/CSR/state extensions: ratified standard increments (RVV 1.0, future ratified P-ext, `Zk*`, progressively migratable RVA23 scalar `Zba`/`Zbb`/`Zbs`/`Zicond`/..., and `Sdtrig` CSR ownership with Hart-owned trigger timing hooks), versioned drafts (P-ext drafts), and vendor `custom-0..3` | Single unified `IsaExtension` module contract (`src/ext/`). `IsaProfile` composes the nucleus plus a curated set of built-in extension modules. Ratified modules may optionally supply same-module fast-path lowering. |
| **3. Core Pipeline Subsystems** | Architectural mechanisms that alter the Hart's fetch, translation, privilege, or interrupt pipeline itself: MMU modes (`Sv39`/`Sv48`/`Sv57`), `PMP`, `H`-extension virtualization, and Hart-side `AIA` interrupt state (distinct from platform-owned interrupt-controller devices under [ADR-0003](0003-runner-machine-and-platform-ownership.md)) | Dedicated internal Hart subsystem traits — **not** instruction overlays. |

**Module-Ownership Continuity (Draft → Ratified → Fast):**
Implementing a draft extension (e.g., P-extension) as a unified extension module
and later promoting it to a ratified, profile-default, fast-path-accelerated
extension retains ownership inside the same module without relocating it into
`src/isa/` or `src/core/mod.rs` (a ratified spec may still revise encodings,
semantics, or state layout within that module):
1. **Draft stage:** registered with `ratified: false`, `misa_bit: None`,
   single-source `execute()` only (single-step bail-out).
2. **Ratification stage:** descriptor updates to `ratified: true` (plus
   authorized `misa_bit` if applicable), and target `IsaProfile` recipes
   include the module by default.
3. **Optimization stage (if profiled hot):** an optional fast-path lowering
   hook is added **inside the same module**, backed by the same single-source
   pure computation function and gated by mandatory A/B parity tests.

**Out of scope for this ADR:** multi-Hart SMP scheduling, pluggable bus
topologies, CLI `--isa` additions, C ABI / RVVI wire changes, and concrete
instruction implementations of RVV 1.0, P-extension, or `PMP`/`Sv48`/`Sv57`/`H`.

---

## 2. Decision

### 2.1 Transactional Profile Composition, Authoritative Ownership, and Validation

1. **Core Scalar Nucleus & `IsaProfile` Recipes.**
   - `RV64IMAFDC` remains the frozen core scalar nucleus.
   - Every `IsaProfile` (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`,
     `rva23-scalar`, and future profiles such as `rva23`) defines a
     **composition recipe**: `(nucleus feature mask, built-in IsaExtension modules)`.
   - Existing RVA23 scalar extensions (`Zba`/`Zbb`/`Zbs`/`Zicond`/`Zicbom`/`Zicboz`/`Zfhmin`/`Zfa`/...)
     are grandfathered in-tree and MAY migrate incrementally into built-in
     `IsaExtension` modules. Whenever an encoding or CSR is migrated, ownership
     MUST transfer from both the primary decoder **and** its base-occupied
     oracle to the built-in module in the same change, accompanied by an
     adjacent shared-opcode dispatch test.
2. **Single Transactional Composition Operation.**
   - Machine and Hart composition operate as **one atomic transaction** over
     `(IsaProfile recipe, caller_extensions, CompositionRoute)`:
     1. Build the candidate module set = `recipe.builtin_modules() + caller_extensions`.
        An empty `caller_extensions` slice (`&[]`) MUST retain all recipe
        built-in modules (never clearing recipe defaults).
     2. Validate every module, oracle exclusion, pairwise disjointness,
        authorized `misa` ownership, atomicity/route admission, and transaction
        budget **before** mutating any live state.
     3. Publish the new profile, `ExtensionRegistry`, per-Hart extension state
        vector, `misa`, `mstatus.VS`/`XS`/`SD`, and cache invalidation
        atomically.
   - **Failure atomicity:** if composition or reconfiguration (`set_isa_profile`
     / `set_extensions`) fails validation, it MUST return `Err(...)` and leave
     the previous profile, registry, extension state, `misa`, and caches
     **completely intact** (zero silent dropping of extensions).
   - Once composed and running, the extension set is immutable and preserved
     across `RiscvCore::reset`, `Machine::fresh_reset`, `ndmreset`, and
     control-plane state replacement.
3. **Unified `ExtensionDescriptor` and Per-Encoding `ExecutionAtomicity`.**
   Every built-in or external extension module declares:
   - unique `ExtensionId` (`name`, `version`);
   - `ExtensionClass`:
     - `Custom` (non-standard; sets `misa.X = 1`);
     - `StandardOrDraft { spec, version, ratified, misa_bit }`;
   - `encodings`: list of `EncodingClaim`, each declaring:
     - fixed instruction length (`16-bit` or `32-bit`) and exact `(mask, match)`
       bit pattern;
     - `InstructionKind` (`RegisterCsrData`, `ControlTransfer`, `PcDependent`,
       `PrivilegeChanging`);
     - **per-encoding `ExecutionAtomicity`**:
       - `AtomicInstruction` (default: whole-instruction atomic rollback);
       - `ElementResumable` (precise element-granularity `vstart` resumable
         vector memory);
       - `FaultOnlyFirst` (RVV fault-only-first load shortening `vl` on
         non-zero element faults);
   - `csrs`: claimed 12-bit CSR addresses / ranges;
   - `context_status: ContextStatusClass`:
     - `None`;
     - `UserCustomXs` (read-only aggregated into `mstatus.XS` / `sstatus.XS`);
     - `VectorVs` (binds to the single Hart-owned writable `mstatus.VS` /
       `sstatus.VS`; permitted **only** for one authorized ratified RVV module);
   - `program_buffer_eligible: bool` (Debug Mode program-buffer admission);
   - `budget: TransactionBudget { max_data_translations, max_data_transactions }`.
4. **Authoritative Standard-Letter Ownership, Oracle, Space, Length, and Disjointness.**
   - **Authoritative `misa` ownership (independent of caller `ratified` flag):**
     - Nucleus letters (`I`, `M`, `A`, `F`, `D`, `C`) and base privilege letters
       (`S`, `U`) are exclusively owned by the core scalar nucleus. Composition
       MUST reject any extension claiming a nucleus letter (even if inactive on
       the selected profile, e.g., claiming `F` on `rv64ima` without enabling
       nucleus FP machinery).
     - Optional standard letters (e.g., `V`) are granted **only** to an
       authorized ratified standard extension matching the repository's
       allowlist and prerequisite dependencies (e.g., `misa.V` requires
       `ContextStatusClass::VectorVs`). Drafts MUST declare `misa_bit: None`.
     - `misa.X` (bit 23) = `1` iff at least one `ExtensionClass::Custom` module
       is registered. `misa` remains read-only WARL across guest writes and
       invariant across all resets.
   - **Exact-encoding base-occupied oracle:** defined at exact-encoding
     granularity per `IsaProfile` over the core scalar nucleus (plus
     grandfathered built-ins). Automated cross-check tests MUST verify the
     oracle agrees with the primary decoder on all profiles.
   - **Space & length validation:**
     - `Custom`: 32-bit encodings wholly inside RV64 `custom-0..3` (`0x0B`,
       `0x2B`, `0x5B`, `0x7B`) and CSRs wholly inside Privileged Spec §2.1
       custom ranges. Custom 16-bit claims, HINTs, standard CSRs, Debug Module
       CSRs (`0x7B0–0x7BF`), Trigger CSRs (`0x7A0–0x7AF`), and H/VS CSRs
       (`addr[9:8] == 0b10`) are rejected.
     - `StandardOrDraft`: non-empty spec citation; non-custom encoding/CSR
       space not occupied by the oracle; excludes `0x7B0–0x7BF` and
       `addr[9:8] == 0b10`. `16-bit` claims constrain `bits[1:0] != 0b11` and
       are rejected on `IALIGN = 32` profiles; `32-bit` claims constrain
       `bits[1:0] == 0b11 && bits[4:2] != 0b111`.
   - **Zero silent shadowing:** base-occupied encodings/CSRs are immutable, and
     all registered modules (built-in + external) MUST be pairwise disjoint in
     both encoding domains and 12-bit CSR addresses.
5. **Per-Turn Physical-Transaction Budgeting & Resumable Route Admission (ADR-0004).**
   - Worst-case per-turn total: `worst_case_fetch + max_data_translations * 5 + max_data_transactions`
     (counting repeated data translations to the same page).
   - **Phase 1 resumable gate (superseded by the 2026-12-10 bounded resumable vector amendment below):**
     Phase 1 deterministically rejected `ElementResumable` and `FaultOnlyFirst`
     encoding claims at composition time until the Phase 3 RVV milestone
     implemented their runtime semantics and the 2026-12-10 ADR-0004 amendment
     admitted bounded RVV 1.0 claims under the `54`-transaction bound.
   - **Bounded / TLM routes:**
     - Scalar (`AtomicInstruction`) extensions MUST fit within the active
       profile's per-turn limit (`18` legacy / `33` `rva23-scalar`).
     - **Bounded resumable vector admission (2026-12-10 ADR-0004 amendment):**
       `ElementResumable` and `FaultOnlyFirst` RVV 1.0 modules are admitted on
       `CompositionRoute::Bounded` when their **per-element** worst-case budget
       satisfies `worst_case_fetch + element_data_side <= 54`
       (`RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN`), enforced by the single
       composition-derived `TurnCompletionBound` shared across the oracle,
       blocking TLM adapter, and C ABI host, and yielding via
       `InstructionInProgress` whenever the next active element could exceed
       the remaining turn budget. Non-reversible MMIO/device windows and
       vector stores overlapping RAM-backed `tohost` trap before any explicit
       element data access (or shorten `vl` for `FaultOnlyFirst` at `i > 0`).
   - **Runtime enforcement:** budget overshoot immediately latches
     `SimulatorFailure` at the Hart boundary and blocks further backend
     requests regardless of handler return value.

---

### 2.2 Decode Overlay, Single-Source Execution, Reversibility, Context Status, and Debug Mode

1. **Two-Tier Exact-Encoding Decode Precedence.**
   - Enabled core scalar nucleus instructions resolve on the primary decoder
     with zero heap allocation and zero overlay lookup.
   - Raw fetched bits not claimed by the enabled nucleus consult
     `ExtensionRegistry::match_instruction`. Both unclaimed encodings and
     claimed-but-rejected instructions raise `IllegalInstruction` with
     identical profile-compliant original bits, instruction length, and `tval`.
2. **Single-Source Architectural Execution (`ExtensionHost`) & Sticky Latches.**
   - Every extension instruction executes inside the Hart's staged transition
     boundary under [ADR-0001](0001-hart-execution-outcome-and-observation.md)
     and [ADR-0002](0002-physical-access-transaction-and-fault.md).
   - `x0` immutability, PC updates, `IALIGN` checks, Sv39 translation, shared
     width-aware `hart_issued_paddr` storage-alignment validation, and
     `minstret`/`mcycle` accounting remain Hart-owned.
   - **Sticky Hart-level latches (strict precedence over handler return values):**
     1. `UnknownCompletion` → `SimulatorFailure` + sticky quarantine blocking
        subsequent deterministic grants (zero guest trap/retirement; pre-step
        Hart snapshot makes no guarantee about external memory).
     2. `SimulatorFailure` (budget overshoot, malformed payload such as short
        store slice, backend/protocol error, failed rollback) → stops turn with
        zero guest trap/retirement and original pre-step Hart state preserved.
     3. Architectural host faults (translation fault, alignment fault, storage
        alignment rejection, `TargetRejected`, `set_next_pc` misalignment or
        Debug Mode rejection):
        - **In Debug Mode program-buffer execution:** disposition follows
          §2.2.6 (`cmderr = 3`, preserving guest trap CSRs and emitting zero
          guest records; never enters a guest trap).
        - **In guest execution:** disposition depends on the encoding's
          `ExecutionAtomicity` and element index:
          - `AtomicInstruction` (and `FaultOnlyFirst` at active element `0`):
            blocks subsequent backend requests, forces whole-instruction
            rollback, and enters the guest trap;
          - `ElementResumable`: preserves completed active elements
            `[vstart..i)`, sets `vstart = i`, and enters one precise guest
            trap;
          - `FaultOnlyFirst` at active element `i > 0`: does **not** enter a
            guest trap; shortens `vl = i`, clears `vstart = 0`, marks
            `VS = Dirty`, and retires cleanly. (`UnknownCompletion` at **any**
            element index `0` or `i > 0` always takes precedence and
            quarantines with zero guest trap or retirement.)
   - **Deferred guest trap entry:** translation faults return without mutating
     Hart trap CSRs, PC, privilege, or `mcycle` until rollback completes, so a
     failed rollback never leaves the Hart in a guest trap handler while
     reporting `SimulatorFailure`.
   - **Observation completeness:** every written nonzero GPR (via bitmask),
     every CSR access, and every memory effect (distinguishing committed
     implicit Sv39 PTE A/D updates from explicit accesses) is recorded in
     `CommitRecord` / `TrapRecord`.
3. **Reversible RAM vs Non-Reversible MMIO/Device Contract.**
   - **Fail-closed reversibility:** a target is reversible **only** when it
     lies wholly inside an explicitly configured guest-physical `ram_window`,
     or (if `ram_window` is unset) an explicitly configured
     `physical_storage_alignment` window checked in issued-address space
     (`paddr.checked_sub(base_addr)`). Unconfigured Harts (`RiscvCore::new` or
     `RiscvCore::new_with_physical_access` with no window) fail closed.
   - **Deferred `host.store` & in-memory forwarding (`AtomicInstruction`):**
     for `AtomicInstruction` encodings, `host.store` defers the physical write
     until retirement, and `host.load` does **not** flush deferred stores to
     the backend; on reversible RAM it forwards overlapping deferred bytes
     in-memory using inclusive last-byte bounds (`u64::MAX` safe).
   - **Element-level commit (`ElementResumable` vector stores):** for Phase 3
     `ElementResumable` vector stores, each active element `k` commits its
     physical write(s) once all fields of element `k` succeed (without waiting
     for whole-instruction retirement), so a subsequent fault at element
     `i > k` leaves completed active elements `[vstart..i)` visibly committed
     in RAM after trap entry and before retry, and retry starting at
     `vstart = i` never re-writes elements `0..i`.
   - **Non-reversible device safety (both writes and destructive reads):**
     - A single retiring `host.store` to an MMIO device commits directly at
       retirement with no snapshot read.
     - Multi-store (`pending_stores.len() > 1`), `store_multi_chunk`, and
       overlapping load-after-store require reversible RAM targets;
       non-reversible targets trap before any snapshot read or write (rolling
       back any earlier committed RAM chunks).
     - Any non-reversible `host.load` while a non-reversible `host.store` is
       pending (even at a different offset, e.g., UART LCR followed by RBR)
       traps `LoadAccessFault` before issuing a destructive device read.
     - **Destructive device reads (e.g., UART RBR):** a non-reversible
       `host.load` is admissible **only** when no deferred retirement stores
       (`pending_stores`) are queued (including reversible RAM stores that
       could still fail with `TargetRejected` at retirement) and after all
       fallible instruction legality, privilege, and operand checks have
       succeeded. If any deferred store is pending, the Hart MUST reject the
       non-reversible load before issuing the device read. Once an instruction
       issues a non-reversible device read, the handler MUST NOT subsequently
       raise a software exception (`IllegalInstruction`, etc.) or issue a
       further fallible memory access; violating that invariant on a
       non-reversible target latches `SimulatorFailure` (cannot undo an
       externally consumed device byte).
4. **Per-Instruction Execution Atomicity (`AtomicInstruction` vs Phase 3 Resumable).**
   - **`AtomicInstruction` (default):** on any architectural exception, zero
     partial explicit GPR/FPR/CSR/extension-state/memory effects survive;
     committed implicit Sv39 PTE A/D updates persist per ADR-0001.
   - **`ElementResumable` (Phase 3 RVV precise vector load/store):**
     - Processes active elements from incoming `vstart` up to `vl` (masked-off
       elements perform no memory access and do not fault).
     - On a precise fault (`PageFault`, `AccessFault`, `TargetRejected`) at
       element `i` (`vstart <= i < vl`), all architecturally required effects
       of completed active elements `[vstart .. i)` (**excluding** `i`) —
       including completed load destination vector elements and completed prior
       segments — **MUST** survive so retry at `vstart = i` never loses
       element `i - 1`.
     - **Segment fields at the faulting element `i`:** if a multi-field segment
       access at element `i` faults on field `f > 0`, earlier fields `0..f` of
       segment `i` on reversible RAM MUST be rolled back (or buffered until all
       fields of element `i` succeed) so retry at `vstart = i` re-executes
       segment `i` cleanly; multi-field segment accesses to non-reversible MMIO
       targets MUST be rejected before issuing any field of element `i` so
       retry at `i` can never duplicate a non-reversible device effect.
     - `vstart` is updated to `i`, `mstatus.VS` becomes `Dirty`, and the Hart
       emits **one** `TrapRecord` carrying the faulting PC, faulting address,
       updated `vstart` & `mstatus`, and **that turn's** surviving register,
       memory (explicit reads/writes and implicit PTE effects), and reservation
       effects (zero retirements; under the 2026-12-10 ADR-0001 amendment,
       effects already published in earlier `ProgressRecord` slices are not
       duplicated). Retrying the instruction skips `0..i`.
     - On normal completion, `vstart` is cleared to `0` and one `CommitRecord`
       is emitted.
     - If an access reports `UnknownCompletion`, the Hart emits zero guest trap
       or retirement, blocks further requests, and quarantines the Machine.
   - **`FaultOnlyFirst` (Phase 3 RVV fault-only-first load):**
     - A known architectural exception (`PageFault`, `AccessFault`,
       `TargetRejected`) on active element `0` traps normally (`vstart = 0`);
       the same exception on active element `i > 0` does **not** trap,
       preserves completed active elements `[0 .. i)`, shortens `vl` to `i`,
       clears `vstart = 0`, marks `VS = Dirty`, and retires cleanly once.
       `UnknownCompletion` at element `0` or `i > 0` always quarantines with
       zero guest trap or retirement.
5. **Hart-Owned Writable `mstatus.VS` vs Read-Only `mstatus.XS`, and `SD` Synthesis.**
   - **`mstatus.VS` / `sstatus.VS` (bits 10:9) — single Hart-owned writable field:**
     - When no `ContextStatusClass::VectorVs` module is installed, `mstatus.VS`
       and `sstatus.VS` are hardwired read-zero and ignore guest writes.
     - When a `VectorVs` module is installed, `mstatus.VS` and `sstatus.VS`
       are aliases of **one** Hart-owned 2-bit writable field (reset value
       `Off = 0`, matching `FS` reset behavior), allowing an OS to enable
       (`Initial`/`Clean`/`Dirty`), mark `Clean` on context save, or disable
       (`Off`) vector execution.
     - **Centralized `VS == Off` gate:** before dispatching ANY instruction or
       CSR belonging to the `VectorVs` module (before any callback or side
       effect), the Hart checks `mstatus.VS == Off` and raises
       `IllegalInstruction`.
     - **Dirty transitions:** any architectural mutation of vector state
       (including vector CSR writes, retiring vector register writes, and
       trap-time updates to `vstart` or completed `ElementResumable` vector
       load destinations) MUST transition `VS` to `Dirty`. Other successful
       vector instructions MAY conservatively mark `VS = Dirty` only if
       explicitly documented and identical between fast and single-step paths.
     - **Independent `FS` interaction:** vector floating-point operations that
       read/write scalar FP registers or `fcsr` (`fflags`/`frm`) preserve
       independent `mstatus.FS == Off` gating and `FS = Dirty` transitions.
   - **`mstatus.XS` / `sstatus.XS` (bits 16:15) — read-only aggregate:**
     - Synthesized as a read-only aggregate across all
       `ContextStatusClass::UserCustomXs` modules (`Off` if none; else `Dirty`
       > `Clean` > `Initial` > `Off`), resynced on both write and
       read-side-effecting CSR accesses.
   - **`mstatus.SD` / `sstatus.SD` (bit 63):**
     - Derived centrally as `(FS == Dirty) || (VS == Dirty) || (XS == Dirty)`.
       Cleaning one domain never clears `SD` while another domain is `Dirty`.
6. **Debug Mode Program-Buffer Execution (Self-Contained Contract).**
   - While halted in Debug Mode ([ADR-0001 2026-10-28 amendment](0001-hart-execution-outcome-and-observation.md#2026-10-28-amendment-program-buffer-debug-execution)),
     extension instructions and routed CSRs execute under Debug Mode rules
     rather than guest retirement:
     - Each extension declares `program_buffer_eligible` for its instructions
       and routed CSRs. Default eligibility covers `RegisterCsrData` ops and
       **excludes `ControlTransfer`, `PcDependent`, and `PrivilegeChanging`
       ops** (as well as guest-only extensions and `ElementResumable` /
       `FaultOnlyFirst` ops).
     - Completed program-buffer ops produce **no guest `CommitRecord` or
       `TrapRecord`** and do **not** auto-increment `mcycle` or `minstret`
       (`dcsr.stopcount == 1`; explicit counter writes still take effect).
     - Disallowed or faulting ops terminate the debug command with `cmderr = 3`,
       preserve guest trap CSRs (`mcause`, `mepc`, `mtval`, `mstatus`),
       preserve earlier completed program-buffer effects, and emit zero guest
       records.

---

### 2.3 Table-Driven CSR Routing

- Standard CSR core + 12-bit routed CSR registry (built-in FP CSR dispatch
  gated on `has_fp()` so non-FP profiles agree with the oracle).
- Centralized privilege (`addr[9:8]`), read-only (`addr[11:10] == 0b11`),
  `VS == Off` (for `VectorVs` CSRs), and Debug Mode eligibility gates execute
  before bank dispatch.
- Independent Zicsr read/write intent: `CSRRW[I] rd=x0` → `(0, 1)` with
  `CsrAccess::old_value = None`; zero extra reads under observation; bank
  writes return WARL-legalized `new_value` + structured `CsrSideEffects`
  (`translation_epoch_changed`, `invalidate_fast_cache`, `xs_status_changed`,
  `vs_status_changed`).

---

### 2.4 Single-Source Fast-Path Boundary & Same-Module Optional Lowering

1. **Single Semantic Authority.**
   The single-step architectural path is the sole normative semantic authority.
2. **Mandatory Exclusion List (Always Bail to Single-Step).**
   - All `Custom` extensions and all unratified (`ratified: false`) drafts.
   - All CSR instructions, privileged/system control ops, `Zicbom`/`Zicboz`,
     `ElementResumable` / `FaultOnlyFirst` vector memory ops (until a separate
     lowering proof exists), exceptions/traps/interrupts, Debug Mode, atomics,
     and any observed or non-native/TLM run.
3. **Fast-Block Admission, Execution Guards, and Exactly-Once Fallback.**
   - **Zero overhead when unused:** when no registered ratified module supplies
     fast-path lowering, the primary decoder and `src/core/fast.rs` retain
     their exact current lookup and dispatch costs.
   - **Builder admission:** in `src/core/fast.rs` block construction, when
     primary decode does not claim a raw encoding, the builder queries the
     installed `ExtensionRegistry` for a lowered fast op **only** if a ratified
     module opted into lowering. The Hart-owned block builder validates the
     returned closed `FastOp` descriptor against the active composition epoch
     and rejects any invalid or unsupported op (terminating the block cleanly).
   - **Composition binding & execution guards:** `FastBlockCache` entries are
     invalidated on any composition change. Lowered ops that depend on mutable
     Hart state (`VS`, `FS`, or assumed vector configuration) MUST either
     recheck those guards before executing or invalidate the cache on every
     change to an assumed field.
   - **Exactly-once fallback:** a failed execution guard MUST leave `pc` at the
     guarded instruction with **zero** architectural effects from it, returning
     any already-retired prefix count so single-step executes that instruction
     exactly once.
   - **Complete single-source parity:** admission requires (a) `ratified == true`,
     (b) profiling evidence on a representative workload, (c) one shared
     single-source pure function covering computation **plus** Hart-owned
     status writes, flags, counters, and trap ordering, and (d) fast-vs-single-step
     A/B parity tests.
   - **Phase 2 first contract:** Phase 2 admits only side-effect-bounded scalar
     register ops (e.g., `Zicond` or `Zba`/`Zbb`/`Zbs`) to prove the lowering
     contract end-to-end before any vector lowering is considered.
4. **Fast/Slow Coherence.**
   Single-step bail-out writes to RAM or `CsrSideEffects` trigger
   `FastBlockCache` and Sv39 `SoftwareTlb` invalidation coherently across
   `fp_hint` / FP-retry transitions and resume fast batching cleanly.
5. **2026-12-10 Clarification: Optional Scalar Lowering vs. In-Batch Authoritative Extension Execution.**
   Fast-path execution of ratified standard extensions splits cleanly into two
   distinct mechanisms, neither of which duplicates instruction semantics:
   - **Optional scalar lowering (`FastLoweredOp`):** pure, side-effect-bounded
     scalar register operations whose single closed `FastLoweredOp` descriptor
     is executed identically by both single-step (`src/core/ext_exec.rs`) and
     `src/core/fast.rs`.
   - **In-batch authoritative extension execution (`ExtCall`):** running the
     single authoritative `ExtensionHost` (`HartExtensionHost`) and
     `IsaExtension::execute()` directly inside `run_fast_batch` for non-memory
     ratified register operations (`TransactionBudget::ZERO` / `HostMemory::Denied`),
     using in-place undo and exact pre-instruction bail-out to single-step on
     any trap, `FS`/`VS == Off`, memory access attempt, or failure. This is
     *not* lowering and introduces zero duplicate semantics, while
     `ElementResumable` and `FaultOnlyFirst` vector memory ops remain in §2.4.2's
     exclusion list until a separate proof exists.

---

### 2.5 Declarative Code Generation & Retirement of `ruscv-macros`

- Retire unused legacy `ruscv-macros` crate and its crate-root glob re-export.
- Use declarative data tables + `build.rs` into inspectable Rust tables for
  large decode/CSR matrices.

---

## 3. Phased Delivery Plan

| Phase | Scope |
| --- | --- |
| **Phase 1 (Unified Foundation — E1–E5)** | Transactional `(recipe + caller + route)` composition (atomic rollback on error, empty caller list preserves recipe), authoritative `misa` letter validation, exact-encoding oracle + automated decoder cross-check, per-encoding `ExecutionAtomicity` (rejecting `ElementResumable`/`FaultOnlyFirst` until Phase 3), Hart-owned writable `mstatus.VS`/`sstatus.VS` + read-only `XS` + `SD`, 12-bit CSR routing, hardened `ext_exec.rs` (deferred trap entry, sticky latches, fail-closed reversible RAM/MMIO rules, terminal destructive-read guard), Debug Mode `cmderr = 3`, `ruscv-macros` retirement, Linux 6.12 parity. |
| **Phase 2 (Same-Module Fast-Path Lowering + Proof Migration)** | Add the optional fast-path lowering hook to ratified `IsaExtension` modules (builder admission, composition-bound cache, execution guards, exactly-once fallback) and migrate one side-effect-bounded scalar extension group (e.g., `Zicond` or `Zba`/`Zbb`/`Zbs`) from the primary decoder + oracle into a built-in `IsaExtension` module with zero RVA23-scalar Linux 6.12 regression. |
| **Phase 3 (Concrete Extensions)** | Implement P-extension draft (retaining module ownership through ratification) and RVV 1.0 (enabling `ElementResumable` `vstart` + `FaultOnlyFirst` `vl` shortening + `ContextStatusClass::VectorVs`, with bounded/TLM RVV admitted by the 2026-12-10 ADR-0004 amendment). |

---

## 4. Boundaries with ADR-0001 through ADR-0004

| Existing ADR | Contract preserved by Revised ADR-0005 |
| --- | --- |
| [ADR-0001](0001-hart-execution-outcome-and-observation.md) | Atomic Hart step boundary, complete `CommitRecord`/`TrapRecord`/`CsrAccess` (`old_value: Option<u64>`), implicit PTE A/D persistence, Phase 3 profile-mandated `vstart` partial-prefix trap facts (zero retirements), and 2026-10-28 Debug Mode program-buffer rules. |
| [ADR-0002](0002-physical-access-transaction-and-fault.md) | Standard Sv39 translation, `PhysicalDataAccess`/`PhysicalAtomic`, shared `hart_issued_paddr` storage alignment, fail-closed reversible RAM vs non-reversible MMIO/UART safety, and `UnknownCompletion` quarantine. |
| [ADR-0003](0003-runner-machine-and-platform-ownership.md) | Transactional composition at Machine/Hart build time, Runners/Platforms decoupled from ISA internals, and Hart interrupt state kept distinct from platform interrupt-controller devices. |
| [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | Composition-derived `TurnCompletionBound` (`18` baseline scalar / `33` `rva23-scalar` / `54` bounded RVV 1.0) enforced at composition and runtime; Phase 1 originally rejected all `ElementResumable`/`FaultOnlyFirst` claims on bounded routes until the 2026-12-10 ADR-0004 bounded resumable vector turns amendment admitted bounded RVV 1.0 modules under the `54`-transaction per-element bound. |

---

## 5. Alternatives Considered

1. **Keep the dual-track split (built-in extensions hardcoded in `src/isa/` + `fast.rs`, pluggable extensions single-step only).**
   Rejected: forces code relocation when a draft extension (such as P-extension)
   ratifies and needs fast-path performance, and prevents RVV 1.0 from sharing
   the modular extension seam.
2. **Synthesize `mstatus.VS` as read-only from module state alongside `mstatus.XS`.**
   Rejected: violates RISC-V Privileged/Vector architecture — the OS must write
   `mstatus.VS`/`sstatus.VS` to enable, clean, and disable vector execution.
3. **Allow `ElementResumable` vector memory on bounded/TLM routes under the scalar `18`/`33` limit.**
   Rejected: violates ADR-0004 `TurnCompletionBound` guarantees when `VLEN`,
   segments, and repeated walks exceed scalar bounds.

---

## 6. Verification Expectations

Implementation of each phase is complete only when verified across component,
Machine, public ELF, and real OS boot levels:

### 6.1 Phase 1 (Unified Foundation — E1–E5)

1. **Transactional composition, oracle agreement, and authoritative ownership:**
   - Automated oracle-vs-primary-decoder cross-check across all five profiles.
   - Disjoint registration + adjacent shared-major-opcode dispatch test.
   - Deterministic rejection of custom space/16-bit/HINT/protected-CSR claims,
     `IALIGN = 32` 16-bit claims, mixed-length masks, base-oracle conflicts,
     pairwise overlaps, unauthorized/inactive nucleus `misa` letter claims
     (e.g., `F` on `rv64ima`), draft `misa` bits, over-budget bounded claims,
     and (in Phase 1, prior to the Phase 3 RVV 2026-12-10 amendment) `ElementResumable`/`FaultOnlyFirst` claims.
   - Transactional failure atomicity: failed `set_isa_profile` or
     `set_extensions` leaves prior profile, registry, state, and `misa` intact;
     empty caller list (`&[]`) retains recipe built-in modules.
2. **CSR routing, Zicsr counts, and Hart-owned `VS`/`XS`/`SD`:**
   - Component and public ELF counting-bank matrices (`CSRRW[I] rd=x0 / rd!=x0`,
     `CSRRS/C[I] rs1=x0 / uimm=0 / rs1!=x0 val=0 / uimm!=0`, RO & privilege
     gates) with observation on and off, verifying `CsrAccess::old_value`
     (`None` vs `Some`) and zero extra reads.
   - Writable `mstatus.VS` / `sstatus.VS` alias tests: read-zero without V,
     writable `Off`/`Initial`/`Clean`/`Dirty` with a `VectorVs` test module,
     centralized `VS == Off` → `IllegalInstruction` before callbacks, `Dirty`
     transition on vector mutation, independent `FS` + `VS` + `XS` → `SD`.
3. **Execution, reversibility, sticky latches, Debug Mode, and A/B parity:**
   - Deferred trap entry (failed rollback preserves original PC, privilege,
     trap CSRs, `mcycle` on `SimulatorFailure`), sticky latches for
     `UnknownCompletion`, budget overshoot, short store payloads, `set_next_pc`,
     and `TargetRejected`.
   - Fail-closed reversibility (`RiscvCore::new` and `new_with_physical_access`
     with unset windows), `base_addr`-aware storage-alignment fallback,
     `u64::MAX` single-byte forwarding, zero UART TX / intact RBR on trapping
     MMIO store, LCR→RBR reordering, queued RAM store (configured to reject at
     retirement) followed by UART RBR load leaving the RBR byte intact, and
     terminal destructive-read violation.
   - DM program-buffer completion and `cmderr = 3` rejection, atomic reset
     across `RiscvCore::reset` / `Machine::fresh_reset` / `ndmreset`, and
     native public ELF + `run_fast_batch` fast-vs-single-step A/B parity.
4. **Full repository gates and Linux 6.12 parity:**
   - `./scripts/check.sh`, `./scripts/test_capi_smoke.sh`, all 184 stage6
     mutation units, `./scripts/verify_linux_boot.sh --require-ext4`, and
     5-run interleaved release comparison of RV64GC and RVA23-scalar Linux 6.12
     proving exact cycle parity and zero throughput regression.

### 6.2 Phase 2 (Same-Module Fast-Path Lowering + Proof Migration)

- Migrated scalar extension module (`Zicond` or `Zba`/`Zbb`/`Zbs`) transfers
  ownership from primary decoder + oracle in one change, with adjacent
  shared-opcode dispatch proof, warm-cache fast-vs-single-step A/B parity across
  status changes, `fp_hint`, disabled profiles, and zero RVA23-scalar Linux 6.12
  regression.

### 6.3 Phase 3 (Concrete P-Extension & RVV 1.0)

- **P-extension draft:** representative P-extension instruction executing
  architecturally with the versioned draft module enabled (leaving `misa.X == 0`
  and standard `misa` letters unchanged) and trapping `IllegalInstruction` with
  profile-compliant `tval` when disabled.
- **RVV 1.0:** precise `ElementResumable` fault/restart (all completed active
  elements `[vstart..i)` survive — including observing element `0`'s committed
  RAM write **after trap entry and before retry**, and verifying retry never
  re-writes element `0` — second-field segment fault at element `i` rolls back
  field `0` without duplicating non-reversible device effects, `vstart = i`,
  one `TrapRecord` with zero retirements, retry skips `0..i`, `vstart = 0` on
  completion), `FaultOnlyFirst` (known rejection at active element `0` traps,
  same rejection at active element `i > 0` shortens `vl = i` and retires once,
  `UnknownCompletion` at either position quarantines with zero retirements),
  MMIO & `UnknownCompletion` quarantine, and bounded-route admission under
  the 2026-12-10 ADR-0004 `54`-transaction `TurnCompletionBound` amendment
  (Phase 1 rejected `ElementResumable`/`FaultOnlyFirst` claims prior to that
  amendment, and over-budget `> 54` claims remain rejected at composition time).
