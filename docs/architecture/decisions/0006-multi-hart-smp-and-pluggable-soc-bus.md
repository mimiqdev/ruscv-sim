# ADR-0006: Multi-hart SMP and pluggable SoC bus topology

**Status:** Draft
**Authority:** Proposed architectural design amending [ADR-0003](0003-runner-machine-and-platform-ownership.md) and [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) for future Milestone 7 (Multi-Hart SMP and Pluggable SoC Bus Topology) and enabling Milestone 8 (Pure-Rust Reference SoC Virtual Platform for Software Bring-up). Not an active milestone contract and not an implementation-status claim. This record activates only when accepted by the owner and rotated into [docs/dev-plan.md](../../dev-plan.md).
**Date:** 2026-12-19
**Owner:** Runtime, composition, memory coherence, and platform bus architecture
**Related decisions:** [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md)

> This draft defines the architectural contracts for scaling `ruscv-sim` from a single-hart simulator to a deterministic `N`-hart symmetric multiprocessing (SMP) system over a declarative, pluggable system-on-chip (SoC) bus. It preserves all single-hart semantics, public Rust APIs, C ABI entry points, SystemC TLM-2.0 single-hart adapters, and native fast-path invariants while establishing the board-composition and diagnostic foundations for a pure-Rust Reference SoC Virtual Platform (VP).

## 1. Context and problem statement

Through Milestone 5 and the active Milestone 6 contract in [docs/dev-plan.md](../../dev-plan.md), `ruscv-sim` implements an `RVA23S64` single-hart engine (`Sv57`, `PMP(16)`, `RVV 1.0`, `H` 1.0, `Svinval`, `Svnapot`, `Svpbmt`, `Svade`, `Svadu`, `Smstateen`, `Sscofpmf`, and Pointer Masking) booting upstream OpenSBI v1.9, Linux 6.12 LTS, and a Linux 6.12 KVM guest. Although [ADR-0003](0003-runner-machine-and-platform-ownership.md) §2 and [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §§10 to 11 reserve room for `N >= 1` harts sharing one `Platform`, the current codebase fixes `N = 1` and hardcodes one board topology across six places:

1. **Single-hart composition and `mhartid` reset drift.** `Installed` in [`src/machine/mod.rs`](../../../src/machine/mod.rs) owns a single `core: RiscvCore`. In [`src/core/mod.rs`](../../../src/core/mod.rs), `RiscvCore::reset` replaces `self.state` with `CoreState::default()`, resetting `CsrFile.mhartid` to `0` because `RiscvCore` stores no immutable hart identity outside `CoreState`. In [`src/csr/mod.rs`](../../../src/csr/mod.rs), `CsrFile::write` also retains a dead write arm for `machine::MHARTID` (`0xF14`) behind the read-only permission check.
2. **Hart-0-only interrupt wiring.** [`src/peripherals/clint.rs`](../../../src/peripherals/clint.rs) already models `Vec<u32>` for `msip` and `Vec<u64>` for `mtimecmp`, and [`src/peripherals/plic.rs`](../../../src/peripherals/plic.rs) already models `Vec<PlicContext>` with `0x80` enable strides and `0x1000` context strides. However, `SystemBus::with_config_and_slot` in [`src/platform/bus.rs`](../../../src/platform/bus.rs) instantiates `Clint::new(clint_base, 1, 0)` and `Plic::with_default_config(plic_base)` (2 contexts), exposing only `machine_interrupt_lines()` and `mtimecmp()` for Hart `0`.
3. **Single-hart debug selection.** `DebugModule` in [`src/dm/mod.rs`](../../../src/dm/mod.rs) stores scalar `haltreq`, `resumeack`, and `havereset` flags and gates operations on `self.hartsel == 0`.
4. **Cross-hart cache and reservation coherence under `run_fast_batch`.** [`src/memory/mod.rs`](../../../src/memory/mod.rs) provides byte-exact `CommittedWriteBookkeeping` (fronted by a 4,096-bucket counting bloom filter) and an atomic `write_generation` counter on `SimpleMemory`. Under `N > 1`, bumping one coarse `write_generation` on every stack or heap store on Hart `0` would force Hart `1` to flush its entire `FastBlockCache` in [`src/core/fast.rs`](../../../src/core/fast.rs) and `SoftwareTlb` in [`src/core/translation.rs`](../../../src/core/translation.rs) on every scheduling slice unless modified physical pages are tracked incrementally. In addition, `CommittedWriteBookkeeping` does not yet record which hart owns an invalidated `LR` watch to trigger prompt slice yielding on spinlock contention.
5. **Closed `SystemBus` device enum.** `RegionKind` in [`src/platform/region.rs`](../../../src/platform/region.rs) and `SystemBus` in [`src/platform/bus.rs`](../../../src/platform/bus.rs) hardcode eight region variants (`Ram`, `Clint`, `Plic`, `PlicGateway`, `TestSyscon`, `VirtioBlk`, `Uart`, `Htif`). Adding an executable reset-vector `BootRom`, a Clock, Reset, and Syscon controller (`CrgSyscon`), memory-mapped boot flash, or custom vendor MMIO IP blocks for Milestone 8 requires editing `SystemBus` internals rather than composing a declarative board description.
6. **No structured MMIO bring-up diagnostics.** Early firmware and Linux board-support-package (BSP) bring-up require opt-in register-level MMIO read and write traces and unmapped-address diagnostics that add zero overhead to the native RAM fast path when disabled.

Milestone 7 introduces deterministic multi-hart SMP (`1 <= N <= 32`) and a pluggable SoC bus in [`src/platform/`](../../../src/platform/) without regressing single-hart throughput or breaking `ruscv-virt`. Milestone 8 builds on that bus boundary to deliver a pure-Rust Reference SoC VP booting `BootROM -> OpenSBI v1.9 -> Multi-Hart Linux 6.12` alongside custom DMA and IRQ IP blocks.

```mermaid
flowchart TD
	Runner["Runner, CLI, and C ABI"] --> Machine["Machine (Owns HartSlot[0..N-1], Scheduler, DebugHub)"]
	Machine --> H0["HartSlot 0: RiscvCore (mhartid=0, SoftwareTlb, FastBlockCache)"]
	Machine --> HN["HartSlot N-1: RiscvCore (mhartid=N-1, SoftwareTlb, FastBlockCache)"]
	Machine --> Platform["Platform (BoardDescriptor and SoCBus)"]
	H0 -->|"PhysicalAccess"| Platform
	HN -->|"PhysicalAccess"| Platform
	Platform --> RAM["Shared Coherent RamSlot (SimpleMemory, DirtyPageLog, LR Watch Table)"]
	Platform --> CLINT["Multi-Hart CLINT (msip[0..N], mtimecmp[0..N], shared mtime)"]
	Platform --> PLIC["Multi-Context PLIC (2*N M and S Contexts, Level Gateways)"]
	Platform --> AddrMap["AddressMap and Opt-in MmioTraceSink"]
	AddrMap --> BootROM["Executable BootRom (Read-Only Fetch and Load)"]
	AddrMap --> CRG["CrgSyscon (Clocks, Reset Cause, Watchdog, Hart Gates)"]
	AddrMap --> Periph["UART16550, VirtIO-Blk, BootFlash, Custom Vendor DMA and IRQ IP"]
```

## 2. Multi-hart ownership and ADR-0003 preservation

This design amends [ADR-0003](0003-runner-machine-and-platform-ownership.md) §§2 to 3 to instantiate `1 <= N <= 32` harts inside `Machine` while keeping every module dependency direction enforced by [`tests/repo_policy.rs`](../../../tests/repo_policy.rs) intact.

### 2.1 Bus-free `RiscvCore` and immutable `mhartid`

1. **Hart cardinality bound (`MAX_SMP_HARTS = 32`).** `MachineConfig` accepts `num_harts` in `1..=32` (default `1`). Bounding `N` at `32` fits the 32-bit `HALTSUM0` (`0x40`) and `hawindow` registers in RISC-V Debug Specification 1.0, fits `u32` hart bitmasks with zero heap allocation on hot paths, and stays within `CLINT_SIZE` (`0xC000`, room for `4,095` `mtimecmp` slots) and `PLIC_SIZE` (`0x400_000`, room for `512` contexts or `256` M+S harts) with zero address-map growth.
2. **Immutable Hart identity and observation provenance.** Each `RiscvCore` owns an immutable `hart_id: u32` field outside `CoreState`, assigned at construction (`0..num_harts`) and preserved across `RiscvCore::reset`, `Machine::fresh_reset`, `ndmreset`, and `Machine::set_hart_state`. `RiscvCore::reset` seeds `CsrFile` with `mhartid = u64::from(self.hart_id)`. The unreachable `machine::MHARTID` write arm in [`src/csr/mod.rs`](../../../src/csr/mod.rs) is removed so `mhartid` (`0xF14`) is structurally read-only. `CommitRecord`, `TrapRecord`, and `ProgressRecord` in [`src/core/observation.rs`](../../../src/core/observation.rs) already carry `pub hart_id: u64`, and populating it from `self.hart_id` yields Spike-compatible `core   <N>:` multi-hart commit logs automatically.
3. **Zero reverse or peer coupling.** `RiscvCore` owns only its own `CoreState`, `CsrFile`, `SoftwareTlb`, `FastBlockCache`, `ext_states`, and `PhysicalAccess` ports. `src/core/`, `src/csr/`, `src/isa/`, `src/decode/`, `src/ext/`, and `src/platform/` continue to forbid any reference to `crate::machine` or `crate::executor`. A hart never holds a handle to another hart, `SystemBus`, or the scheduler.
4. **Homogeneous ISA composition.** All `N` harts in one `Machine` share the same validated `Arc<ExtensionRegistry>`, `IsaProfile`, `MaxPagingMode`, `PmpEntries`, and RVA23 capability flags from `MachineConfig`, while maintaining independent mutable per-hart `PmpBank`, `CsrFile`, `SoftwareTlb`, `FastBlockCache`, and `Vec<Box<dyn ExtensionState>>` instances.

### 2.2 `Machine` `Vec<HartSlot>` composition and `N = 1` compatibility

1. **`HartSlot` ownership.** `Installed` in [`src/machine/mod.rs`](../../../src/machine/mod.rs) replaces `core: RiscvCore` with `harts: Vec<HartSlot>` of length `num_harts`. Each `HartSlot` contains:
	- `core: RiscvCore` wired to per-hart `ValidatedPhysicalAccess` fetch and data ports carrying `initiator_hart = Some(hart_id)` provenance into the shared `Platform`;
	- `lifecycle: HartLifecycle` (`Running` or `Parked`, defined in §3.3);
	- `reset_pc: u64` and per-hart reset register seeds establishing deterministic reset entry state; and
	- per-hart diagnostic counters (`completed_turns: u64`, `retired_instructions: u64`).
2. **Full single-hart (`N = 1`) backward compatibility.**
	- `MachineConfig::new` defaults `num_harts` to `1`, `smp_slice_turns` to `64` (active only when `num_harts > 1`), and `board` to `ruscv-virt`.
	- When `num_harts == 1`, `run_fast_batch` retains its `4,096`-instruction batch cap (`quantum == 0`), direct `&mut self.harts[0].core` dispatch, exact cycle counts, and byte-identical stdout and signature behavior.
	- Existing single-hart `Machine` methods (`step`, `inspect`, `read_csr`, `write_csr`, `set_hart_state`, `set_haltreq`, `dcsr`, `write_dcsr`, `dpc`, `debug_resume`), `RiscVSimulator`, `load_and_run`, and every existing C ABI function in [`src/capi/mod.rs`](../../../src/capi/mod.rs) remain source- and ABI-compatible for `num_harts == 1`.
	- Multi-hart control and inspection add explicit hart-indexed APIs (`inspect_hart(hart_id)`, `inspect_all()`, `step_round()`, `read_hart_csr(hart_id, addr)`, `write_hart_csr(hart_id, addr, value)`, `set_hart_state_at(hart_id, state)`), and `MachineTurn` exposes `hart_id() -> u32`. Calling an unindexed hart-0 mutator such as `set_hart_state` when `num_harts > 1` returns `MachineError::AmbiguousHartSelection` rather than silently mutating Hart `0`.

## 3. Deterministic multi-hart scheduling and ADR-0004 amendment

This section amends [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §§5.1, 6, 8, and 10 to 11 to select a single-threaded, reproducible multi-hart turn-slice scheduler for native execution.

### 3.1 Bounded round-robin slice scheduler and deterministic tie-breaking

1. **Single-threaded deterministic interleaving.** An `N`-hart `Machine` executes on one host thread without host-thread concurrency across harts. Guest-visible ordering never depends on OS thread scheduling, lock contention, or hash-table order.
2. **Round-robin turn slices by ascending `mhartid`.** The scheduler maintains `next_hart_cursor: u32` (reset to `0` on `install`, `fresh_reset`, and `ndmreset`) and visits harts in cyclic ascending `mhartid` order `0, 1, ..., N - 1`. Each eligible hart receives a slice grant of up to `smp_slice_turns` turns (`NonZeroU64`, default `64` for `N > 1`, configurable down to `1` for strict single-turn lockstep execution).
3. **Pre-slice input admission and eligibility.** Before granting a slice to Hart `h`:
	- If `harts[h].lifecycle == HartLifecycle::Parked`, the scheduler skips Hart `h` (`0` turns, `0` `mtime` ticks).
	- If `harts[h].core.in_debug_mode()`, the scheduler skips normal guest execution for Hart `h` (`0` guest turns, while `DebugHub` services pending DMI program-buffer grants at the boundary).
	- `Machine` reads current shared `mtime` and `PresentedInterruptLines` for `h` from `Platform` and updates Hart `h`'s CSR time and interrupt line inputs.
	- If `harts[h].core.is_wfi_waiting()`, `Machine` performs ADR-0004's control-only wait-state re-evaluation (`(csr.mip() & csr.mie()) != 0 || core.haltreq()`). If the wake predicate is false, Hart `h` remains `WfiWaiting` and is skipped (`0` turns, `0` `mtime` ticks). If true, Hart `h` becomes `Runnable` and enters its slice.
4. **Mandatory intra-slice yield events.** Within a granted slice of `slice_limit` turns on Hart `h`, execution yields to `(h + 1) mod N` immediately upon any of the following boundaries:
	- `slice_turns_completed == slice_limit` or outer run turn-budget exhaustion;
	- any committed MMIO write by Hart `h` (including `CLINT.msip[j]` IPI stores, `CLINT.mtimecmp` or `mtime`, `PLIC` claim/complete/enable/priority, `CrgSyscon` hart control, `UART`, `VirtIO`, or `HTIF`), ensuring target harts observe IPIs and device state changes on their very next turn in the round;
	- any committed RAM store, `AMO`, or `SC` by Hart `h` that invalidates an active `LR` reservation held by a remote hart `j != h` (see §4.2);
	- Hart `h` retiring `WFI` into `WfiWaiting`, transitioning into `HartLifecycle::Parked`, or entering `StepOutcome::DebugHalted`; or
	- any `PlatformEvent` representing terminal exit or reset (`HtifWrite`, `SysconPoweroff`, `SysconReset`, `WatchdogReset`), RAM `tohost` exit command, or `StepOutcome::SimulatorFailure`.

### 3.2 Shared monotonic `mtime` progression and multi-hart WFI idle-skip

1. **Globally monotonic `mtime` (amending ADR-0004 §5.1 and §11.1).**
	- Platform `mtime` and Machine `virtual_time` form one shared clock across all `N` harts. Every completed Hart turn on any hart advances shared `mtime` by `1 iss_tick` (`1 ns` under `TickPeriod::DEFAULT`), committed before switching to the next hart.
	- `mtime` never rewinds between harts in a scheduling round. If Hart `A` reads `t0 = rdtime()`, stores `t0` to shared RAM, and Hart `B` observes that store and reads `t1 = rdtime()`, `t1 >= t0` holds unconditionally. Rewinding a local clock per hart slice is rejected because cross-CPU `rdtime` inversions break Linux `6.12` SMP timekeeping (`sched_clock`, `ktime_get`, and RCU stall detection).
	- Architectural `mcycle` and `minstret` remain private to each `RiscvCore` and advance only on turns executed by that hart, honoring its own `mcountinhibit` and `Sscofpmf` state.
	- Outer Runner turn limits (`--max-cycles` and `ExecutionResult.cycles`) count total completed Hart turns summed across all `N` harts, preserving equivalence with `N = 1` while reporting per-hart turn and instruction breakdowns in diagnostics.
2. **Multi-hart WFI idle-skip (amending ADR-0004 §§8.2 to 8.3).**
	- **Partial idle (at least one hart is `Runnable`):** `Machine` performs **no** WFI idle jump. Any `WfiWaiting` or `Parked` harts consume zero host CPU work and zero turn-budget slots while `Runnable` harts advance `mtime` through normal execution.
	- **Global WFI idle (zero harts are `Runnable` and at least one hart is `WfiWaiting`, with no Debug Mode abstract command in progress):** `settle_wait` computes each `WfiWaiting` hart `h`'s earliest locally enabled future timer delta across `mtimecmp[h]` (`mie.MTIE`), `stimecmp[h]` (`menvcfg.STCE && mie.STIE`), and `vstimecmp[h]` (`henvcfg.STCE && mie.VSTIE` under unsigned modulo-$2^{64}$ `mtime.wrapping_add(htimedelta[h])` arithmetic aligned with Milestone 6 M6-C). It takes the global minimum $\Delta_{\min}$ across all `WfiWaiting` harts, clamps to `virtual_deadline` if earlier, and advances shared `mtime` once by $\Delta_{\min}$ with zero retirements and zero `mcycle` or `minstret` increments.
	- After the idle advance, `Machine` republishes `mtime` and `PresentedInterruptLines` to all harts, sets `next_hart_cursor = 0`, and runs control-only wait-state re-evaluation in ascending `mhartid` order (`0..N - 1`) so simultaneous timer wakeups break ties deterministically by ascending `mhartid`.
	- **`NoProgress` condition:** reported only when zero harts are `Runnable` after current-time input admission and wait-state re-evaluation, no `WfiWaiting` hart has a locally enabled future timer compare, no `virtual_deadline` applies, and no hart is in `DebugHalted`.

### 3.3 OpenSBI HSM lifecycle, secondary hart boot, `ndmreset`, and debug groups

1. **Two declarative secondary-hart cold-reset policies (`SecondaryHartResetPolicy`).**
	- **`AllRunnableAtReset` (default for `ruscv-virt`):** on `install`, `fresh_reset`, and `ndmreset`, all `N` harts enter `HartLifecycle::Running` in M-mode at `entry_point` with `mhartid = h`. When boot handoff registers are configured on `N > 1`, each hart receives `a0 = u64::from(h)` and `a1 = dtb_paddr` (when `N == 1`, an explicit non-zero `BootRegs.a0` override continues to be honored verbatim). Unmodified upstream OpenSBI v1.9 (`fw_jump.bin` or `fw_dynamic.bin`) runs its M-mode coldboot lottery on the winning boot hart and parks all `N - 1` secondary harts inside OpenSBI's `sbi_hsm_hart_wait` (`wfi` with `mie.MSIE = 1`). Linux `6.12` brings secondary CPUs online through `SBI_EXT_HSM` (`hart_start`), which OpenSBI services in M-mode by writing `CLINT.msip[target_hart] = 1`, waking the secondary hart from `WfiWaiting` without host-side SBI emulation. Linux CPU hotplug offline (`hart_stop`) returns the hart to OpenSBI's M-mode `wfi` loop.
	- **`SecondaryParkedAtReset` (default for Milestone 8 `ruscv-ref-soc` and optional for bare-metal SMP ELFs):** Hart `0` resets into `HartLifecycle::Running` at the configured reset vector (`BootRom` base), while Harts `1..N - 1` reset into `HartLifecycle::Parked` (clock- and reset-gated). A `Parked` hart fetches nothing, accepts no interrupts, and participates in neither round-robin slices nor `settle_wait` timer calculations. Writing a secondary hart's boot address and release bit in the SoC `CrgSyscon` MMIO controller queues `HartControlAction::Start { hart_id, start_pc }`, which `Machine` applies at the end of the writing turn by resetting Hart `hart_id` to M-mode at `pc = start_pc` (preserving `mhartid = hart_id`) and transitioning it to `HartLifecycle::Running`. Asserting a secondary hart's stop bit in `CrgSyscon` transitions it back to `HartLifecycle::Parked` at its next turn boundary, matching OpenSBI `sbi_hsm_device` platform power-controller operations.
2. **Multi-hart Debug Module (`DebugModule`) and `ndmreset`.**
	- `DebugModule` in [`src/dm/mod.rs`](../../../src/dm/mod.rs) replaces scalar hart-0 flags with `[bool; MAX_SMP_HARTS]` arrays for `haltreq`, `resumeack`, and `havereset`, bounded by `num_harts`.
	- `dmcontrol.hartsel` (`0..num_harts`) addresses the selected hart, while `hartsel >= num_harts` reports `allnonexistent` and `anynonexistent` in `dmstatus`, matching existing single-hart behavior for `hartsel > 0`. `HALTSUM0` (`0x40`) reports the bitmask of halted harts across `0..num_harts`.
	- Debug Specification 1.0 §3.14 hart-array mask selection (`dmcontrol.hasel = 1`, `hawindowsel = 0`, 32-bit `hawindow` register at DMI `0x15`) enables synchronized halt and resume groups: a single `dmcontrol` write with `hasel = 1` applies `haltreq`, `resumereq`, or `ackhavereset` across `{hartsel}` united with `{h in 0..num_harts | (hawindow >> h) & 1 == 1}` in ascending `mhartid` order.
	- Asserting `dmcontrol.ndmreset = 1` aborts any active program-buffer command with `CMDERR_HALT_RESUME` and marks all `0..num_harts` unavailable (`allunavail = 1` in `dmstatus`). Deasserting `ndmreset` executes one coordinated `Machine::fresh_reset` across the shared `Platform` and all `N` harts, restoring RAM, `BootRom` and boot blobs, peripheral registers, and `SecondaryHartResetPolicy`, setting `havereset[h] = true` for all `h in 0..num_harts`, and re-applying any surviving `haltreq[h]`.

### 3.4 `fast_batch` admission bounds and single-step parity under SMP

For `num_harts == 1`, `run_fast_batch` admission and its `4,096`-turn limit remain unchanged. For `num_harts > 1` (`quantum == 0`, native RAM route, unobserved, no active debug step):

1. **Cross-hart timer and slice cap.** Before entering `run_fast_batch` on Hart `i`, `limit` starts at `min(remaining_slice_turns, remaining_run_budget)` (where `remaining_slice_turns <= smp_slice_turns`) and is capped by:
	- Hart `i`'s own future locally enabled timer compares (`mtimecmp[i]`, `stimecmp[i]`, and modulo-$2^{64}$ `vstimecmp[i]`); and
	- the earliest future locally enabled timer compare across **every other non-parked hart `j != i`** (`mtimecmp[j]`, `stimecmp[j]`, and modulo-$2^{64}$ `vstimecmp[j]`), plus `u64::MAX - mtime`.
	Capping `limit` against remote harts' armed timers guarantees that Hart `i`'s batch never advances shared `mtime` past another hart's timer wakeup or timer-interrupt assertion boundary.
2. **Immediate stop on MMIO, CSR, AMO, and IPI boundaries.** Because [`src/core/fast.rs`](../../../src/core/fast.rs) excludes all MMIO accesses, CSR instructions (including `rdtime`), `WFI`, and `AMO`/`LR`/`SC` instructions, any IPI write (`CLINT.msip`), device register access, or atomic operation exits `run_fast_batch` cleanly at the pre-instruction PC with `k < limit` retired instructions. Single-step executes that instruction once, and if it triggers an intra-slice yield rule (§3.1.4), the scheduler advances to the next hart immediately.
3. **Immediate stop on remote `LR` reservation invalidation.** Whenever any remote hart `j != i` holds an active `LR` reservation (`remote_watch_mask != 0`), `FastRamSlice.track_writes` is enabled. Each retiring store inside `run_fast_batch_on_ram` invokes `record_write.record_for_hart(i, off, len)`. If that store invalidates a watched span owned by any `j != i`, `run_fast_batch_on_ram` finishes retiring the store, sets `FastBatchOutcome.invalidated_remote_reservation = true`, and ends the batch immediately so the scheduler yields the slice after that exact instruction.
4. **Cycle-for-cycle fast-vs-single-step equivalence.** Because single-step slice execution applies the identical `slice_limit` calculation and the identical post-instruction slice-yield predicate, running any multi-hart workload with `fast_batch` enabled produces the exact same per-hart instruction stream, interleaving boundaries, register/CSR/RAM state, and `mtime` value as running with `fast_batch` disabled at the same `smp_slice_turns`.

## 4. Cross-hart memory coherence, `LR`/`SC` reservations, and fences

### 4.1 Sequential consistency over RVWMO

All `N` harts read and write one shared `SimpleMemory` backing buffer under deterministic turn-slice serialization with zero store buffers, zero out-of-order execution, and zero incoherent private data caches. Every committed store or `AMO` is globally visible to all harts as soon as the instruction retires. This execution model provides **Sequential Consistency (SC)**, which is a strictly stronger, conforming implementation of **RVWMO** (RISC-V Weak Memory Ordering) and **`Ztso`** (`FENCE.TSO`).

### 4.2 Shared-RAM `LR`/`SC` reservation invalidation contract

1. **Per-hart reservation ownership and byte-exact granule.** Each `RiscvCore` retains its single `CoreState::reservation: Option<ReservationSet>` in [`src/isa/rv64a/lr_sc.rs`](../../../src/isa/rv64a/lr_sc.rs), recording the exact physical span `[paddr, paddr + width)` (`4` bytes for `LR.W`, `8` bytes for `LR.D`, naturally aligned within the 8-byte `Zalrsc` reservation granule) and its 128-bit `(token, wrap_epoch)` `CommittedWriteSnapshot` issued by `SimpleMemory::CommittedWriteBookkeeping` in [`src/memory/mod.rs`](../../../src/memory/mod.rs).
2. **Owner-tagged watch entries.** `WatchEntry` in `CommittedWriteBookkeeping` adds `owner_hart_mask: u32` recording which harts currently hold a live `LR` snapshot on `(start, end)`. Establishing an `LR` on Hart `i` clears any previous reservation on Hart `i` and sets bit `i` on the new watch entry.
3. **Cross-hart and DMA invalidation rule.** Every committed physical write to shared RAM (from a single-step store, a `run_fast_batch` store, a successful `SC`, an `AMO`, `cbo.zero`, an RVV vector store, an implicit MMU PTE `A`/`D` update, an inbound Debug `SBA` write, or a peripheral `DmaPort` write) calls `bookkeeping.commit_by(writer_hart: Option<u32>, offset, len) -> bool`:
	- When `active.is_empty()`, `commit_by` returns `false` in `O(1)` with zero work.
	- When watches exist, `commit_by` checks the 4,096-bucket 64-byte-line counting bloom filter in `O(1)` and, on a non-zero bucket, removes every overlapping `(start, span_end)` watch entry across all harts, returning `true` iff any removed entry had `(entry.owner_hart_mask & !writer_bit) != 0` (meaning a remote hart's active reservation was invalidated).
	- A subsequent `SC` on any invalidated hart `j` observes that its 128-bit `(token, wrap_epoch)` is absent from `CommittedWriteBookkeeping::active`, fails conditionally (`rd = 1`) with zero memory mutation, and clears `CoreState::reservation`.
	- Faulting stores, faulting `AMO`s, and conditionally failing `SC`s commit zero bytes and invalidate zero reservations ([ADR-0002](0002-physical-access-transaction-and-fault.md) §5).

### 4.3 `FENCE`, `FENCE.I`, `SFENCE.VMA`/`HFENCE.*`, and `DirtyPageLog` cache coherence

| Mechanism | Architectural scope | Multi-hart simulator behavior |
| --- | --- | --- |
| `FENCE` (`iorw, iorw`, `rw, rw`, `FENCE.TSO`, `.aq`/`.rl`) | Orders Hart `i`'s memory and MMIO accesses relative to other harts and devices | Data ordering holds automatically under Sequential Consistency over shared `SimpleMemory`. Inside `run_fast_batch`, no MMIO accesses occur and all RAM writes commit under the `SimpleMemory` write lock before any later turn or MMIO access runs, so `FENCE` remains an architectural no-op that advances `PC` by `4` ([`src/isa/rv64i/fence.rs`](../../../src/isa/rv64i/fence.rs)). |
| `Zicbom` (`cbo.clean`, `cbo.flush`, `cbo.inval`) and `Zicboz` (`cbo.zero`) | Cache-block management (`64`-byte blocks) | Shared RAM has no dirty private L1 data lines, so `cbo.clean`, `cbo.flush`, and `cbo.inval` enforce privilege, `menvcfg`/`senvcfg`/`henvcfg`, translation, and PMP checks without data loss. `cbo.zero` commits 64 zero bytes through `PhysicalAccess`, invalidating overlapping `LR` watches and recording the dirtied 4 KiB physical page. |
| `FENCE.I` (`Zifencei`) | Synchronizes instruction fetch with prior data stores on the executing hart; cross-hart requires IPI (`SBI_EXT_RFENCE_REMOTE_FENCE_I`) | `FENCE.I` terminates any fast block and flushes the executing hart's `FastBlockCache`. In addition, `DirtyPageLog` (below) invalidates modified cached code pages across remote harts automatically on RAM writes so `FastBlockCache` never diverges from single-step fetch even before `FENCE.I`. |
| `SFENCE.VMA`, `SINVAL.VMA`, `HFENCE.VVMA`, `HFENCE.GVMA`, `HINVAL.*` | Strictly Hart-local address-translation fence; cross-hart TLB shootdown uses IPIs (`SBI_EXT_RFENCE`) | Bumps per-scope CSR epochs (`tlb_global_epoch`, `tlb_host_epoch`, `tlb_vs_epoch`, `tlb_hgatp_epoch`) and selectively flushes matching entries on the **executing hart's** `SoftwareTlb` only. Linux `6.12` SMP and KVM shoot down remote harts by writing `CLINT.msip[target]` through OpenSBI `SBI_EXT_RFENCE`, causing remote harts to execute local `SFENCE.VMA` or `HFENCE.*` in M-mode. |

**Cross-hart `DirtyPageLog` for `FastBlockCache` and `SoftwareTlb` coherence without false flushes:**
In single-hart mode today, `FastBlockCache` and `SoftwareTlb` track `SimpleMemory::write_generation` so self-modifying code and in-RAM PTE edits take effect immediately (matching single-step walks, which never cache stale PTEs). Under `N > 1`, `SimpleMemory::with_fast_slice` bumps `write_generation` once per batch while retiring multiple stores across one or more 4 KiB pages, and flushing remote harts' `FastBlockCache` and `SoftwareTlb` on every stack or heap store would collapse SMP cache hit rates. To preserve **100% single-step equivalence** with **zero false flushes** on ordinary data stores:

1. `SimpleMemory` maintains a fixed-size circular **`DirtyPageLog`** of `256` 4 KiB storage-page indices (`ring: [u32; 256]`) indexed by its own monotonic cursor `dirty_log_seq: u64` (with 1-entry last-page deduplication so repeated stack stores to the same 4 KiB page inside one `with_fast_slice` batch consume at most one ring slot), plus a monotonic `bulk_invalidate_gen: u64` incremented only on image load or bulk DMA writes exceeding 4 pages.
2. Each hart's `FastBlockCache` and `SoftwareTlb` stores `(synced_write_gen, synced_dirty_seq, synced_bulk_gen)`. When `current_write_gen == synced_write_gen`, synchronization completes in `O(1)` with zero ring reads.
3. When Hart `j` observes `current_write_gen != synced_write_gen` at turn or batch start:
	- If `current_bulk_gen == synced_bulk_gen` and `(current_dirty_seq - synced_dirty_seq) <= 256`, Hart `j` scans only `ring[seq % 256]` for `seq in synced_dirty_seq..current_dirty_seq`:
		- `FastBlockCache` tests `self.page_is_cached(page_idx_4k)` (`O(1)` bit test) and invalidates only overlapping cached code pages;
		- `SoftwareTlb` (when `!self.pt_pages_overflow`) tests `(page_pa >> 12)` against `self.pt_bloom` (`O(1)` bit test, probing `self.pt_pages` only on bloom hit) and calls `invalidate_all()` only if a tracked host, VS-stage, or G-stage page-table page of Hart `j` was modified.
	- Otherwise (if `current_bulk_gen != synced_bulk_gen`, `(current_dirty_seq - synced_dirty_seq) > 256`, or `pt_pages_overflow` is set), Hart `j` falls back conservatively to full `FastBlockCache::invalidate()` and `SoftwareTlb::invalidate_all()`.

## 5. Per-hart interrupt topology

1. **Multi-hart CLINT (`0x0200_0000`, `0xC000` bytes).**
	- `Clint` in [`src/peripherals/clint.rs`](../../../src/peripherals/clint.rs) is instantiated with `num_harts`:
		- `msip[h]` at `0x0000 + 4 * h` (`h in 0..num_harts`, bit 0 writable, bits `31:1` hardwired `0`), driving `mip.MSIP` on Hart `h`;
		- `mtimecmp[h]` at `0x4000 + 8 * h` (`h in 0..num_harts`, 64-bit read/write, reset `u64::MAX`, supporting 32-bit half-word and 64-bit doubleword accesses), asserting level `mip.MTIP` on Hart `h` iff `mtime >= mtimecmp[h]`;
		- shared 64-bit `mtime` at `0xBFF8`.
	- Accesses inside `[0x0000, 0xC000)` targeting unpopulated hart indices (`h >= num_harts`) continue to follow the ACLINT/SiFive compatibility rule (reads return `0`, writes are ignored without side effects).
2. **Multi-context PLIC 1.0.0 (`0x0C00_0000`, `0x400_000` bytes).**
	- `Plic` in [`src/peripherals/plic.rs`](../../../src/peripherals/plic.rs) is instantiated with `(plic_base, num_sources, 2 * num_harts)`:
		- `context 2 * h` drives Hart `h` M-mode external interrupt `meip[h]` (`cpu{h}_intc` interrupt `11`);
		- `context 2 * h + 1` drives Hart `h` S-mode external interrupt `seip[h]` (`cpu{h}_intc` interrupt `9`).
	- Enable bitmaps sit at `0x002000 + 0x80 * ctx`, priority thresholds at `0x200000 + 0x1000 * ctx`, and claim/complete registers at `0x200004 + 0x1000 * ctx`.
	- Level-gateway source tracking widens `plic_source_levels` from `u32` (31 sources) to `u64` (up to 63 external sources `1..=63`, default `32` on `ruscv-virt` and `64` on `ruscv-ref-soc`).
	- **Broadcast assertion and atomic claim across harts:** when an active external IRQ source `s` (such as `UART0` on source `10`, `VirtIO-blk` on source `8`, or a custom SoC IP on source `16..63`) is enabled in multiple contexts with `priority[s] > threshold[ctx]`, `find_highest_priority_interrupt(ctx)` asserts the external interrupt line on all matching harts. The first hart whose turn reads `CLAIM_COMPLETE` atomically sets `in_service[s]`, clears `pending[s]`, and causes post-turn line republication to deassert `meip` and `seip` on all other contexts. Any later hart reading `CLAIM_COMPLETE` receives `0`, matching PLIC 1.0.0 §7 and Linux `drivers/irqchip/irq-sifive-plic.c`.
3. **Per-hart `Sstc` and Hypervisor virtual interrupts.**
	- `stimecmp` (`0x14D`) and `vstimecmp` (`0x24D`) with `htimedelta` (`0x605`) remain per-hart CSRs in each `RiscvCore`, compared locally against shared `mtime` on every turn or slice boundary and in multi-hart `settle_wait` and `run_fast_batch`.
	- `SystemBus` / `SoCBus` exposes `interrupt_lines_for_hart(hart_id: u32) -> PresentedInterruptLines`, keeping `machine_interrupt_lines()` as an inline alias for `interrupt_lines_for_hart(0)`.

## 6. Pluggable SoC bus and declarative board composition (enabling Milestone 8)

To support both `ruscv-virt` and Milestone 8's **Pure-Rust Reference SoC VP** (`BootROM -> OpenSBI v1.9 -> Multi-Hart Linux 6.12` without requiring U-Boot) while keeping [`src/platform/`](../../../src/platform/) modular, physical routing evolves from a closed `RegionKind` switch into a validated `AddressMap`, `MmioDevice`, and `BoardDescriptor` architecture.

### 6.1 `MmioDevice`, `BusAccessContext`, and bounded `DmaPort`

1. **`MmioDevice` trait in `src/platform/`.** Every memory-mapped peripheral or ROM outside main `RamSlot` implements a uniform synchronous trait behind [ADR-0002](0002-physical-access-transaction-and-fault.md)'s `PhysicalBackend`:

```rust
pub trait MmioDevice: Send {
	fn name(&self) -> &'static str;
	fn size(&self) -> u64;
	fn supports_fetch(&self) -> bool {
		false
	}
	fn reset(&mut self);
	fn irq_mask(&self) -> u32 {
		0
	}
	fn read(
		&mut self,
		offset: u64,
		width: PhysicalWidth,
		access: PhysicalAccessKind,
		ctx: &mut BusAccessContext<'_>,
	) -> Result<PhysicalResponseBytes, PhysicalTargetRejectionReason>;
	fn write(
		&mut self,
		offset: u64,
		width: PhysicalWidth,
		payload: &[u8],
		ctx: &mut BusAccessContext<'_>,
	) -> Result<(), PhysicalTargetRejectionReason>;
}
```

2. **Executable read-only `BootRom` versus non-executable register MMIO.**
	- Standard MMIO peripherals keep `supports_fetch() == false`, causing instruction fetches to return `PhysicalTargetRejectionReason::UnsupportedCategory` (mapped by `RiscvCore` to `InstructionAccessFault`).
	- `BootRom` sets `supports_fetch() == true`, serves 1-, 2-, 4-, and 8-byte aligned `Fetch` and `DataRead` transactions from immutable firmware bytes (plus optional board boot-mode strap constants), and rejects `DataWrite` and `Atomic` requests with `PhysicalTargetRejectionReason::AccessDenied` (`StoreAccessFault`) and zero state mutation. `run_fast_batch` continues to target main `RamSlot` only. `BootRom` executes through the authoritative single-step `PhysicalAccess` fetch path during early reset handoff before jumping to OpenSBI in DRAM, so `run_fast_batch_on_ram` incurs zero multi-region checks.
3. **`BusAccessContext` and bounded `DmaPort`.**
	- `BusAccessContext` supplies `initiator_hart: Option<u32>`, `mtime: u64`, an event publisher `&mut dyn FnMut(PlatformEvent)` (extending `PlatformEvent` with `WatchdogReset` and `HartControl(HartControlAction)`), and an optional `&mut DmaPort<'_>` present **only** when the device's board registration declares `DmaPolicy::RamOnly`.
	- `DmaPort` generalizes `RamSlotDma` in [`src/platform/bus.rs`](../../../src/platform/bus.rs): every `dma.read_ram(paddr, buf)` and `dma.write_ram(paddr, bytes)` verifies that `[paddr, paddr + len)` lies wholly within `(ram_base, ram_size)` (forbidding peer-to-peer MMIO recursion), transfers bounded chunks (`<= 64 KiB`), and on `write_ram` atomically updates `SimpleMemory::write_generation`, `DirtyPageLog` or `bulk_invalidate_gen`, and `CommittedWriteBookkeeping::commit_by(None, offset, len)`. Any DMA write into guest RAM therefore automatically invalidates overlapping `LR` reservations, `FastBlockCache` blocks, and `SoftwareTlb` tracked PTE pages across all `N` harts.

### 6.2 `AddressMap` and declarative `BoardDescriptor`

1. **`AddressMap` validation (evolving `RegionMap` in [`src/platform/region.rs`](../../../src/platform/region.rs)).**
	- Built and validated once at `Platform` construction before any Hart runs:
		- rejects zero-sized apertures, `u64` address wraparound (`base.checked_add(size)`), and any pairwise overlapping regions across `RamSlot`, `BootRom`, `Clint`, `Plic`, and all registered `MmioDevice` slots;
		- validates that every `IrqBinding { local_irq_bit, plic_source }` references a valid PLIC source `1..num_sources`.
	- Runtime routing checks the hot `RamSlot` range `(ram_base, ram_size)` in `O(1)` first and resolves non-RAM addresses by binary search over the sorted disjoint aperture table (`O(log M)`), followed by automatic PLIC gateway reconciliation of only the target device's bound `IrqBinding` lines.
2. **`BoardDescriptor` and the two built-in pure-Rust boards.**

| Board ID | Reset policy and entry | Standard memory and interrupt map | Primary purpose |
| --- | --- | --- | --- |
| `ruscv-virt` (default) | `AllRunnableAtReset`; entry from ELF or `--raw` image (default `0x8000_0000`) | `0x0010_0000` SiFive Test Finisher (`4 KiB`), `0x0200_0000` CLINT (`N` harts), `0x0C00_0000` PLIC (`2*N` contexts, 32 sources), `0x1000_0000` NS16550A UART (IRQ 10), `0x1000_1000` VirtIO-blk (IRQ 8), `0x4000_0000` PLIC source-1 gateway, `0x4000_8000` HTIF, `0x8000_0000` RAM | Backward-compatible ISS, ACT4, Sail differential suites, C ABI, TLM-2.0 (`N=1`), and Milestone 7 SMP OpenSBI + Linux 6.12 verification ([`docs/platforms/ruscv-virt.dts`](../../platforms/ruscv-virt.dts) family). |
| `ruscv-ref-soc` (Milestone 8 target) | `SecondaryParkedAtReset`; Hart `0` resets to executable `BootRom` at `0x0001_0000`, Harts `1..N-1` held in CRG reset | `0x0001_0000` `BootRom` (`64 KiB`, read/execute), `0x0010_0000` `CrgSyscon` (`4 KiB`: PLL/clock-lock status, sticky `reset_cause`, boot-mode straps, watchdog, poweroff/reboot, per-hart `boot_addr[h]` and `hart_ctrl[h]`), `0x0200_0000` CLINT (`N` harts), `0x0C00_0000` PLIC (`2*N` contexts, 64 sources), `0x1000_0000` UART0 (IRQ 10), `0x1000_1000` VirtIO-blk (IRQ 8), `0x1001_0000` Custom Vendor DMA/IRQ Accelerator IP (`4 KiB`, IRQ 16, `DmaPolicy::RamOnly`), `0x2000_0000` Read-Only `BootFlash` Window (`32 MiB`: OpenSBI `fw_dynamic.bin`, DTB, kernel payload), `0x8000_0000` Shared DRAM | Pure-Rust Reference SoC VP for early firmware (`BootROM -> OpenSBI -> Multi-Hart Linux 6.12`) and custom Linux driver bring-up without external C++ or Verilog dependencies or U-Boot build complexity. |

External Rust library callers may also construct custom `BoardDescriptor` instances registering their own `MmioDevice` implementations, IRQ lines, boot straps, and `BootRom` images without editing `ruscv-sim` internals.

### 6.3 Opt-in bring-up diagnostics with zero native fast-path overhead

1. **Structured MMIO access trace (`MmioTraceSink`).**
	- Configured through `MachineConfig` or CLI (`--trace-mmio [all|<device>|<base>..<end>]`, disabled by default).
	- Intercepted strictly inside `SoCBus` non-RAM transaction dispatch, **never** on `RamSlot`, `SoftwareTlb`, or `run_fast_batch_on_ram`. When disabled, the cost on `run_fast_batch` is zero instructions and the cost on slow-path MMIO is one `if self.diagnostics.is_some()` check.
	- Emits deterministic structured records containing `(seq, mtime, hart_id: Option<u32>, initiating_pc: Option<u64>, privilege: Option<PrivilegeMode>, device: &'static str, paddr: u64, offset: u64, access: Fetch | Read | Write, width: u8, value: u64, result: Ok | Fault(PhysicalTargetRejectionReason))`. Passing `hart_id` and `initiating_pc` as diagnostic request provenance conforms to [ADR-0002](0002-physical-access-transaction-and-fault.md) §1 without moving trap or translation semantics out of `RiscvCore`.
2. **Unmapped and illegal MMIO access diagnostics.**
	- When `--warn-mmio` (or `--trace-mmio`) is enabled, any physical access to an unmapped address, write to read-only `BootRom` or `BootFlash`, misaligned device register access, or unsupported access width (such as a 32-bit word write to byte-only `UART16550`) logs an immediate structured diagnostic naming `hart_id`, `pc`, `paddr`, `width`, `access`, rejection reason, and nearest mapped `AddressMap` region, while returning the exact guest architectural access-fault trap required by [ADR-0001](0001-hart-execution-outcome-and-observation.md) §2.
3. **Deterministic SMP replay log.**
	- Following [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §11.2, every asynchronous host input (`receive_uart` RX byte, `set_external_irq` level transition, `write_fromhost`) is admitted only at turn or slice boundaries and stamped with `(virtual_time, source_id, admission_seq)`. Recording that input stream (`--record-inputs <path>`) and replaying it (`--replay-inputs <path>`) with identical `(BoardDescriptor, num_harts, smp_slice_turns, images)` reproduces identical multi-hart interleaving, MMIO traces, and guest behavior bit-for-bit.

### 6.4 Preservation of SystemC TLM-2.0 (`ADR-0002` and `ADR-0004`)

1. **Single-hart TLM-2.0 preserved unchanged.** For `num_harts == 1` on `ruscv-virt`, `Transport::Tlm` (blocking `b_transport`, DMI direct-memory grants, `quantum > 0` temporal decoupling, host-elapsed suspending RAM targets, `DeviceTargets` for UART and HTIF, `TurnCompletionBound` across `Sv39`/`Sv48`/`Sv57`/`H`/`RVV`, and [`src/capi/mod.rs`](../../../src/capi/mod.rs)) remains untouched.
2. **Fail-closed multi-hart and custom-board TLM boundary.** Selecting `Transport::Tlm` with `num_harts > 1` or with a non-`ruscv-virt` `BoardDescriptor` returns `Err(MachineError::UnsupportedTransport)` during `Machine` validation before allocating targets or mutating state. Multi-hart SystemC TLM-2.0 co-simulation is an explicit non-goal for Milestones 7 and 8.

## 7. Alternatives considered

1. **Spawn one host OS thread per simulated hart over `Arc<RwLock<SimpleMemory>>`.**
	- *Rejected for Milestones 7 and 8.* Host thread scheduling makes instruction interleaving, `mtime` readings, PLIC IRQ claim winners, and `LR`/`SC` contention non-deterministic across runs, violating [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §11.1 and making SMP kernel bring-up bugs irreproducible. Fine-grained locking on every simulated memory access would also slow down single-core and low-hart-count fast batches compared to lock-held slice execution (`smp_slice_turns = 64`).
2. **Rewind `mtime` to the start of the round for each hart's `64`-turn slice.**
	- *Rejected.* If Hart `0` writes `t0 = rdtime()` at slice offset `+50` to shared RAM and Hart `1` reads that variable at slice offset `+5` of a rewound clock, Hart `1` observes `rdtime() < t0`. Linux `6.12` requires `CSR_TIME` to be globally monotonic across CPUs; rewinding causes unsigned delta underflow in kernel timekeeping and RCU. Advancing shared `mtime` monotonically by `1 iss_tick` per completed turn preserves causal monotonicity and reduces identically to `N = 1`.
3. **Flush all remote harts' `FastBlockCache` and `SoftwareTlb` whenever `SimpleMemory::write_generation` increments.**
	- *Rejected.* Under round-robin SMP, almost every 64-turn slice performs stack or heap stores. Unconditional generation-mismatch flushes would wipe every hart's 4,096-slot block cache and software TLB on every context slice. Indexing the 256-entry 4 KiB `DirtyPageLog` on `SimpleMemory` by its deduplicated `dirty_log_seq` cursor preserves `O(1)` bitset checks for code and tracked PTE pages, maintaining 100% single-step parity with zero false invalidations on ordinary data writes.
4. **Trap-and-emulate SBI (`HSM`, `IPI`, `RFENCE`, `TIME`) inside the Rust host instead of running M-mode firmware.**
	- *Rejected.* `ruscv-sim` already runs real upstream OpenSBI v1.9 in M-mode ([docs/verification/linux-boot.md](../../verification/linux-boot.md)), exercising M-mode PMP, `menvcfg`, `Sstc`, `mideleg`/`medeleg`, and `CLINT` hardware paths. Emulating SBI on the host would bypass M-mode architectural verification and break Milestone 8's `BootROM -> OpenSBI -> Linux` bring-up flow.
5. **Require U-Boot in Milestone 8's Reference SoC VP boot chain.**
	- *Rejected for Milestone 8 initial scope.* `BootROM -> OpenSBI v1.9 (fw_dynamic) -> Multi-Hart Linux 6.12` exercises the hardware reset vector, `CrgSyscon` clock/reset/strap initialization, M-mode firmware handoff, FDT discovery, SMP HSM wakeup, and S-mode OS driver stack without introducing an external U-Boot cross-build dependency. A later milestone can load U-Boot S-mode payloads on the same `ruscv-ref-soc` board unchanged.

## 8. Phased delivery sketch, acceptance gates, and non-goals

### 8.1 Milestone 7 phased delivery and acceptance gates

| Phase | Scope | Required verification level and acceptance gate |
| --- | --- | --- |
| **M7-A: Pluggable SoC bus and opt-in diagnostics (`N = 1` parity)** | Introduce `MmioDevice`, `BusAccessContext`, bounded `DmaPort`, validated `AddressMap`, `BoardDescriptor` (`ruscv-virt`), and opt-in `MmioTraceSink` and `--warn-mmio` under [`src/platform/`](../../../src/platform/) with `num_harts = 1`. | **Component + Public ELF + ACT4 + Real-OS:** 100% pass on `scripts/check.sh`, `scripts/test_capi_smoke.sh`, ACT4 (`1,228/1,228`), all four Sail `0.17.1` differential suites, and `scripts/verify_linux_boot.sh --require-ext4` (including exact OpenSBI Native versus TLM+DMI cycle parity); structured MMIO trace and unmapped-access unit and ELF tests; `<= 1%` native fast-path throughput delta when diagnostics are disabled. |
| **M7-B: Multi-hart ownership, coherent `LR`/`SC` + `DirtyPageLog`, and deterministic scheduler** | Immutable per-hart `mhartid`, `Vec<HartSlot>` in `Machine`, multi-hart `Clint(N)` and `Plic(2*N)`, owner-tagged `LR`/`SC` watch invalidation with immediate slice yield, `DirtyPageLog` cross-hart `FastBlockCache` and `SoftwareTlb` sync, multi-hart `settle_wait`, `SecondaryHartResetPolicy`, and multi-hart `DebugModule` (`hartsel`, `HALTSUM0`, `hawindow`, `ndmreset`). | **Component + Public ELF:** deterministic `2`-hart and `4`-hart bare-metal ELF test suite verifying `LR`/`SC` and `AMO` spinlock contention, `CLINT.msip` IPI ping-pong, cross-hart self-modifying code (`DirtyPageLog` + `FENCE.I`), cross-hart PTE updates + IPI `SFENCE.VMA` and `HFENCE.*` shootdown, staggered and tied multi-hart `WFI` timer wakeups, racing PLIC shared-IRQ claims, multi-hart DMI halt/resume/`ndmreset`, and **bit-exact fast-vs-single-step parity** at `smp_slice_turns = 1` and `64`; 100% `N = 1` regression gates passing. |
| **M7-C: Multi-hart OpenSBI v1.9 and Linux 6.12 SMP end-to-end verification** | CLI `--cpus <1..32>` and `--smp-slice <TURNS>`, multi-hart `ruscv-virt` device trees (`2` and `4` CPUs), deterministic input record and replay (`--record-inputs` and `--replay-inputs`), and pinned `CONFIG_SMP=y` Linux `6.12.120` verification script. | **Public ELF + Real-OS SMP:** upstream OpenSBI v1.9 + `4`-hart Linux `6.12.120` (`--isa rva23s64 --cpus 4`) booting cleanly to BusyBox userspace; `/proc/cpuinfo` confirming Harts `0..3` online with `mmu : sv57`; `/proc/interrupts` showing non-zero per-CPU timer, IPI, and PLIC counts; parallel multi-process userspace stress (`clone`, pipes, futexes, concurrent RVV context switches across CPUs, and `virtio-blk` ext4 I/O); Linux CPU hotplug offline and online through OpenSBI HSM (`hart_stop` and `hart_start`); bit-identical replay across repeated runs; clean `syscon-poweroff`. |

### 8.2 Milestone 8 phased delivery and acceptance gates

| Phase | Scope | Required verification level and acceptance gate |
| --- | --- | --- |
| **M8-A: Pure-Rust Reference SoC hardware blocks (`ruscv-ref-soc`)** | Implement `ruscv-ref-soc` `BoardDescriptor`: executable write-protected `BootRom` (`0x0001_0000`), `CrgSyscon` (`0x0010_0000` with clock-lock, sticky `reset_cause`, boot straps, watchdog, and `SecondaryParkedAtReset` hart-release registers), read-only `BootFlash` (`0x2000_0000`), and a documented Reference Custom Vendor DMA/IRQ IP block (`0x1001_0000`, PLIC IRQ 16, bounded `DmaPort`). | **Component + Public ELF:** bare-metal SoC bring-up ELFs proving `BootRom` instruction fetch and write-fault rejection, `CrgSyscon` strap readout and secondary hart release (`Parked -> Running`), watchdog timeout and warm-reset `reset_cause` persistence (`POR`, `SW_RESET`, `WDT_RESET`), custom IP `DmaPort` RAM transfers invalidating active `LR` watches and cached pages, and `--trace-mmio` and `--warn-mmio` diagnostic output. |
| **M8-B: End-to-end `BootROM -> OpenSBI -> Multi-Hart Linux 6.12` and custom driver bring-up** | Pure-Rust/RISC-V bare-metal `BootROM` image, warning-free `ruscv-ref-soc` device tree, OpenSBI v1.9 `fw_dynamic.bin` handoff from `BootFlash` to DRAM, `4`-hart SMP Linux `6.12` boot, and a userspace or driver validation tool exercising the Reference Custom Vendor DMA/IRQ IP block. | **End-to-End Reference SoC VP:** cold reset at `0x0001_0000` (`BootRom`) -> `CrgSyscon` init -> OpenSBI v1.9 (`fw_dynamic`) -> `4`-hart Linux `6.12` SMP shell -> custom IP DMA loopback and PLIC IRQ 16 verification -> warm reboot verifying `reset_cause == SW_RESET` -> clean poweroff, accompanied by a reproducible software bring-up and MMIO diagnostic guide. |

### 8.3 Explicit non-goals for Milestones 7 and 8

- **Weak memory model reordering:** no out-of-order store buffers or relaxed RVWMO interleaving exploration (Sequential Consistency is a conforming RVWMO implementation).
- **Host multi-threaded parallel hart execution:** harts run on one deterministic host thread in Milestones 7 and 8.
- **Multi-hart SystemC TLM-2.0:** `Transport::Tlm` remains single-hart (`num_harts == 1`) on `ruscv-virt` and fails closed on `num_harts > 1` or custom boards.
- **U-Boot in Milestone 8:** Milestone 8 proves `BootROM -> OpenSBI v1.9 -> Multi-Hart Linux 6.12` directly without U-Boot.
- **AIA (`Smaia`/`Ssaia`, IMSIC, APLIC) and RISC-V IOMMU:** Milestones 7 and 8 use multi-hart CLINT, multi-context PLIC 1.0.0, and physical `DmaPort` RAM bounds checking.
- **Nested virtualization, `Sdtrig` debug triggers, and JIT compilation:** remain separate future roadmap items.

## 9. Codebase touchpoint map for future implementation

- Machine composition, `HartSlot` scheduler, multi-hart `settle_wait`, and `run_fast_batch`: [`src/machine/mod.rs`](../../../src/machine/mod.rs), [`src/machine/platform.rs`](../../../src/machine/platform.rs), [`src/machine/debug_hub.rs`](../../../src/machine/debug_hub.rs)
- Hart immutable `mhartid`, multi-hart commit observation, fast block cache, and software TLB sync: [`src/core/mod.rs`](../../../src/core/mod.rs), [`src/core/observation.rs`](../../../src/core/observation.rs), [`src/core/fast.rs`](../../../src/core/fast.rs), [`src/core/translation.rs`](../../../src/core/translation.rs), [`src/csr/mod.rs`](../../../src/csr/mod.rs)
- Coherent RAM `DirtyPageLog` and owner-tagged `LR`/`SC` watch bookkeeping: [`src/memory/mod.rs`](../../../src/memory/mod.rs), [`src/isa/rv64a/lr_sc.rs`](../../../src/isa/rv64a/lr_sc.rs), [`src/isa/rv64i/fence.rs`](../../../src/isa/rv64i/fence.rs)
- Pluggable SoC bus, `AddressMap`, `MmioDevice`, `BoardDescriptor`, and opt-in diagnostics: [`src/platform/bus.rs`](../../../src/platform/bus.rs), [`src/platform/region.rs`](../../../src/platform/region.rs)
- Multi-hart interrupt controllers and existing DMA peripheral pattern: [`src/peripherals/clint.rs`](../../../src/peripherals/clint.rs), [`src/peripherals/plic.rs`](../../../src/peripherals/plic.rs), [`src/peripherals/virtio_blk.rs`](../../../src/peripherals/virtio_blk.rs)
- Multi-hart Debug Module (`hartsel`, `HALTSUM0`, `hawindow`, `ndmreset`) and single-hart C ABI boundary: [`src/dm/mod.rs`](../../../src/dm/mod.rs), [`src/capi/mod.rs`](../../../src/capi/mod.rs)
