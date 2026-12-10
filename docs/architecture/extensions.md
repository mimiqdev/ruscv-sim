# Pluggable ISA and CSR Extension Authoring Guide

| Field | Value |
| --- | --- |
| Status | Current |
| Authority | Contributor guide for implementing extensions under accepted [ADR-0005](decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) |

## 1. Composition Seam

Attach extensions at Machine or Hart composition time through the public Rust API in [`src/ext/mod.rs`](../../src/ext/mod.rs):

- `MachineConfig::extensions` (plus `MachineConfig::allow_unbounded_native_extensions` for explicitly native-only over-budget extensions; TLM/bounded routes always enforce the bounded turn limit).
- `RiscvCore::compose_isa(isa, extensions, route)` / `RiscvCore::set_extensions(extensions, route)` / `RiscvCore::set_isa_profile(isa)` for transactional Hart composition (failure returns `Err` and leaves the previous valid composition intact; an empty caller list retains recipe defaults).
- `RiscVSimulator::new_with_extensions(mem_size, isa, extensions)` for flat ELF runs.

Once composed, the extension set is immutable while running and preserved across `RiscvCore::reset`, `Machine::fresh_reset`, and Debug Module `ndmreset`.

## 2. Implementing `IsaExtension`

Implement `IsaExtension` and `ExtensionState`:

1. **Declare `ExtensionDescriptor`:**
   - `ExtensionClass::Custom`: sets `misa.X = 1`; instruction claims must be 32-bit wholly inside `custom-0..3` (`0x0B`, `0x2B`, `0x5B`, `0x7B`); CSR claims must fall wholly inside Privileged Spec §2.1 custom CSR ranges.
   - `ExtensionClass::StandardOrDraft`: never sets `misa.X` (which indicates custom extensions). Draft extensions (`ratified: false`) must set `misa_bit: None`; ratified optional standard extensions (`ratified: true`) may declare only authorized optional standard `misa` letter bits (e.g., `V` with `ContextStatusClass::VectorVs`; nucleus letters `I/M/A/F/D/C/S/U` are never claimable). Standard/draft extensions may claim unclaimed sub-encodings inside shared standard opcodes (for example `OP`, `OP-V`, or `LOAD-FP`) that are not occupied by the active `IsaProfile` exact-encoding oracle, and may not claim `custom-0..3` opcodes, Privileged §2.1 custom CSR ranges, Debug Module CSRs (`0x7B0–0x7BF`), or Hypervisor/VS CSRs (`addr[9:8] == 0b10`).
   - Declare exact `InstructionKind` (`RegisterCsrData`, `ControlTransfer`, `PcDependent`, `PrivilegeChanging`), per-encoding `ExecutionAtomicity` (`AtomicInstruction`; Phase 3 `ElementResumable`/`FaultOnlyFirst` are rejected in Phase 1 and unconditionally on bounded/TLM routes until ADR-0004 is amended), `ContextStatusClass` (`None`, `UserCustomXs`, or `VectorVs`), and `program_buffer_eligible` for Debug Mode program-buffer admission.
   - Declare `TransactionBudget { max_data_translations, max_data_transactions }`. Bounded/TLM composition checks `worst_case_fetch + max_data_translations * 5 + max_data_transactions <= 18` (`33` on `rva23-scalar`), and runtime execution aborts with `SimulatorFailure` on overshoot.
2. **Keep per-Hart state inside `ExtensionState`:**
   - Never use process-global statics or thread locals. `CsrFile` owns `Vec<Box<dyn ExtensionState>>`, so staged execution clones and rolls back extension state atomically on traps and resets it atomically on `reset`/`fresh_reset`/`ndmreset`.
   - Report `ExtensionStatus` (`Off`, `Initial`, `Clean`, `Dirty`) when `tracks_xs` is true; `CsrFile` synthesizes `mstatus.XS`, `sstatus.XS`, `mstatus.SD`, and `sstatus.SD` automatically.
3. **Execute through `ExtensionHost`:**
   - Use `host.read_gpr` / `host.write_gpr`, `host.load` / `host.store`, and `host.store_multi_chunk` (for atomic snapshot/rollback multi-chunk stores). Never bypass Sv39 translation or access host RAM pointers directly.
   - Misaligned `host.load`/`host.store` trap (`LoadAddressMisaligned` / `StoreAddressMisaligned`), `host.store` writes are deferred until instruction retirement (and forwarded in-memory to overlapping reversible RAM loads), multi-store/`store_multi_chunk`/overlapping load-after-store require an explicitly configured reversible RAM target, non-reversible device reads (e.g., UART RBR) are rejected whenever any deferred store is pending and latch `SimulatorFailure` if followed by a handler trap or further fallible access, and snapshot/rollback transactions count against `max_data_transactions`.
4. **Implement routed CSRs with independent read/write intent:**
   - `read_csr` is invoked only when the Zicsr instruction performs an architectural read (never on `CSRRW[I] rd == x0`).
   - `write_csr` returns `CsrWriteOutcome { new_value, side_effects }` with the WARL-legalized stored value and explicit `CsrSideEffects` (`translation_epoch_changed`, `invalidate_fast_cache`, `xs_status_changed`).

## 3. Fast-Path Boundary and Declarative Code Generation

- **Fast-path boundary & Phase 2 optional lowering (`src/core/fast.rs`):** All custom and unratified draft extensions, CSR instructions, traps, and privileged/atomic ops always bail to single-step. Ratified standard modules (`StandardOrDraft { ratified: true, .. }`) may optionally override `supports_fast_lowering() -> true` and `lower_fast(...) -> Option<FastLoweredOp>` (ADR-0005 §2.4), returning a closed `FastLoweredOp::ScalarRr` or `FastLoweredOp::ScalarImm` backed by one single-source pure function (`FastScalarRrOp::eval` / `FastScalarImmOp::eval`) shared with `execute()`. The Hart block builder validates register bounds (`< 32`), `AtomicInstruction`, `RegisterCsrData`, and mandatory `FastExecutionGuard::RequiresVsEnabled` for `VectorVs` modules; failed runtime guards invalidate guarded blocks and bail before the op with zero architectural effects so single-step executes it once. All 11 RVA23 scalar extension modules (`Zba`, `Zbb`, `Zbs`, `Zcb`, `Zcmop`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`, `Zicond`, `Zimop`, and `Zawrs`, in `src/ext/{zba,zbb,zbs,zcb,zcmop,zfa,zfhmin,zicbom,zicond,zimop,zawrs}.rs`) are built-in migrated modules mounted by `IsaProfile::Rva23Scalar::builtin_extensions()`.
- **Declarative tables + `build.rs`:** When large decode or CSR matrices (such as P-extension drafts, RVV tables, or vendor opcode catalogs) require code generation, use declarative data tables compiled by `build.rs` into inspectable Rust tables rather than procedural macros (`ruscv-macros` is retired).
