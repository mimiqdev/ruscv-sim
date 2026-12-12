# Pluggable ISA and CSR Extension Authoring Guide

| Field | Value |
| --- | --- |
| Status | Current |
| Authority | Contributor guide for implementing extensions under accepted [ADR-0005](decisions/0005-pluggable-isa-csr-and-fast-path-boundaries.md) |

## 1. Composition Seam

Attach extensions at Machine or Hart composition time through the public Rust API in [`src/ext/mod.rs`](../../src/ext/mod.rs) and [`src/machine/mod.rs`](../../src/machine/mod.rs):

- `MachineConfig::extensions` (plus `MachineConfig::with_rvv` / `with_rvv_128`, and `MachineConfig::allow_unbounded_native_extensions` for explicitly native-only over-budget extensions; TLM/bounded routes always enforce the bounded turn limit).
- `RiscvCore::compose_isa(isa, extensions, route)` / `RiscvCore::set_extensions(extensions, route)` / `RiscvCore::set_isa_profile(isa)` for transactional Hart composition (failure returns `Err` and leaves the previous valid composition intact; an empty caller list retains `isa.builtin_extensions()`).
- `RiscVSimulator::new_with_extensions(mem_size, isa, extensions)` for flat ELF runs.

Once composed, the extension set is immutable while running and preserved across `RiscvCore::reset`, `Machine::fresh_reset`, and Debug Module `ndmreset`.

## 2. Single-Source-of-Truth Execution Model

Both authoritative single-step (`RiscvCore::step`) and batched native fast-path execution (`run_fast_batch_on_ram`) share one semantic authority:

- `HartExtensionHost` in [`src/core/ext_exec.rs`](../../src/core/ext_exec.rs) is the sole `impl ExtensionHost` under `src/core/`, enforced by `core_has_exactly_one_extension_host_impl` in [`tests/repo_policy.rs`](../../tests/repo_policy.rs).
- [`src/core/fast.rs`](../../src/core/fast.rs) never references concrete extension submodules, enforced by `fast_rs_does_not_reference_concrete_extension_submodules` in [`tests/repo_policy.rs`](../../tests/repo_policy.rs).
- All 11 built-in RVA23 scalar modules (`Zba`, `Zbb`, `Zbs`, `Zcb`, `Zcmop`, `Zfa`, `Zfhmin`, `Zicbom`/`Zicboz`, `Zicond`, `Zimop`, `Zawrs`) mounted by `IsaProfile::Rva23Scalar::builtin_extensions()` and RVV 1.0 (`V`) run through this unified `IsaExtension` / `HartExtensionHost` seam.

## 3. Three-Tier Fast-Path Decision Table

`FastBlockCache` in [`src/core/fast.rs`](../../src/core/fast.rs) classifies extension encodings automatically from their `ExtensionDescriptor` and `IsaExtension` hooks:

| Tier | Mechanism | Eligible Operations | Authoring Contract | Bail-Out & Rollback |
| --- | --- | --- | --- | --- |
| **Tier 1: Inline Scalar Lowering** | `FastOpKind::ExtScalar` via `FastLoweredOp` | Hot pure-register ratified standard scalar ops (`Zicond`, `Zba`, `Zbb`, `Zbs`, `Zimop`, `Zcb` ALU ops, `Zcmop`) | Override `supports_fast_lowering() -> true` and `lower_fast()`, returning `FastLoweredOp::ScalarRr` or `ScalarImm`; call `lowered.apply(host)` inside `execute()` so single-step and [`src/core/fast.rs`](../../src/core/fast.rs) share the exact same descriptor (`FastScalarRrOp::eval` / `FastScalarImmOp::eval`). Requires `ratified == true`, `AtomicInstruction`, `RegisterCsrData`, `!tracks_xs()`, `!tracks_vs()`, and `registers_valid()`. | When `lower_fast_matched` rejects a lowering (`None`, `!registers_valid()`, `tracks_xs()`, or `tracks_vs()`), `try_build_ext_op` falls through to Tier 2 (`FastOpKind::ExtCall`) if `can_admit_ext_call` holds, or stops block building for Tier 3 single-step otherwise. |
| **Tier 2: Automatic In-Batch Authoritative Execution** | `FastOpKind::ExtCall` via `HartExtensionHost` (`HostMemory::Denied`) | All other ratified standard (`!Custom`, `ratified: true`), `AtomicInstruction`, `RegisterCsrData`, non-memory (`!may_access_memory`) ops (e.g., RVV `vsetvl*`/ALU/FP/mask/perm, `Zfa`, `Zfhmin` register ops, `Zawrs`) | Zero changes to [`src/core/fast.rs`](../../src/core/fast.rs) needed. Keep `may_access_memory = false` (the `EncodingClaim::new_*` default) and implement `execute()` normally through `ExtensionHost`. | `ExtCall` terminates the block and runs `attempt_extension` under `HostMemory::Denied`. Any trap, `VS == Off`, `FS == Off`, `vill`, or attempted memory/CBO access rolls back all touched GPRs/FPRs/`fcsr`/`mstatus`/extension state and bails to single-step with zero architectural effects. |
| **Tier 3: Single-Step Only** | Excluded from `FastBlockCache` | Memory-accessing ops (marked `EncodingClaim::with_memory_access()` — e.g., RVV loads/stores, `Zcb`/`Zfhmin` loads/stores, `Zicbom`/`Zicboz`), `ElementResumable`/`FaultOnlyFirst` ops, `ControlTransfer` / `PcDependent` / `PrivilegeChanging` ops, CSR instructions, `Custom` extensions, and `ratified: false` drafts | Mark every instruction that loads, stores, or issues a cache-block op with `.with_memory_access()`. Use `InstructionKind` and `ExecutionAtomicity` accurately in `EncodingClaim`. | `FastBlockCache` stops before the instruction so `RiscvCore::step` executes it with full `HostMemory::Port` / Sv39 / reservation / observation support. |

## 4. Implementing `IsaExtension`

1. **Declare `ExtensionDescriptor`:**
   - `ExtensionClass::Custom`: sets `misa.X = 1`; instruction claims must be 32-bit wholly inside `custom-0..3` (`0x0B`, `0x2B`, `0x5B`, `0x7B`); CSR claims must fall wholly inside Privileged Spec §2.1 custom CSR ranges.
   - `ExtensionClass::StandardOrDraft`: never sets `misa.X`. Draft extensions (`ratified: false`) must set `misa_bit: None`; ratified optional standard extensions (`ratified: true`) may declare only authorized optional standard `misa` letter bits (e.g., `V` with `ContextStatusClass::VectorVs`; nucleus letters `I/M/A/F/D/C/S/U` are never claimable). Standard/draft extensions may claim unclaimed sub-encodings inside shared standard opcodes (for example `OP`, `OP-V`, or `LOAD-FP`) not occupied by the active `IsaProfile` exact-encoding oracle ([`src/ext/oracle.rs`](../../src/ext/oracle.rs)), and may not claim `custom-0..3` opcodes, Privileged §2.1 custom CSR ranges, Debug Module CSRs (`0x7B0–0x7BF`), or Hypervisor/VS CSRs (`addr[9:8] == 0b10`).
   - Declare exact `InstructionKind` (`RegisterCsrData`, `ControlTransfer`, `PcDependent`, `PrivilegeChanging`), per-encoding `ExecutionAtomicity` (`AtomicInstruction`, or `ElementResumable`/`FaultOnlyFirst` for RVV vector memory), `.with_memory_access()` for any encoding that accesses memory or cache blocks, `ContextStatusClass` (`None`, `UserCustomXs`, or `VectorVs`), and `program_buffer_eligible` for Debug Mode program-buffer admission.
   - Declare `TransactionBudget { max_data_translations, max_data_transactions }`. `CompositionRoute::Bounded` / TLM composition checks `worst_case_fetch + max_data_translations * 5 + max_data_transactions <= 18` (`33` on `rva23-scalar`, `54` per element for `ElementResumable`/`FaultOnlyFirst` RVV), and runtime execution aborts with `SimulatorFailure` on overshoot.
2. **Keep per-Hart state and undo inside `ExtensionState`:**
   - Never use process-global statics or thread locals. `RiscvCore` owns `Vec<Box<dyn ExtensionState>>` (decoupled from `CsrFile` and `CoreState` so base CSR/AMO/FP/trap clones copy zero extension state) and resets it atomically on `reset`/`fresh_reset`/`ndmreset`. Note that `Machine::set_hart_state(CoreState)` restores base Hart state without overwriting live extension state.
   - **In-place undo vs. lazy `clone_box()` fallback:** `HartExtensionHost` records touched GPRs/FPRs in compact undo stacks and only snapshots extension state lazily on `host.state_mut()`. By default it calls `clone_box()` once before mutation (this works automatically even if `has_state: false` and `state_mut()` is called). Stateful hot extensions — such as `RvvState` in [`src/ext/rvv/state.rs`](../../src/ext/rvv/state.rs) — can override `supports_in_place_undo() -> true`, `begin_undo()`, `commit_undo()`, and `rollback_undo() -> bool` for zero-allocation execution and rollback.
   - Report `ExtensionStatus` (`Off`, `Initial`, `Clean`, `Dirty`) via `xs_status()` when `tracks_xs()` is true; `RiscvCore` caches the synthesized 2-bit `xs_bits` into `CsrFile`, which reflects `mstatus.XS`, `sstatus.XS`, `mstatus.SD`, and `sstatus.SD` automatically. For `ContextStatusClass::VectorVs`, the Hart enforces `mstatus.VS == Off` centrally and updates `mstatus.VS`/`sstatus.VS` on vector mutations.
3. **Execute through `ExtensionHost`:**
   - Use `host.read_gpr` / `host.write_gpr`, `host.read_fpr` / `host.write_fpr` / `host.read_fcsr` / `host.accrue_fflags`, `host.load` / `host.store` / `host.store_multi_chunk` / `host.execute_cache_block_op`, and `host.set_next_pc`. Never bypass Sv39 translation or access host RAM pointers directly.
   - Misaligned `host.load`/`host.store` trap (`LoadAddressMisaligned` / `StoreAddressMisaligned`), `host.store` writes are deferred until instruction retirement (and forwarded in-memory to overlapping reversible RAM loads), multi-store/`store_multi_chunk`/overlapping load-after-store require an explicitly configured reversible RAM target, non-reversible device reads (e.g., UART RBR) are rejected whenever any deferred store is pending and latch `SimulatorFailure` if followed by a handler trap or further fallible access, and snapshot/rollback transactions count against `max_data_transactions`.
4. **Implement routed CSRs with independent read/write intent:**
   - `read_csr` is invoked only when the Zicsr instruction performs an architectural read (never on `CSRRW[I] rd == x0`); `inspect_csr` serves non-mutating reads (`RiscvCore::read_csr*`, `Machine::read_csr*`, `MachineInspection::read_csr*`, `RiscVSimulator::read_csr*`, `debug_read_csr`; `CsrFile::read`/`write` cover base architectural CSRs only).
   - `write_csr` returns `CsrWriteOutcome { new_value, side_effects }` with the WARL-legalized stored value and explicit `CsrSideEffects` (`translation_epoch_changed`, `invalidate_fast_cache`, `xs_status_changed`, `vs_status_changed`).

## 5. Minimal Extension Authoring Checklist

1. Define `ExtensionDescriptor` with accurate `ExtensionClass`, `EncodingClaim` masks, `.with_memory_access()` on every memory/cache-block op, `TransactionBudget`, `ContextStatusClass`, and `program_buffer_eligible`.
2. Keep any per-Hart state in an `ExtensionState` struct (implement `supports_in_place_undo` / `begin_undo` / `commit_undo` / `rollback_undo` if the extension is stateful and hot in Tier 2 `ExtCall`).
3. Implement `IsaExtension::execute` (plus `read_csr`/`inspect_csr`/`write_csr` if claiming CSRs) strictly through `ExtensionHost` — check `host.fp_state_enabled()` before touching FPRs/`fcsr`.
4. If the extension is a hot pure-register ratified scalar op, add its `FastScalarRrOp`/`FastScalarImmOp` variant, implement `supports_fast_lowering` + `lower_fast`, and call `lowered.apply(host)` inside `execute()` without adding any concrete extension reference to [`src/core/fast.rs`](../../src/core/fast.rs).
5. For large decode or CSR matrices, generate inspectable Rust tables via declarative data + `build.rs` (procedural macros are retired).
6. Verify fast-vs-single-step parity (bare RAM, Sv39, `ExtCall`/lowering execution, and bail-out paths) using `ExtensionParityCase` and `assert_extension_fast_vs_single_step_parity` in [`src/ext/testing.rs`](../../src/ext/testing.rs).

## 6. Reference Modules

- Tier 1 inline scalar lowering: [`src/ext/zicond.rs`](../../src/ext/zicond.rs)
- Tier 2 automatic `ExtCall` + FP state gating: [`src/ext/zfa.rs`](../../src/ext/zfa.rs)
- Zero-allocation in-place undo (`ExtensionState`): [`src/ext/rvv/state.rs`](../../src/ext/rvv/state.rs)
- Reusable A/B parity test helper: [`src/ext/testing.rs`](../../src/ext/testing.rs)
- Differential & bail-out regression patterns: [`src/core/fast_ext_call_tests.rs`](../../src/core/fast_ext_call_tests.rs)
