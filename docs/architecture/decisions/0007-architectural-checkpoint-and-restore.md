# ADR-0007: Architectural checkpoint and restore

**Status:** Accepted
**Authority:** Normative architectural contract for Milestone 9 (architectural checkpoint/restore, active in [docs/dev-plan.md](../../dev-plan.md)). It amends [ADR-0003](0003-runner-machine-and-platform-ownership.md) §3 (lifecycle), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §8.2 and the drain rules that reserve "future checkpoint/restore", [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md) (`ExtensionState`), and [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) §§6.1 and 6.3 (`MmioDevice`, deterministic replay). It is not an implementation-status claim: source code and passing tests establish implemented behavior.
**Date:** 2026-12-21
**Accepted:** 2026-12-21
**Owner:** Runtime, lifecycle, and state-ownership architecture
**Related decisions:** [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md), [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md)

> This record defines what a `ruscv-sim` checkpoint contains, where one may be taken, how a restored Machine is rebuilt, and the determinism contract a restore must meet. It closes the deferral left open by ADR-0003 §3 ("future drain/checkpoint/restore") and ADR-0004 ("The checkpoint representation itself is deferred") without changing any guest-visible behavior of a run that does not checkpoint.

## 1. Context and problem statement

After Milestones 1–8, `ruscv-sim` boots unmodified OpenSBI v1.9 and 4-hart Linux 6.12 on `ruscv-virt` and `ruscv-ref-soc`, runs a single-vCPU KVM guest, and replays recorded asynchronous inputs byte-identically. Every one of these runs starts at power-on reset. As a result:

1. **Re-boot is the dominant cost.** Real-OS verification scripts (`scripts/verify_linux_boot.sh`, `scripts/verify_linux_smp.sh`, `scripts/verify_kvm_guest.sh`, `scripts/verify_ref_soc.sh`) spend most of their wall time reaching a shell before running the few seconds of workload they actually check. Interactive users pay the same boot on every launch.
2. **Late failures are expensive to bisect.** `--record-inputs` / `--replay-inputs` ([ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) §6.3.3) make a failure reproducible, but always from tick `0`. There is no way to resume close to the failure.
3. **State ownership is only implicitly complete.** ADR-0003 says the Machine, Harts, and Platform own explicit state, but nothing proves that the union of that state determines the future of a run. Hidden state (host-side buffers, derived caches that leak into behavior, callback-held values) would be a latent determinism bug today and a hard blocker for any future JIT or parallel-execution mode.
4. **The lifecycle already reserves the hook.** `Machine::request_quiesce` / `Machine::try_drain` reach `Lifecycle::DrainComplete` ([`src/machine/admission.rs`](../../../src/machine/admission.rs)). ADR-0003 §3 lists checkpoint/restore among operations that require it, and ADR-0004 requires such an operation to invalidate translations, compiled blocks, DMI, and interrupt-derived state. The representation, the eligible boundary, and the equivalence proof are not defined.

## 2. Decision summary

| # | Decision |
| --- | --- |
| D1 | A checkpoint captures **architectural and Platform state only**. Derived caches are never captured; a restore rebuilds them cold. Host bindings are never captured; a restore rebinds them. (§3) |
| D2 | A checkpoint may be taken only at a **checkpoint-eligible `DrainComplete` boundary** (§4). A request that lands elsewhere is deferred deterministically to the next eligible boundary. |
| D3 | Each layer **owns the encoding of its own state** through plain snapshot data types defined in that layer. The Machine composes them. No layer reaches into another, and the dependency directions of ADR-0003 and `tests/repo_policy.rs` are unchanged. (§5) |
| D4 | A restore **constructs a fresh Machine from the checkpoint's canonical effective-configuration record**, then installs the captured state over it. It never patches a running Machine. Milestone 9 restores only built-in boards and in-tree extensions, identified by stable IDs. (§6) |
| D5 | The format is a **versioned, self-describing, canonical, digest-bound container**. Unknown versions, unknown sections, missing sections, and digest mismatches fail closed. There is no cross-version migration in Milestone 9. (§7) |
| D6 | **Determinism contract:** continuing from a restored checkpoint is observably byte-identical to the uninterrupted run, and checkpoint encoding is idempotent. (§8) |
| D7 | Unsupported compositions (TLM transport, external C-ABI/callback devices, a custom `BoardDescriptor` or caller-defined `IsaExtension`, an attached debugger, active record/replay, a device or extension without a snapshot implementation) **fail closed** with a dedicated error rather than producing a partial checkpoint. (§9) |

## 3. State classification (D1)

Every piece of mutable state reachable from an installed Machine belongs to exactly one class. A Milestone 9 implementation must document the class of every field it touches, and a unit test must keep the classification exhaustive for the snapshot types (§10).

### 3.1 Captured: architectural and Platform state

**Per hart (`HartSlot` / `RiscvCore`):**

- `CoreState`: `pc`, `regs` (with `x0` captured as `0` and validated as `0` on restore), `privilege`, `virtualized`, `fpr`, `fcsr`, and the complete `CsrFile` storage, including PMP bank, counters, `mcountinhibit`, `Sscofpmf` overflow state, `stimecmp`/`vstimecmp`, `htimedelta`, `H`-extension and `Smstateen` state, and any CSR capability overrides that were applied at construction;
- `reservation` (the LR reservation record), so an `SC` after restore succeeds or fails exactly as it would have;
- `RiscvCore` execution state held outside `CoreState`, most importantly `wfi_wait` (a retired WFI whose wake sample is still pending). Losing it would make a restored Hart fetch instead of returning `Waiting`, changing scheduling and time;
- the immutable `hart_id` (validated, not restored, since it is construction identity);
- `HartLifecycle` (`Running`/`Parked`), `reset_pc`, `completed_turns`, `retired_instructions`, and the `dm_haltreq` latch;
- every installed extension's per-hart `ExtensionState` (for example the RVV register file, `vtype`, `vl`, `vstart`), through the hook defined in §5.2.

`CoreState::branch_taken` and `CoreState::instruction_length` are step-transient. At an eligible boundary they hold their between-step values; the checkpoint asserts that rather than storing them. Every `RiscvCore` field outside `CoreState` is classified individually. The §10 classification test enumerates exactly this table and fails when a field is added without an entry. It is enforceable, not advisory: the test (or the snapshot function itself) destructures `RiscvCore`, `CoreState`, `HartSlot`, `Installed`, `SystemBus`, and each built-in device struct **exhaustively, without `..`**, so adding a field is a compile error until it is classified. Because those fields are private, each destructuring lives in the struct's owning module or one of its child (test) modules, which can see private fields. For example, `RiscvCore` and `CoreState` are destructured in `src/core/`, `SystemBus` in the `src/platform/bus` module, and `Installed`/`HartSlot` in `src/machine/`. This is the same per-layer ownership as D3, and no layer exposes its fields to another for this purpose.

| `RiscvCore` field | Class | Rule at an eligible boundary |
| --- | --- | --- |
| `hart_id` | Construction identity | Assigned by Machine construction; the snapshot records it and restore validates it, never overwrites it. |
| `wfi_wait` | Captured | Saved and restored. |
| `ext_states` | Captured | Saved through the §5.2 hook. |
| `unresolved_physical_access` | Reject | Must be `None`. `Some` means an unknown physical completion, which ADR-0004 treats as a failed or uncertain Machine, so checkpointing is refused (§4 condition 5). |
| `memory_journal`, `gpr_destinations`, `current_instruction_length`, `debug_word` | Step-transient | Must hold their between-step values (`None` / `0` / default). The checkpoint asserts this and stores nothing. |
| `observation_demand`, `observed_before_ext`, `observed_ext_vrf` | Host binding (observation) | `observation_demand` is re-derived from the caller's observation settings on restore. The two `observed_*` buffers must be `None` at the boundary. |
| `debug` (`HartDebug`) | Reject unless idle | The Hart must be outside Debug Mode with no pending debug request (§9). The idle `HartDebug` value is reconstructed. |
| `fast_cache`, `fast_stats`, `software_tlb`, `native_ram_tlb` | Derived (§3.2) | Rebuilt empty. |
| `isa`, `max_paging_mode`, `pmp_entries`, `pointer_masking`, `svinval`, `svnapot`, `svade`, `svadu`, `ssstateen`, `sscofpmf`, `hypervisor`, `capability_overrides`, `extensions`, `smp_mode`, `base_addr`, `verbose`, `trap_handler`, `decoder`, `executor` | Construction | Rebuilt from the effective-configuration record (§6.4), never from a state section. |
| `instruction_mem`, `data_mem`, `instruction_access`, `data_access`, `physical_storage_alignment`, `ram_window`, `ram_tohost_window`, `native_ram_handle`, `physical_permission_checker` | Construction (port wiring) | Rewired by Machine construction. |

A test-only field such as `inject_haltreq_after_fetch` is outside the contract, but the classification test still lists it.

**Machine scheduler (`Installed`):** `active_hart_cursor`, `slice_turns_completed`, `consecutive_idle_jumps_without_turn`, the virtual deadline currently in force, and the effective boot handoff (`boot_regs`, `boot_a2`, Hart 0 reset vector) that a later warm or watchdog reset re-applies.

**Platform (`SystemBus` and devices):**

- RAM contents (all of `[ram_base, ram_base + ram_size)`);
- the Platform-side LR watch table, so cross-hart reservation invalidation after restore matches the uninterrupted run;
- CLINT `mtime`, `mtimecmp[0..N]`, `msip[0..N]`, and `virtual_time_bias`;
- PLIC priorities, pending, per-context enables, thresholds, claimed/in-service state, and gateway source levels (`plic_source_levels`), including levels last driven by the host through `set_external_irq`;
- UART 16550 registers, RX FIFO contents, interrupt state, and any TX byte the guest has written but the host sink has not yet received;
- HTIF `tohost`/`fromhost` values and committed-write count;
- VirtIO-MMIO block device registers, negotiated features, queue configuration, `avail`/`used` cursors, interrupt status, and the **full disk contents** (for both `VirtioBlkBackend::Memory` and `VirtioBlkBackend::File`, see §6.3);
- `ruscv-ref-soc` devices: `CrgSyscon` (`reset_cause`, straps, clock-lock, watchdog load/count/armed state, `boot_addr[h]`, `hart_ctrl[h]`) and the Reference Custom Vendor DMA/IRQ IP (registers, status, IRQ line). `BootRom` and `BootFlash` are immutable, so they are captured as a payload digest plus their bytes (§7.2) rather than as mutable state;
- the pending warm reset kind, if any (see §4 for why it must be empty at an eligible boundary).

### 3.2 Derived: rebuilt cold, never captured

`FastBlockCache`, `SoftwareTlb`, `DirtyPageLog` and its cursors, `SimpleMemory::write_generation`, committed-write bloom filters, decode caches, fast-path statistics (`--fast-path-stats`), DMI grants, and any Hart- or profile-derived interrupt-presentation cache. ADR-0004 requires checkpoint/restore to invalidate these; this ADR satisfies that requirement by construction: a restored Machine never had them.

A derived structure that cannot be rebuilt from captured state is, by definition, misclassified hidden state. That is a defect to be fixed in the owning layer, not a reason to capture the cache.

### 3.3 Lifecycle identity: never captured

The admission `generation` (owned by `Admission` in [`src/machine/admission.rs`](../../../src/machine/admission.rs), advanced on install and reset) identifies a Machine incarnation, not guest state. It is not part of any state section. A restore allocates a fresh generation (§5.4), and §8.2 idempotence is therefore unaffected by it. The checkpoint header may record the source generation as non-semantic diagnostic metadata that is excluded from every equivalence comparison.

### 3.4 Host bindings: rebound, never captured

Console stdin/stdout, `uart_sink`, `htif_write_callback`, `syscon_callback`, `platform_event_sink`, `MmioTraceSink` and `--warn-mmio`, commit-log writers, signature output paths, host file paths, and the RBB/OpenOCD socket. The restoring caller supplies them again. Their absence or presence must not change architectural behavior. Only host-observable output (what bytes arrive and where) may differ.

## 4. Checkpoint-eligible boundary (D2)

A checkpoint is legal only when **all** of the following hold:

1. the Machine is in `Lifecycle::DrainComplete` (ADR-0003 §3 and ADR-0004 §8.2), so no Hart turn, physical transaction, callback, or observation delivery is in flight;
2. no `InstructionInProgress` continuation is held host-side for any hart. Architectural partial progress (for example a nonzero `vstart` after a resumable vector turn) is fine because it lives in captured state;
3. no Platform event is queued for return: `pending_platform_events` is empty, `pending_terminal_event` is false, `pending_on_time_failure` is `None`, and no warm reset is pending;
4. no device holds host-side work it has not yet committed to captured state (in the current design, DMA engines and VirtIO requests complete synchronously within a turn, so this is a validation, not a new mechanism);
5. the Machine is not in a failed or uncertain state (`MachineStatus::failed == false`, `uncertain == false`).

### 4.1 Pending-request state machine

A checkpoint request is owned by the Runner (CLI driver or Rust API caller), never by a Hart or device, and moves through these states:

1. **Armed.** The trigger is registered. The Runner evaluates it only **between** returned `MachineTurn` / `step_round` / fast-batch results, after it has fully consumed that result's events and boundary facts. It is never evaluated during a turn, during a fast batch, or while a boundary receipt is being delivered. A fast batch is not cut short by a UART trigger. For a vtime trigger the Runner may bound batches with the existing virtual deadline (`set_virtual_deadline`), which is not observable because fast batches and single steps are architecturally equivalent (ADR-0005).
2. **Fired.** The trigger is satisfied at the first such inter-turn point: `virtual_time >= T` for `--checkpoint-at-vtime`, or the pattern completes within committed TX bytes for `--checkpoint-on-uart`. The Runner admits no further turn and calls `request_quiesce()` followed by `try_drain()`. Because the Runner is between turns, no work is in flight, and `try_drain()` succeeds without running guest code. The Runner delivers the `DrainReport` events exactly as it would deliver them at that point in a run without a checkpoint.
3. **Eligibility check.** At `DrainComplete` the Machine evaluates §4 conditions 2–5. If they hold, it writes the checkpoint (§5.4), and the request is **done**.
4. **Deferred.** If they do not hold, the Runner calls `resume()`, admits exactly one more turn (or round), and returns to step 2. It never skips a turn and never drops an event.

A request issued on a Machine that is already in `DrainComplete` goes straight to step 3.

**Drain transparency.** On the native transport with quantum `0`, a `request_quiesce` / `try_drain` / `resume` cycle at an inter-turn point must not change any architectural, Platform, or observable state: `acknowledge_drain`'s local-time commit moves no time when the local offset is `0` (always the case without a quantum), the sync count does not change. The ledger's private anchor is rewritten on every drain, and the drained events are delivered unchanged. The anchor rewrite is allowed only because the anchor cannot reach architectural state, Platform state, event delivery, checkpoint bytes, or any supported observable on that route; the ledger is not captured (it is TLM-route state, and TLM is refused, §9). §10 must prove it: a run that drains and resumes at every boundary is byte-identical to one that never drains. This property, together with boundaries and eligibility being deterministic functions of captured state and admitted inputs, makes the deferral deterministic. The checkpoint records the `virtual_time`, per-hart `completed_turns`, the trigger, and the number of deferral steps taken.

Triggers in Milestone 9 are:

- an explicit Rust API call on a drained Machine;
- reaching a requested `virtual_time` (CLI `--checkpoint-at-vtime`);
- the first occurrence of a byte pattern in guest UART TX output (CLI `--checkpoint-on-uart`), evaluated on committed TX bytes, which are deterministic guest output, not host input.

When checkpointing is not requested, no trigger check runs on the native fast path. Trigger evaluation lives only at boundaries that already exit `run_fast_batch`, so the Milestone 6 throughput anchor (`4bb1b8f`) is preserved (§11).

## 5. Ownership and layering (D3)

### 5.1 Per-layer snapshot types

Each layer defines plain-data snapshot types for its own state and two operations of the form "produce a snapshot of my state" and "install a snapshot into a freshly constructed instance of me". The concrete names and signatures are implementation choices; the rules are normative:

- `src/core/` snapshots `CoreState` and asks each installed extension for its state (§5.2). It does not see the Platform.
- `src/platform/` snapshots RAM, the LR watch table, CLINT, PLIC, and each device slot (§5.3). It does not see the Machine.
- `src/machine/` owns the container, the scheduler state, `HartSlot` metadata, the effective configuration header, and the composition of the per-layer snapshots. It is the only layer that reads or writes the checkpoint file.
- Snapshot types are **separate from the live structs**. Deriving `serde` traits on live internal structs is not allowed, because that would couple the on-disk format to internal layout and make every refactor a format break.

### 5.2 `ExtensionState` snapshot hook (amends ADR-0005)

`ExtensionState` gains additive, default-implemented methods to encode its state into a versioned byte section and to decode such a section into a freshly constructed state for the same extension. The default implementation reports "not checkpointable". An extension whose per-hart state is non-empty and that keeps the default makes checkpointing fail closed (D7) whenever it is installed. Each section is keyed by the extension's stable identifier plus a per-extension schema version.

Every in-tree extension with per-hart state (including RVV 1.0 and any `rva23` scalar extension with state) must implement the hook in Milestone 9.

### 5.3 `MmioDevice` snapshot hook (amends ADR-0006 §6.1)

`MmioDevice` gains the same pair of additive, default-implemented methods. The default reports "not checkpointable", and any installed device that keeps the default makes checkpointing fail closed. A device's section is keyed by its board slot (aperture base and `name()`), not by host identity. Every built-in device on `ruscv-virt` and `ruscv-ref-soc` must implement the hook in Milestone 9.

### 5.4 Lifecycle amendment (ADR-0003 §3)

`checkpoint` is a read-only lifecycle operation: it requires `DrainComplete` plus §4, mutates no architectural or Platform state, and leaves the Machine in `DrainComplete` so the caller may `resume()` or `teardown()`. `restore` is a construction operation (§6). It produces a Machine in `DrainComplete` with a new `generation`, never a Machine that is already `Running`.

## 6. Restore (D4)

### 6.1 Construction

A restore:

1. reads and fully validates the container (§7) before allocating guest RAM;
2. rebuilds the effective `MachineConfig` from the checkpoint's **canonical effective-configuration record** (§6.4). Every construction-affecting value comes **only** from that record. A caller-supplied value that conflicts with it is a hard error, not an override;
3. constructs the Machine exactly as POR construction would, including all derived structures in their empty state;
4. installs each layer's snapshot into its freshly constructed owner;
5. rebinds host bindings supplied by the caller (§3.4);
6. returns the Machine in `DrainComplete`.

No step may run guest instructions, advance time, deliver interrupts, or emit Platform events.

### 6.2 Image metadata

A restored Machine does not need the original ELF or raw image: RAM already holds it. The checkpoint stores the subset of `LoadImage` metadata that later behavior depends on (entry point, tohost/fromhost symbol addresses, signature symbol range) and the image manifest digest already used by `ReplayHeader.image_and_blob_manifest_sha256`.

### 6.3 Disk backends

The checkpoint embeds the disk contents and the VirtIO `read_only` policy, and a restore reapplies that policy unchanged. On restore, the disk is materialized as `VirtioBlkBackend::Memory` by default, so a restored run never writes to the host file the original run used. The restore never needs that file; if a later run still holds it open, it can no longer corrupt the restored run. Persisting a restored run's disk back to a host file is excluded from Milestone 9 (§12).

### 6.4 Effective-configuration record and reconstructible compositions

The header carries one canonical record of every `MachineConfig` value that affects construction. It is validated in full before construction. At minimum, the record holds:

- **Platform and transport:** `platform` and `transport` (must be native), `dmi`, and `quantum` (must be `0`).
- **Board:** the built-in board ID (`ruscv-virt` or `ruscv-ref-soc`) and every plain-data `BoardDescriptor` parameter: secondary-hart reset policy, reset vector, fixed RAM base, `warm_reboot_on_syscon_reset`, `boot_straps`, and the `BootRom`/`BootFlash` bytes (stored in sections) and digests.
- **Device targets:** `MachineConfig::devices`, which must be the canonical empty selection (`DeviceTargets::none()`). Any host UART or HTIF target is a TLM-route composition and is refused (§9).
- **Harts and scheduling:** `num_harts`, `smp_slice_turns`, `max_consecutive_idle_jumps`, the tick period, and the **effective** `MachineConfig::secondary_hart_reset_policy`. That value is separate from the board's policy: `with_board` seeds it from the board, but `with_secondary_hart_reset_policy` can change it later, and `Installed` stores and uses the `MachineConfig` value. Restore reapplies it after rebuilding the board and validates that the installed value matches.
- **Memory map:** RAM base and size, and the tohost/fromhost addresses.
- **ISA:** the ISA profile and the **resolved** value of every capability override (`max_paging_mode`, `pmp_entries`, `pointer_masking`, `svinval`, `svnapot`, `svade`, `svadu`, `ssstateen`, `sscofpmf`, `hypervisor`, RVV enablement, VLEN, `Zvbb`, `Zvfhmin`), plus `allow_unbounded_native_extensions`.
- **Extensions:** the ordered list of installed extensions as stable in-tree extension IDs, each with its schema version.
- **Boot:** the boot handoff registers, `boot_a2`, and the boot blob manifest digest.
- **VirtIO:** presence, capacity, and `read_only`.

"Resolved" means the value after profile defaults are applied, so a checkpoint does not depend on how a later build chooses defaults.

A `BoardDescriptor` holds device factories as runtime closures ([`src/platform/board.rs`](../../../src/platform/board.rs)), and `MachineConfig::extensions` holds caller-supplied `IsaExtension` objects. Neither can be rebuilt from a file. Milestone 9 therefore supports checkpoint and restore only for the two **built-in** boards and for **in-tree** extensions, each resolved by stable ID through a constructor table in the machine layer. A board is reconstructed as "built-in constructor for the recorded ID, then the recorded plain-data parameters applied through the same public setters". The device registrations, which are the only part held as closures, must therefore be exactly the built-in set.

Board IDs alone don't prove that, so M9-A defines an **exact-built-in predicate** on `BoardDescriptor` ([`src/platform/board.rs`](../../../src/platform/board.rs)) and requires it at checkpoint time. The predicate does not rely on a list of mutators. It:

1. builds the canonical descriptor for the recorded ID and applies the recorded plain-data parameters through the public setters;
2. is a method of `BoardDescriptor` itself, so it can see the private fields, and compares that canonical descriptor field by field with the live one, using an **exhaustive destructuring without `..`** of both, so a new `BoardDescriptor` field is a compile error until the predicate handles it. This covers every private construction field, including `id`, both built-in flags, `plic_num_sources`, `has_explicit_reset_policy`, and the parameters;
3. compares the device registration list entry by entry on its plain-data part (`name`, `base`, `size`, `dma_policy`, `irq_bindings`). Factory closures cannot be compared, so the predicate also requires the built-in flag to still be set. Only registration-changing paths clear it, which today means `with_device` and `with_id`.

Setter tests remain as behavioral coverage. For each recorded parameter (reset vector, RAM base, boot images, straps, warm-reboot policy, board secondary reset policy), a built-in-ID descriptor with that parameter changed must round-trip through checkpoint/restore with the changed value. A descriptor after `with_device` or `with_id` must be refused. Any descriptor that fails the predicate, and any extension without an in-tree ID, fails closed **at checkpoint time** (§9). A caller-provided constructor registry for custom boards and extensions is a later extension of this ADR (§12).

## 7. Format (D5)

### 7.1 Container

A checkpoint is one file:

1. a fixed magic and a `u32` container format version;
2. a UTF-8 JSON header (`serde`, `deny_unknown_fields`) holding the effective configuration (a superset of `ReplayHeader`'s fields), the trigger and boundary facts (§4), the section table (tag, length, SHA-256 of the section payload), and the `LoadImage` metadata (§6.2);
3. binary sections in the order of the section table;
4. a SHA-256 trailer over everything before it.

The SHA-256 implementation already used by `src/machine/replay.rs` is reused, so the format adds no dependency.

### 7.2 Sections and canonical encoding

- **RAM and disk** are encoded as fixed-size pages (4 KiB for RAM, 512-byte sectors grouped into 4 KiB blocks for disk). All-zero pages are elided by an index bitmap. Elision is canonical: a page is elided **iff** it is all-zero.
- **Every other section** has a fixed field order, little-endian integers, and explicit lengths, with no host-dependent padding, maps with unordered iteration, or timestamps.
- `BootRom` and `BootFlash` payloads are stored once, with digests checked against the header.
- Optional compression is excluded from Milestone 9. The format leaves room for a later section flag.

### 7.3 Versioning

Milestone 9 accepts exactly one container version and exactly the per-section schema versions the running build knows. Anything else fails closed with a message naming the section and both versions. Forward and backward migration are excluded from Milestone 9 (§12).

## 8. Determinism contract (D6)

Let `R` be a native run from POR with a fixed configuration and fixed admitted inputs, and let `B` be any checkpoint-eligible boundary of `R`. Let `C = checkpoint(R at B)` and `R'` be the run produced by `restore(C)` followed by the same remaining admitted inputs.

1. **Continuation equivalence.** From `B` onward, `R'` is byte-identical to `R` in:
   - guest UART TX bytes;
   - commit and trap logs (when enabled for both), modulo the log prefix before `B`;
   - HTIF/`tohost` values, Platform events, and exit code;
   - signature output;
   - per-hart `completed_turns` and `retired_instructions`, `virtual_time`, and `mtime` at every later boundary;
   - the final architectural state digest (the same snapshot types, encoded canonically).
2. **Idempotence.** `checkpoint(restore(C))`, taken immediately with no further execution, is byte-identical to `C`, except for the non-semantic header metadata (trigger, deferral count, source generation, §§3.3 and 4.1), which is excluded from the comparison.
3. **Cache independence.** Restoring `C` into a process whose other Machines have warm caches, or after a different prior history in the same process, does not change `R'`.
4. **No-checkpoint transparency.** A run that requests no checkpoint is unchanged in every observable by this ADR, including throughput (§11).

The fast-vs-single-step equivalence of ADR-0005 still holds across a restore: a restored Machine may take fast batches immediately because its caches start empty, and an empty cache is always a valid cache state.

## 9. Fail-closed rules (D7)

Checkpoint and restore return a dedicated `MachineError` variant naming the reason, and write no partial file, when:

- the transport is `Transport::Tlm` (with or without DMI or a nonzero quantum), or a `DevicePath`/C-ABI-attached external device is present;
- the board fails the exact-built-in predicate, `MachineConfig::devices` is not the empty selection, or an installed extension has no stable in-tree ID (§6.4);
- an RBB debug server is attached, the Machine was started `--halted`, or any hart is in Debug Mode;
- `--record-inputs` or `--replay-inputs` is active (combining checkpoint with record/replay is excluded from Milestone 9, §12);
- any installed `ExtensionState` or `MmioDevice` keeps the default "not checkpointable" hook;
- §4 cannot be satisfied before the run ends (the run's report states that the requested checkpoint was not taken).

A restore additionally fails closed on any format, digest, version, or configuration-conflict error (§§6.1, 7), before any guest RAM is allocated.

`PlatformKind::Flat` on native transport is supported. It has no devices beyond RAM and HTIF.

## 10. Verification when implemented

| Level | Required proof |
| --- | --- |
| Component | <ul><li>A round trip of every snapshot type.</li><li>A classification test that fails to compile or fails when a field is added to `RiscvCore` (per the §3.1 table, including `hart_id`), `CoreState`, `CsrFile` storage, `HartSlot`, `Installed`, `SystemBus`, or a built-in device without a classification decision.</li><li>A `ruscv-virt` checkpoint with a non-default effective `MachineConfig::secondary_hart_reset_policy` that restores with the same policy and the same hart lifecycle.</li><li>Fail-closed tests for every §9 rule and every §7 corruption class: truncated file, flipped section byte, wrong trailer, unknown section, unknown version, configuration conflict.</li><li>Idempotence (§8.2).</li><li>Fail-closed checkpoint of a custom board and of a caller-defined extension.</li><li>§4.1 requests while already drained, requests whose trigger fires inside a fast batch, and drain transparency (drain and resume at every boundary leaves the run byte-identical, and a checkpoint taken right after a drain-and-resume cycle is byte-identical to one taken without it).</li></ul> |
| Public ELF path | <ul><li>Bare-metal ELFs on `ruscv-virt` (`N = 1` and `N = 4`) and `ruscv-ref-soc`, covering a Hart in WFI across `B` (it must stay `Waiting` until the same interrupt wakes it), timer interrupts across `B`, a pending PLIC claim across `B`, a live LR reservation across `B` (both own-hart `SC` and remote-hart invalidation), RVV with nonzero `vstart`, `V = 1` guest execution under `H`, a watchdog armed across `B`, and a VirtIO request issued after `B`.</li><li>Each runs uninterrupted and checkpointed at several `B`, then compares per §8.1.</li><li>A sweep that checkpoints at every eligible boundary of one short SMP program.</li></ul> |
| Real OS | <ul><li>4-hart Linux 6.12 on `ruscv-virt` and on `ruscv-ref-soc`: checkpoint at the shell prompt (`--checkpoint-on-uart`), restore, run a scripted workload, and compare with an uninterrupted run per §8.1.</li><li>KVM guest checkpointed with `V = 1` active.</li><li>Record the boot-to-shell wall time saved.</li></ul> |
| ACT4 | No change expected. ACT4 runs without checkpointing, and 1,228/1,228 non-regression is required. |

## 11. Performance

A run without checkpoint requests must stay within the existing paired-benchmark tolerance against the Milestone 6 anchor (`>= 0.97x`, `0` cycle delta) for `rva23u64_native`, `rva23s64_native`, and `rva23s64_kvm`, measured with `scripts/bench_m6_baseline.py`. Checkpoint and restore wall time and file size are reported for the real-OS cases but are not gated in Milestone 9.

## 12. Non-goals for Milestone 9

- Incremental, differential, or copy-on-write checkpoints, and compression.
- Cross-version format migration.
- Checkpointing TLM/SystemC compositions and C-ABI checkpoint entry points.
- Custom `BoardDescriptor` instances and caller-defined `IsaExtension`s (a later milestone may add a caller-provided constructor registry keyed by stable ID and schema version).
- Combining checkpoint/restore with `--record-inputs` / `--replay-inputs` (a later milestone may bind a replay stream to a checkpoint digest and resume it mid-stream).
- Checkpointing with a debugger attached, and reverse execution.
- Persisting a restored run's disk to a host file.
- Live migration between processes or hosts beyond reading the same file.

## 13. Alternatives considered

1. **Replay from tick `0` instead of snapshotting.** *Rejected as the only mechanism.* It already exists and stays useful, but its cost grows with run length and it cannot help interactive or CI boot-skipping.
2. **Host process snapshots (`fork`, CRIU).** *Rejected.* They are host- and OS-specific, capture host bindings and derived caches, cannot be inspected or versioned, and prove nothing about state ownership.
3. **`serde` derives on live internal structs.** *Rejected.* This is the fastest to write, but it makes every internal refactor (including Milestone 9-0's module split) a format break, and it silently captures caches and host handles.
4. **Capturing derived caches for faster warm-up.** *Rejected.* Warm-up is cheap relative to boot, and capturing caches would make cache-coherence bugs persistent across restores.
5. **Checkpointing at any turn boundary, including with queued events or a pending warm reset.** *Rejected.* That would require encoding host-side queues and partial reset sequencing. Deterministic deferral to the next eligible boundary (§4) costs at most a few turns.

## 14. Phased delivery

| Phase | Scope | Level reached |
| --- | --- | --- |
| **M9-0** | Behavior-preserving split of oversized modules (`src/core/mod.rs`, `src/csr/mod.rs`, `src/machine/mod.rs`, `src/platform/bus.rs`) so each piece of §3 state lives in an identifiable module. No format, no API change. Delivered in PR #339. | Component (no observable change) |
| **M9-A** | Snapshot types and hooks (§5), container (§7), Rust API (`checkpoint` on a drained Machine, `restore` constructor), §9 fail-closed rules, and the Component and Public ELF proofs of §10. | Component + Public ELF |
| **M9-B** | CLI (`--checkpoint-out`, `--checkpoint-at-vtime`, `--checkpoint-on-uart`, `--restore`), README/README-zh updates, the Real-OS proofs of §10, an integration with the verification scripts that uses a checkpoint to skip re-boot, and the §11 benchmark gate. | Real OS (plus ACT4 non-regression) |

## 15. Codebase touchpoint map

Paths reflect the Milestone 9-0 module split.

- Lifecycle, admission `generation`, and drain: [`src/machine/admission.rs`](../../../src/machine/admission.rs), [`src/machine/mod.rs`](../../../src/machine/mod.rs) (`Machine`, `request_quiesce`, `try_drain`), [`src/machine/owned.rs`](../../../src/machine/owned.rs)
- `Installed` scheduler state, construction, and `acknowledge_drain`: [`src/machine/installed.rs`](../../../src/machine/installed.rs); `MachineConfig`: [`src/machine/config.rs`](../../../src/machine/config.rs); Platform wrapper and events: [`src/machine/platform.rs`](../../../src/machine/platform.rs)
- Replay header and SHA-256 reused by the container: [`src/machine/replay.rs`](../../../src/machine/replay.rs)
- Hart state: [`src/core/state.rs`](../../../src/core/state.rs) (`CoreState`), [`src/core/mod.rs`](../../../src/core/mod.rs) (`RiscvCore` fields); CSR storage: [`src/csr/storage.rs`](../../../src/csr/storage.rs); extension state: [`src/ext/mod.rs`](../../../src/ext/mod.rs)
- Platform, devices, and RAM: [`src/platform/bus.rs`](../../../src/platform/bus.rs) (`SystemBus`), [`src/platform/bus/`](../../../src/platform/bus/), [`src/platform/board.rs`](../../../src/platform/board.rs), [`src/platform/device.rs`](../../../src/platform/device.rs), [`src/platform/ref_soc_devices.rs`](../../../src/platform/ref_soc_devices.rs), [`src/platform/ledger.rs`](../../../src/platform/ledger.rs), [`src/peripherals/`](../../../src/peripherals/), [`src/memory/mod.rs`](../../../src/memory/mod.rs)
- Derived caches rebuilt on restore: [`src/core/fast.rs`](../../../src/core/fast.rs), [`src/core/translation.rs`](../../../src/core/translation.rs)
