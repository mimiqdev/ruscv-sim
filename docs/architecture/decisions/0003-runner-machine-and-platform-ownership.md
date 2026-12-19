# ADR-0003: Runner, Machine, and Platform ownership

| Field | Value |
| --- | --- |
| Status | Accepted |
| Authority | Normative semantic contract; not an implementation-status claim |
| Date | 2026-09-03 |
| Accepted | 2026-09-07 |
| Owner | Runtime and composition architecture |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) |
| Supersedes | None |

> This is a documentation-only decision. It defines semantic ownership and dependency
> direction; it does not select Rust layouts, constructors, trait signatures, callback
> shapes, serialization, scheduling algorithms, address maps, transport APIs, or a
> migration sequence. It does not claim that the target boundaries are implemented.

**2026-10-28 amendment:** The [program-buffer composition amendment](#2026-10-28-amendment-program-buffer-composition) extends this target for the owner-approved [successor contract](../../dev-plan.md). It changes no implementation claim or guest-execution ownership.

**2026-10-30 amendment:** The [system-bus-access composition amendment](#2026-10-30-amendment-system-bus-access-composition) extends this target for the owner-approved [successor contract](../../dev-plan.md). It changes no implementation claim or guest-execution ownership.

**2026-11-03 amendment:** The [compressed-profile composition amendment](#2026-11-03-amendment-isa-profile-selection) makes the ISA profile Machine composition configuration for the approved [successor contract](../../dev-plan.md). It changes no implementation claim or guest-execution ownership.

**2026-11-03 floating-point amendment:** The [floating-point profile amendment](#2026-11-03-amendment-floating-point-profiles) extends the profile set for the approved [successor contract](../../dev-plan.md). It changes no implementation claim or guest-execution ownership.

**2026-11-04 default-profile amendment:** The [default-profile amendment](#2026-11-04-amendment-default-profile) changes the default selection for the approved [successor contract](../../dev-plan.md). It changes no implementation claim or guest-execution ownership.

**2026-12-19 amendment (ADR-0006):** Accepted [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) (§§2, 3.3.2, 6.1.3–6.2) amends §§2–3 for homogeneous `1..=32`-hart `Machine` composition (`Vec<HartSlot>`), typed `ResetKind` transitions, declarative `BoardDescriptor` composition, and moving `PlatformEvent` (alongside new `HartControlAction` and `ResetKind`) into `src/platform/mod.rs` with `src/machine/mod.rs` re-exports under the [Milestone 7 contract](../../dev-plan.md).

## Context

The product must provide a standalone instruction set simulator (ISS) now and a
composable Virtual Platform (VP) later without implementing RISC-V architectural
semantics twice. The target architecture and
architecture principles establish one Hart, Hart-owned
architectural semantics, Platform-owned physical routing, Machine-owned
composition, and Runner-owned application orchestration. The
current implementation inventory records that the public
path does not yet have those boundaries.

Today, [`src/executor.rs`](../../../src/executor.rs) concentrates ELF loading,
RAM/UART/HTIF construction, the instruction loop, limits, observations,
signature extraction, tohost polling, and `ExecutionResult` construction in
`load_and_run`; its `SystemBus` is a concrete RAM/UART/HTIF switch. The CLI in
[`src/main.rs`](../../../src/main.rs) calls `load_and_run_file`, while
`RiscVSimulator` exposes a second flat-memory loop with different address/device
behavior. See the current implementation inventory for
wiring and test status; these are evidence for this decision, not target
execution engines.

`RiscvCore`, `ElfLoader`, memory, peripheral, TLM, and debug modules remain
component boundaries rather than the target composition. The current loader
returns a flattened buffer and the public core step a generic result, so this ADR
defines target contracts without claiming they are separated in code.

ADR-0001 defines the semantic Hart outcomes and observation ownership consumed by
this record: a completed step yields `InstructionRetired`, `TrapEntered`, or
`SimulatorFailure`. Control-boundary facts are always available; materialized
commit/trap records are optional and subscriber-gated. ADR-0002 defines the one
transport-neutral Hart-initiator `PhysicalAccess` boundary consumed here: all Hart
physical accesses use the same raw-byte transaction vocabulary, and physical target
faults remain distinct from simulator/adapter failures. A future inbound
Platform-master/DMA port is an explicit ADR-0002 deferral, not a second Hart path.
[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) defines
Platform-input admission, the Machine's normal architectural grants and its
control-only wait-state re-evaluation grants at Hart/profile-provided boundaries,
scheduler accounting, and non-lossy fact ordering that this record deliberately
bounds; Hart/profile architectural decisions remain with the Hart.

## Decision

### 1. Vocabulary and dependency direction

The terms in this ADR have semantic meanings independent of any particular Rust
module or public API:

- **Hart** is the single architectural engine. It owns architectural state,
  instruction semantics, privilege, traps, address translation, retirement, and
  per-Hart architectural reservation state under the accepted
  contracts ADR-0001 and ADR-0002.
- **Platform** is the physical world visible to the Hart. It owns physical
  address routing, memory and device targets, host-facing device behavior,
  interrupt sources and wiring endpoints, and platform events. It never owns
  RISC-V instruction semantics or virtual-address translation.
- **Machine** is the composition and lifecycle boundary for one Platform and one
  or more Harts. It owns their association, port connections, coherent access to
  the composed state, and lifecycle transitions. Cardinality N=1 is the current
  ISS baseline, not a permanent structural limit. It is not a user-interface or
  run-policy object.
- **Runner** is the application run-control boundary. It owns image-loading
  orchestration, run options, outer limits, observer demand and delivery, stop
  handling, classification and presentation of Machine-returned facts, inspection/
  report assembly, and the ruscv-sim terminal-result taxonomy. It never implements
  an instruction and need not own the outer execution thread in every hosting mode.
- **Frontend** is the CLI, library-facing application layer, debugger protocol,
  or other presentation/control entry point. It translates user or automation
  requests and presents results; it does not reach through the Runner to mutate
  Hart or Platform internals.

The required direction is:

```text
Frontend  ->  Runner  ->  Machine  ->  { Hart, Platform }
                                  Hart  ->  PhysicalAccess (semantic port)
                                  Platform -> PhysicalAccess implementation
                                  Platform -> devices / host services / event sources
```

The arrow from Hart to `PhysicalAccess` means that Hart semantics issue physical
transactions through the contract; it does not mean that Hart depends on a
concrete bus or device. The Platform supplies the implementation behind that
port. Machine connects each Hart to that Platform. Platform events flow back
through Machine as semantic facts, never as a direct dependency from a device to a
CLI or Runner policy.

Two hosting modes use the same Hart/Platform semantics:

- **Runner-driven** ISS and native VP execution: the Runner owns the ruscv-sim
  request loop and asks the Machine for a step or budgeted quantum.
- **External-kernel-driven** SystemC, HDL, or other co-simulation hosting: an
  external kernel owns the outer execution thread and grants or callbacks into the
  Machine. The Runner remains the ruscv-sim adapter for control, observation, and
  terminal taxonomy; it need not be the thread that calls `sc_start` or an HDL
  simulator loop.

The composition boundary may connect additional defined ports—such as interrupt
lines, observation delivery, and time/deadline information—without changing this
direction. Machine owns the association of any time/scheduling service with the
Harts and Platform. A scheduler, when present, is Machine-associated for native
hosting and cannot bypass ruscv-sim terminal taxonomy; in external-kernel hosting
it does not own the outer kernel thread. The complete invocation and return rule
is in §3. [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) defines
only Platform-input admission, Machine grants, scheduler accounting, and
non-lossy fact ordering, including the control-only wait-state re-evaluation
exchange that does not itself constitute a Hart turn. A port is a contract, not a
commitment to a Rust trait,
callback, channel, or transport representation.

| Concern | Primary owner | Boundary rule |
| --- | --- | --- |
| CLI/API/debug protocol and presentation | Frontend | Converts requests/results; does not own machine state or instruction semantics. |
| Image parsing and load-image description | ELF/image loader, invoked by Runner | Parses and validates the file and describes segments/metadata; does not mutate a Machine or translate a guest virtual address. |
| Image installation and placement | Machine coordinates; Platform writes | Machine installs the loader's `LoadImage` metadata; Platform performs physical writes, target checks, and routing; Hart is not involved. |
| Run configuration and outer control | Runner | Chooses the run configuration, limits, observer sinks, and requested control operation; does not inspect concrete devices directly. |
| Hart + Platform composition | Machine | Creates or obtains the configured parts, connects their ports, and exposes the composed lifecycle. |
| Architectural execution | Hart | Owns fetch/decode/execute, translation, traps, retirement, and Hart observations. |
| Physical map and targets | Platform | Routes physical requests to RAM/ROM/MMIO or an external target and reports platform events. |
| Device behavior and host interaction | Platform and its devices | Implements UART, HTIF/tohost, interrupt sources, and other target-local behavior; does not decide the application run result. |
| Control-boundary facts | Machine returns them; Hart and Platform produce them | Always present: progress, time/budget consumption, causal Platform events, and unclassified co-incident control facts. |
| Observer facts | Hart for architectural records; Platform for platform facts | Optional and subscriber-gated. Hart materializes ADR-0001 records only when observation is enabled; Platform emits platform events. Runner delivers/classifies them. |
| Run-level result | Runner | Selects presentation from non-lossy Machine facts and captures the requested inspection; Frontend formats it. |

No layer below the Runner may depend on `src/main.rs`, CLI flags, a concrete
`ExecutionResult`, or presentation text. No Hart implementation may depend on
ELF parsing, CLI policy, concrete UART/HTIF types, SystemC/TLM mechanics, or a
specific Runner. Current source and test evidence is pointed to in §10 without
claiming that the roles have already been separated in code.

### 2. Machine composition boundary

A Machine represents one composed execution context: one Platform plus one or
more Harts that share that Platform. It is not a second architectural engine or a
second instruction dispatcher. Cardinality N=1 is the current ISS baseline. A
future VP may attach additional Harts to the same Platform; shared RAM, interrupt
controllers, and `mtime` remain Platform state. [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)
§§10–11 define canonical same-time fact and shared-effect ordering. Scheduling
algorithms, fairness and coherence mechanisms remain outside this record; the
ordering requirement must not be mistaken for a prescribed scheduler.

At composition time, the Machine is responsible for:

1. establishing one or more Hart instances using the selected architectural
   profile, with N=1 as the baseline;
2. establishing one Platform instance and its configured physical targets;
3. establishing each Hart's `PhysicalAccess` connection to that Platform;
4. connecting interrupt inputs, optional observation paths, and any defined time
   or deadline ports without making a Hart aware of their concrete producers;
5. connecting device outputs to Platform event collection and host services; and
6. making the composed state available through a coherent lifecycle/inspection
   boundary.

The Machine may be created or selected by a Runner configuration, but the Runner
does not construct a second core, reach into a device, or attach a special
memory path for one product form. The Machine owns composition wiring; the Runner
supplies observation demand, external observer sinks, and run policy at that
boundary. When observation is enabled, Hart observers receive the immutable
`CommitRecord` and `TrapRecord` facts defined by ADR-0001; Platform observers
receive normalized platform events. Neither observer type may execute a callback
in the middle of an architectural transition. Disabled observation requires no
per-instruction record allocation or Runner callback.

The Machine is therefore the only owner of the association between these Harts
and this Platform. A library convenience wrapper, debugger target, native bus,
external-kernel adapter, or future TLM adapter may wrap the Machine, but it must
not create an independent architectural loop.

### 3. Lifecycle and ownership

The lifecycle is semantic rather than an API prescription. A normal run has the
following phases:

```text
construct/configure -> install image -> reset -> run/control -> inspect -> teardown
```

#### Construction and configuration

The Machine composition root establishes the Hart, Platform, device instances,
physical-access connection, interrupt/event connections, and observer wiring.
The Hart owns the meaning of its architectural reset state. The Platform owns the
meaning of reset for each target/device. The Machine invokes and orders those
resets so that the composition presents one coherent starting point. The Runner
owns run options and creates/configures observer sinks, but does not own device
internals.

Static configuration includes the selected architectural profile, platform
capabilities, target topology, and any address-map choice supplied by the
configuration. These are preserved across a reset. This ADR does not select any
concrete profile, topology, address map, backend, constructor, ownership model,
or lifetime representation.

#### Image installation and placement

Installing an image is separate from resetting a running Machine. The Runner
obtains a load-image description from the ELF/image loader and asks the Machine
to install it. The Machine owns the placement operation as part of its
composition lifecycle; the Platform owns the physical writes, target checks, and
routing that make placement visible. The Hart is not involved in host-side image
installation and must not execute synthetic stores for it.

An installed image establishes the entry metadata and the initial contents against
which a fresh run is defined. Replacing an image or changing composition is a
separate lifecycle operation, not an implicit side effect of a Hart step. The
concrete operation used to replace it—reconfigure, rebuild, or another mechanism—
is intentionally not selected here. Image installation requires lifecycle
quiescence (`DrainComplete`) as defined by [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md),
not merely the run-level `NoProgress` fact; it is illegal while a step or quantum
is in flight.

#### Reset

Machine reset is a coordinated semantic boundary. Unless a caller explicitly
requests a new composition or image installation, reset must:

- **preserve** static Machine configuration, the Hart/Platform topology, the
  installed image description and image-owned initial contents, and the
  observer connection topology;
- **restore** the Hart to the selected profile's reset state and configured entry
  point, including architectural privilege/CSR state and the architectural PC;
- **clear or restore** Hart transient state that must not leak between runs,
  including translation caches, reservations, pending trap/interrupt sampling
  state, and other profile-defined execution state;
- **clear or restore** Platform dynamic state, including device FIFOs/register
  state, pending/claimed interrupt state, pending host-exit state, and queued
  platform events, according to each device's reset semantics;
- **restore** image-owned mutable storage (including zero-filled portions of load
  segments) to the installed initial image when the lifecycle promises a fresh
  rerun; a backend that cannot do so must not silently advertise a fresh reset
  over stale state; and
- **leave** observer sinks connected while resetting per-run counters or
  sequence state in the Runner as an observation concern.

Reset does not change an address map, perform virtual-to-physical translation,
reparse an ELF file, or report a run result. Exact Hart reset values and exact
device reset behavior follow the applicable architectural/device contracts; the
semantic requirement is that no prior run's dynamic state is accidentally used as
the initial state of the next run. Reset after simulator failure still requires
`DrainComplete`; it cannot clear an unresolved transaction or authorize late
writes into a fresh image. [ADR-0004 §12.2](0004-interrupt-time-scheduling-and-stop-boundaries.md#122-quiesce-and-drain)
defines the adapter evidence required before drain can complete after unknown
completion, and distinguishes safe lifecycle mutation from a trustworthy prior
run state. No force-reset bypass is implied here.

#### Quiesce

Mutating control operations require a coherent lifecycle-quiescent Machine
(`DrainComplete` under [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)).
This lifecycle acknowledgment is distinct from the run-level `NoProgress` fact:
a Machine may have no future work without granting mutation, and a completed
quiesce/drain may leave Harts conceptually Runnable while new turns are held.
While a Hart step or budgeted quantum is in flight, the following are illegal:

- image installation or replacement;
- reset;
- debugger mutation of architectural or Platform state, including register or
  memory writes and instruction-patching breakpoint insertion;
- composition mutation (adding, removing, or rewiring Harts, devices, or ports);
- teardown; and
- future drain/checkpoint/restore when those capabilities exist.

Quiesce means that no architectural transition is in progress, already completed
outcomes remain valid, and no new Platform run events are emitted for the
in-flight quantum. The Machine enters `QuiesceRequested` when an effective request
stops new work, and reports `DrainComplete` only after all started work and
observation delivery have drained; an unknown completion is reported as a failure
instead and does not grant lifecycle mutation.
Future checkpoint/restore additionally requires drain and invalidation of stale
DMI or translated state; those mechanisms are not specified here. This ADR does
not prescribe APIs, drain algorithms, or checkpoint formats.

#### Run, stop, and teardown

**Control-boundary rule.** The Runner owns the ruscv-sim terminal taxonomy and
presentation policy. It need not own the outer execution thread.

In Runner-driven hosting, the Runner asks the Machine for one Hart step or a
budgeted quantum. The Machine alone invokes the Harts, or invokes its
Machine-associated scheduler to operate those Harts against that Machine's
Platform. In external-kernel-driven hosting, the external kernel grants time or
invokes the Machine; the Runner still classifies returned facts into ruscv-sim
results and must not let kernel `sc_stop`, HDL finish, or an unclassified process
abort replace that taxonomy.

The Machine/scheduler always returns a non-lossy, unclassified set of
co-incident control-boundary facts. That control plane includes, as applicable:
progress accounting, consumed modeled time or delay, causal Platform events, next
deadline or pending-event information, and every control-boundary fact that became
visible at the return (for example completed trap entry, successful Platform exit,
external debugger/protocol halt request, execution-limit exhaustion, observer
failure after a completed outcome, or simulator failure). The Machine does not
apply Platform-exit, execution-limit, debugger-stop, or other Runner terminal
policy and does not collapse those facts into a single presented reason.

Observation is a separate, subscriber-gated plane. When observation is disabled,
a quantum may complete without allocating, serializing, or delivering a
per-instruction `CommitRecord` or `TrapRecord` and without a per-instruction
Runner callback. When observation is enabled, interpreted and block execution
must still make available precise, ordered, non-speculative, non-reentrant Hart
records as required by ADR-0001. A quantum is not a Machine-owned stop-policy
operation. [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) defines
Platform-input admission, normal Machine grants and control-only wait-state
re-evaluation grants at Hart/profile-provided architectural boundaries,
virtual-time/budget accounting, quantum size, and non-lossy fact ordering only; it
does not own Hart interrupt eligibility,
masking/delegation, architectural priority, trap/debug/WFI transitions, ISA
counter deltas, or ruscv-sim terminal taxonomy.

A Runner stop request, external debugger/protocol halt, guest architectural
breakpoint trap, future RISC-V Debug Mode halt, limit, Platform exit, Hart trap,
or simulator failure must remain distinguishable. Stop requests are handled at a
coherent architectural boundary; an asynchronous request may shorten the next
quantum but must not unretire a completed instruction. [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) admits inputs and
coordinates the grant/accounting boundary only. The Hart/profile decides which
architectural transition occurs at that boundary; the Machine returns all
co-incident facts for Runner presentation.

At teardown the Runner stops accepting ruscv-sim control, completes or reports
observer handling according to its run policy, and releases its run-level sinks.
The Machine first reaches lifecycle `DrainComplete`, then disconnects or
releases the Harts, Platform, device, host-service, and event resources it owns.
The Platform must not emit new run events after the Machine has completed teardown. Whether a
host transport needs an adapter-specific shutdown sequence is an implementation
detail, not a new ownership boundary.

### 4. ELF parsing, image placement, and address meaning

The ELF/image loader and the Machine/Platform have separate responsibilities.
The loader produces a `LoadImage` metadata description containing segments,
zero-fill, entry, and signature/tohost metadata. Runner orchestrates image
loading; Machine coordinates installation; Platform performs physical writes and
routing. Architecture principles state the
same accepted metadata/installation split. Host-side placement is not a Hart
instruction or execution-time virtual-to-physical translation.

| Operation | Owner | Semantic result |
| --- | --- | --- |
| Validate ELF identity and supported input | ELF/image loader | Accept/reject the input according to the selected loader profile. |
| Read PT_LOAD contents and represent zero-fill | ELF/image loader | Produce a load-image description containing guest segment address/permission metadata and bytes, without mutating runtime state. |
| Discover entry, `.signature`, and `.tohost`/`tohost` symbol metadata | ELF/image loader | Preserve metadata for composition and later inspection/event setup. |
| Select how an image is installed in the configured Machine | Runner configuration plus Machine | Apply an image-placement policy without changing Hart semantics. |
| Write bytes to physical targets and enforce the physical map | Platform through its physical-placement boundary | Make the installed image visible in the Platform address space or report a placement failure. |
| Translate a guest virtual address during execution | Hart/MMU | Apply the architectural translation rules and issue a physical transaction through ADR-0002's port. |

The loader's current flattened buffer is an implementation convenience: it stores
segments relative to the lowest load address and returns the original entry and
metadata. A future load-image description may preserve more information, but its
semantic boundary remains the same.

An image-base offset or other storage adaptation is **not** virtual-to-physical
translation. It may describe how file/image addresses correspond to storage
locations in a flat backend, and it may be needed to reproduce the current public
ELF flow. It must not modify the Hart's virtual address, bypass page-table or
profile translation, turn a host offset into a guest mapping, or make the Platform
perform Hart permission checks. If a configured profile uses identity mapping,
that is an architectural/platform configuration and not evidence that the loader
performed translation.

The image entry point remains guest architectural metadata. The Machine must
establish a starting Hart PC consistent with the configured image-placement and
addressing contract; an internal storage offset cannot be mistaken for a
replacement entry address. Segment permissions and any `p_vaddr`/`p_paddr`
interpretation are likewise image/platform policy, not a new Hart API decision.

### 5. Hart outcomes and observation ownership

The Hart boundary is the one defined by ADR-0001 and is consumed without
redefinition here:

- `InstructionRetired` means one instruction completed its architectural effects;
  a Hart-owned `CommitRecord` is materialized only when observation is enabled;
- `TrapEntered` means architectural trap entry completed and no instruction
  retired in that step; a `TrapRecord` is materialized only when observation is
  enabled; and
- `SimulatorFailure` means architectural completion was not possible and no
  fabricated commit or trap is emitted.

Under the §3 control-boundary rule, the Machine invokes Harts only against its
composed Platform and always returns control-boundary facts. Optional observation
records, when subscribed, originate from those same Hart transitions. The Runner
consumes the facts and must not recreate them by comparing register snapshots,
re-fetching opcodes, interpreting generic memory errors, or polling a second
execution loop; current `load_and_run` snapshot/re-fetch logging is
compatibility-era behavior, not the target observation ownership.

ADR-0002 is consumed at the Machine/Platform connection:

- all Hart physical fetches, data accesses, atomics, and page-table walks use the
  one `PhysicalAccess` contract;
- the Platform routes physical addresses and returns raw bytes or normalized
  physical/target failures; it does not sign-extend loads, perform virtual
  translation, or enter traps;
- the Hart maps a valid physical target fault to the architectural access-fault
  outcome using the original access kind, while malformed/host/adapter failures
  remain simulator failures; and
- atomic operation envelopes and reservation visibility remain below the
  composition boundary without moving Hart reservation ownership into a device.

A TLM/native bus, flat memory, or external model can implement the Platform side
of this connection. It is not an alternate Hart execution path.

### 6. Platform events and successful host exit

Platform events originate in Platform-owned targets and event sources. Examples
include:

- a successful write to an HTIF/`tohost` endpoint that represents a host-exit
  request;
- UART output or input availability and device-generated interrupt assertions;
- CLINT/PLIC or other device state transitions; and
- future device, external-model, or scheduler events.

A device owns its local side effects and reports a semantic event to its Platform.
The Platform normalizes and retains event provenance; the Machine associates
Platform events with the composed run; and the Runner decides whether an event is
a terminal run condition and how it is represented in the result. A device or
Platform must not call `std::process::exit`, construct a CLI result, or apply
Runner stop priority. A debugger request is an external control event, not a
Platform event.

A successful guest write to HTIF/`tohost` has an explicit ordering guarantee:

1. The Hart issues the physical write through `PhysicalAccess` and the Platform
   completes the target/device transaction.
2. The Platform may create a host-exit event as a consequence of that successful
   write, but the event is held as a run observation until the current Hart step
   reaches its boundary.
3. The Hart completes the instruction as `InstructionRetired`. Observation, when
   enabled, materializes the corresponding commit facts as required by ADR-0001.
   A successful platform write does not turn the writing instruction into a trap
   or an unretired instruction.
4. The Machine forwards the completed control-boundary facts and the causal
   Platform event without classifying them. Only then may the Runner report
   Platform exit as the outer terminal result.

If the physical write fails, no successful-exit event is reported. The Hart
receives the ADR-0002 result and produces the corresponding architectural trap
(or simulator failure for an adapter/host failure); the Runner must not infer an
exit from a failed write. This ordering also applies when a compatibility backend
uses a callback internally: callback delivery may be an implementation detail,
but outer exit visibility cannot precede completed Hart retirement.

The Platform may expose an exit event carrying a decoded exit code and raw/device
context. Whether decoding is implemented in the device, a Platform adapter, or
another lower layer is not selected here; the semantic owner of host interaction
is Platform, and the semantic owner of terminating the run is Runner.

### 7. Runner result, limits, and inspection

The Runner owns a run-level result assembled from facts supplied by the Machine.
The Machine/scheduler returns unclassified co-incident facts; later policy in the
Runner, or the Runner adapter in external-kernel hosting, selects a primary
presented reason without discarding the remaining facts. Names such as
"execution limit" in the result are Runner classifications of reported facts
(for example steps consumed reaching a bound), not Machine policy. The result is
conceptually a record with distinct dimensions, not a requirement to expose a
particular enum or struct:

- terminal reason category, preserving architectural trap, Platform exit,
  external debugger/protocol halt, guest breakpoint trap, future Debug Mode halt,
  execution limit, scheduler/time stop, observer/reporting failure, and simulator
  failure as distinguishable causes;
- guest/platform exit code where one exists;
- completed-step/instruction-cycle accounting and, when enabled by later
  contracts, consumed virtual time or deadline information;
- final coherent Machine inspection (Hart architectural state plus requested
  Platform/device inspection); and
- optional image metadata and post-run artifacts such as signature address/data,
  commit/trace diagnostics, and failure context.

The Runner decides when to take the final inspection and how to include partial
state on a failure. The Machine owns the coherent inspection boundary: a
register, memory, device, or Platform read requested by a Runner or debugger
must go through the appropriate composed control/inspection path rather than
reaching into a concrete `SimpleMemory`, UART, or bus. A debug register write,
memory write, continue, single-step, or stop request is similarly routed through
Machine control; it must not synthesize a retirement record or bypass Platform
routing. The debugger protocol and breakpoint/watchpoint managers remain
Frontend/control adapters, while Runner owns the resulting run decision.

Signature extraction is a host-side inspection operation. The ELF loader supplies
signature metadata; the Machine records the installed image correspondence; and
the Runner reads the post-run bytes through the composed inspection path and
places them in the run result. Signature extraction does not execute a guest
load, invoke Hart virtual translation, or increment the run count. If the image
has no signature metadata, the result has no signature artifact; a zero-length
region is an empty artifact. The byte order and address meaning required for the
current CLI are compatibility constraints in §9, not a new serialization or Rust
API decision.

Limits are Runner-owned outer controls. The Runner may stop after a configured
number of completed Hart steps, a deadline, or another bound and reports a limit
rather than a Hart trap. The exact meaning of a cycle versus an instruction,
physical delay consumption, virtual-time advancement, deadline sampling, and
whether a limit wins against another event are defined by
[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md).
The current CLI instruction-count behavior is nevertheless preserved as a
compatibility constraint while these decisions are made.

### 8. Standalone ISS and future VP configurations

The standalone ISS and future VP are configurations of the same boundaries:

| Product form | Hosting and Runner role | Machine/Hart/Platform composition |
| --- | --- | --- |
| Standalone ISS | Runner-driven ELF-oriented run control, N=1 limit, optional commit log/debug inspection, and current host-exit compatibility | One Hart, one minimal native/flat Platform implementing PhysicalAccess, and only the platform services required by the current CLI. |
| Native VP | Same ruscv-sim Runner taxonomy with richer event/time control | The same Hart implementation, cardinality one or more, connected to a composed Platform containing additional devices, interrupt sources, and/or a native physical transport. |
| Externally hosted VP / co-simulation | External kernel owns the outer thread; Runner is the ruscv-sim adapter for control, observation, and terminal results | The same Hart/Platform semantics behind a SystemC, HDL, or other co-simulation host. TLM/DMI remain adapters, not a second ISA engine. |

A VP scheduler, virtual-time source, external model, or TLM adapter changes the
scheduling/budget strategy used under §3 and how the Platform implements
`PhysicalAccess`; it does not create alternate instruction semantics. Native
scheduling is Machine-associated and cannot bypass ruscv-sim terminal taxonomy.
External-kernel hosting does not move ISA semantics, physical routing, or result
taxonomy into the kernel. Canonical multi-Hart fact/shared-effect ordering follows
ADR-0004 §§10–11; concrete scheduling, shared-memory coherence and transport
mechanisms remain deferred.

`RiscVSimulator` may remain a public convenience/library facade for a flat
single-Hart configuration, but it must use the same Runner/Machine/Hart semantics
and must not become an independent execution loop. Compatibility adapters,
deprecation, or replacement are not selected here.

### 9. Compatibility constraints for the current product

These are the observable invariants required by this ADR for later
implementation; they do not freeze target internals, address maps, buses, Rust
APIs, or transport.
This ADR changes no behavior; see the current implementation inventory
for current wiring and test status.

#### CLI and ELF

`ruscv-sim run <ELF_FILE>` retains `--max-cycles`, hexadecimal-or-decimal
`--tohost`, `--verbose`, and optional Spike-compatible `--log-commits`. The
current loader accepts RV64 ELF64 little-endian input, loads PT_LOAD bytes and
zero-fill, preserves the entry point, and discovers `.signature` and `.tohost`
metadata or a `tohost` symbol. Public `load_and_run` keeps tohost precedence as
CLI override, ELF-discovered address, then fixed `0x4000_8000`; the frontend
continues to report exit code, completed cycles, final PC, timeout/error status,
and optional signature data, with input and execution errors distinguishable.

#### UART, HTIF/tohost, and exit ordering

The public path retains UART16550-compatible byte MMIO at `0x1000_0000`,
transmitted-byte callback output, and rejection of multi-byte register accesses.
The fixed HTIF endpoint at `0x4000_8000` retains dword/callback exit behavior;
selected ELF/CLI tohost storage is polled after each successful instruction,
supports standard and supported high-bit encodings, and clears a recognized
selected-address signal (the fixed callback endpoint has no backing value to
clear). A successful HTIF/tohost write retires before the outer result reports
Platform exit, as required by §6.

#### Signatures, limits, and public surfaces

A discovered `.signature` region remains a host-side post-run artifact at its
reported address/metadata: absent is absent output and zero-sized is empty,
without a guest load or Hart-state change. The default maximum remains
`10_000_000`; a successful `RiscvCore::step` increments the count, an error does
not, tohost is checked after success, and zero performs no steps before timeout.
The library wrapper retains this configured/default limit concept. `load_and_run`,
`RiscVSimulator`, `SystemBus`, `ExecutionResult`, and existing helper names remain
available until an accepted replacement contract says otherwise; concrete layouts,
constructors, and migration remain outside this ADR.

### 10. Current source and test pointer

For as-is wiring and the full source/test inventory, see the current
implementation inventory. The ownership split is evidenced
by [`src/executor.rs`](../../../src/executor.rs), [`src/main.rs`](../../../src/main.rs),
[`src/elf.rs`](../../../src/elf.rs), and [`src/core/mod.rs`](../../../src/core/mod.rs);
focused tests cited there remain regression evidence, not proof of end-to-end VP
integration.

## Relationship to ADR-0001

ADR-0001 is **Accepted** and is consumed here as the Hart outcome and
observation contract; this ADR does not redefine its retirement/trap decisions.
Runner consumes always-present control facts and, when subscribed,
optional `CommitRecord`/`TrapRecord` materialization of `InstructionRetired`,
`TrapEntered`, and `SimulatorFailure`. Machine supplies the one-or-more-Hart
composition around one Platform. Platform exit, external debugger/protocol halt,
guest breakpoint traps, future Debug Mode, limits, and scheduler/time events
remain distinct. The §6 HTIF ordering follows ADR-0001's retire-before-event rule.

## Relationship to ADR-0002

ADR-0002 is **Accepted** and is consumed here as the physical transaction
boundary; this ADR does not replace its raw-byte, fault, atomicity, or delay
semantics. Machine connects Hart `PhysicalAccess` to a Platform: Platform owns
routing/target faults, while Hart owns translation, architectural checks, load
interpretation, trap mapping, and retirement. Native, `SystemBus`, TLM, DMI, and
external models are Platform implementations, not alternate ISA engines. Image
installation is host-side Machine work without a Hart load/commit; page walks use
the same port.

## Boundary with [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)

[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) owns detailed
Platform-input admission, Machine grants, scheduler accounting, and fact-order
semantics only. This ADR fixes ownership and causal boundaries; it does not
assign Hart architectural predicates or transitions to that decision, assign
ruscv-sim terminal taxonomy to it, freeze a scheduler algorithm, or require the
Runner to own every outer execution thread:

| Concern left to [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | Boundary fixed by this ADR |
| --- | --- |
| Platform-input admission, the normal Machine grant, and the control-only wait-state re-evaluation grant at a Hart/profile-provided architectural boundary | Hart/profile owns interrupt eligibility, masking, delegation, architectural priority, and the resulting trap/debug/WFI transition; Machine only admits inputs and offers the boundary exchange, without deciding wake/state or architectural behavior. |
| Cost, delay, time units, advancement, and budget facts | Runner owns ruscv-sim limits; Machine/scheduler or the external kernel reports facts; [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) defines scheduler accounting without writing ISA counters. |
| Quantum, batching, hosting exchange, and event-loop strategy | Native scheduling is Machine-associated under §3; external kernels may own the outer thread; both return unclassified facts and cannot bypass ruscv-sim terminal taxonomy. |
| Simultaneous trap/exit/debug/limit/time/failure facts and presentation | Machine returns non-lossy co-incident facts; Runner selects presentation later; no framework layer supplies Hart architectural priority. |
| Asynchronous interruption and resumability | External protocol halt reaches Runner/Machine; it is not a Hart trap, Debug Mode entry, or device exit. |

[ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) may refine
input admission, grants, scheduler accounting, hosting exchange, and fact order
without moving Hart semantics, Platform physical ownership, or ruscv-sim terminal
taxonomy, and without changing successful tohost retirement ordering. The
selected Hart/profile remains the source of architectural eligibility, masking,
delegation, priority, trap/debug/WFI transitions, and ISA-visible counter deltas.
This is a bounded deferral, not an unresolved ownership question.

## Alternatives considered

| Alternative | Decision |
| --- | --- |
| Keep `load_and_run` as machine, runner, and platform | Rejected: it fuses placement, device construction, Hart invocation, stop policy, observers, and result formatting, with no clear Machine lifecycle. |
| Let Platform own Hart and the run loop | Rejected: it couples ISA semantics to devices/timing; Machine composes Harts/Platform while Runner owns ruscv-sim terminal taxonomy. |
| Require the Runner to own every outer execution thread | Rejected: SystemC/HDL co-simulation hosts the outer kernel; the Runner remains the ruscv-sim adapter rather than the unique thread owner. |
| Freeze Machine cardinality at one Hart | Rejected: N=1 is the ISS baseline; shared Platform state requires one Platform plus one or more Harts. |
| Return only a classified stop reason from the scheduler | Rejected: co-incident facts would be lost; Machine returns unclassified facts and policy selects presentation later. |
| Maintain separate ISS and VP engines | Rejected: traps, retirement, MMU, and device effects would drift; one Hart implementation is required. |
| Let the loader write directly to a concrete bus | Rejected: it couples parsing to an address map and confuses storage offsets with translation; Runner obtains loader metadata and requests Machine installation, while Platform performs physical writes and routing. |
| Use one undifferentiated status stream | Rejected: causes have different ownership/recovery; Runner aggregates while preserving categories and causal facts. |
| Make observers/debuggers direct Hart peers | Rejected: callbacks risk partial state, re-entry, bypassed routing, and false commits; completed outcomes remain the boundary. |

## Consequences

### Benefits

- One Hart implementation serves ISS and VP; Machine owns one-Platform plus N-Hart composition/lifecycle; Runner classifies non-lossy facts without conflating terminal causes.
- Runner-driven and external-kernel-driven hosting preserve the same Hart/Platform semantics.
- Replaceable Platform backends preserve PhysicalAccess while image storage, translation, signatures, and successful tohost retirement remain distinct.

### Costs and risks

- The explicit composition root needs coordination beyond the monolithic executor and compatibility adapters for existing wrappers/logs.
- Platform reset/event implementations must preserve provenance, distinguish target from host failures, and restore initial image/device state rather than stale state.
- Inspection and observers need safe boundaries and must not reintroduce snapshots or opcode re-fetch.

## Compatibility and migration impact

This documentation-only ADR changes no simulator behavior, public API, CLI output,
tests, or serialization; source/tests remain authoritative and the target Machine,
Platform, and Runner boundaries are not claimed to be integrated. Later work must
preserve §9's CLI/ELF, tohost, UART, signature, cycle-limit, result, and named
surface invariants; decomposition, adapters, API evolution, and migration remain
implementation work.

## Later verification when implemented

These are implementation evidence for a later implementation:

- **Engine/lifecycle:** verify one Hart implementation serves ISS/VP, N=1 remains
  the baseline, construction/reset/image/teardown require quiesce, and both hosting
  modes preserve Hart/Platform semantics.
- **Placement/observation:** verify metadata installation through Machine/Platform
  without translation; disabled observation allocates no per-instruction records;
  enabled observation remains precise, ordered, and non-reentrant.
- **Physical/events:** verify ADR-0002 parity and successful tohost exit only after
  retirement, with failed writes producing no successful exit.
- **Result/compatibility:** verify distinct terminal categories, coherent inspection,
  host-side signatures, current CLI behavior, and project ELF tests.
- **Interrupt, time, and stop-event decision:** separately verify interrupt,
  timing/delay, and stop arbitration once its technical contract is defined;
  verify the Machine scheduler's §3 boundary independently.

## 2026-10-28 amendment: program-buffer composition

The owner approved the Program-buffer Debug Execution contract's D1–D9 scope on 2026-10-28. The Machine composes the DM command/buffer state with its existing Hart and Platform. The DM owns its words, data/autoexec state, busy/error state and persistent requests. The Hart owns debug instruction semantics and effects. The Machine admits DMI and grants debug work at coherent boundaries; the transport only carries DMI.

A DM-supplied instruction follows ADR-0002's narrow program-buffer source exception. Debug data/atomic/page-table accesses remain Hart-initiated physical transactions. No DM-originated Platform port, alternate RAM view, or second architectural loop is added.

Started debug work participates in existing lifecycle admission and completion receipts. A reset or teardown must not mistake an in-flight command access for drain. DM state cannot clear Machine uncertainty, and a completed late callback is not adapter proof. Stop further grants before reset, preserve completed effects until the selected reset semantics apply, and retain pending request ownership across Hart reconstruction.

Do not hold the DM lock across Hart execution or physical callbacks. Command progress must not depend on another socket request when admitted work can advance. Completion/error and Platform effects return through the Machine with debug provenance; the Runner retains terminal classification and must not invent guest retirement to deliver them.

The selected profile bounds commands and defines resume, abort and reset behavior. Public CLI/result shape remains unchanged. This amendment defines no FFI, SystemC, DMI cache, new master or multi-Hart protocol.

## 2026-10-30 amendment: system bus access composition

The owner approved the System Bus Access Debug contract's D1–D10 scope on 2026-10-30. The Machine admits DM-originated system-bus transactions at coherent Hart boundaries while the Hart runs or is halted; admission never preempts an in-flight instruction, abstract command, or program-buffer execution. The Platform owns physical routing, raw-byte and width rules, target side effects, and target-fault reporting for the inbound path, exactly as for Hart-issued transactions. The DM owns the SBA register block, busy and sticky error state, and the read-on-access/autoincrement protocol. The transport only carries DMI.

The Hart is not involved: no fetch, translation, PMP, trap, retirement, or architectural register effect. No DM lock is held across a target access. Pending SBA work is admissible work and must not be mistaken for WFI or NoProgress, and must not cause an idle-time jump.

A reset request stops new SBA grants and drains or rejects in-flight work under the existing reset policy. Sticky SBA errors survive non-DM reset like other DM error state; DM reset clears SBA command and busy state. Unknown completion retains the existing quarantine semantics. Committed MMIO effects remain Platform effects with debug-operation provenance; the Runner retains terminal classification and must not invent guest retirement to deliver them.

The selected contract defines the register profile, error taxonomy, and tool verification. Public CLI and result shape remain unchanged. This amendment defines no DMA, coherence, watchpoint, additional-master, FFI, or SystemC protocol.

## 2026-11-03 amendment: ISA profile selection

The Selectable Zca Compressed-Instruction Profile contract's D1–D10 scope was approved on 2026-11-03 under the owner's delegation of planning authority. The Machine owns the selected ISA profile (`rv64ima` by default, or `rv64imac`) as composition configuration fixed for the Machine's lifetime and passes it to the Hart at construction. Frontends and the Runner forward an explicit selection only. They do not infer it from image metadata or interpret instruction length. The Hart owns every profile-dependent architectural rule (parcel fetch, decode, IALIGN, `misa`, `xepc`/`dpc` legality). The Platform and Debug Module remain profile-agnostic, except that the DM reports the Hart's `misa` and executes program-buffer parcels through the Hart.

The one approved public CLI addition is the `--isa` profile option; `ExecutionResult` keeps its shape. Reset restores the selected profile's reset state and never changes the profile. This amendment defines no FFI, SystemC, dynamic `misa`, multi-Hart or per-Hart heterogeneous profile.

## 2026-11-03 amendment: floating-point profiles

The Selectable F/D Floating-Point Profiles contract's D1–D12 scope was approved on 2026-11-03 under the owner's delegation of planning authority. The Machine-owned ISA profile set becomes exactly `rv64ima` (default), `rv64imac`, `rv64imafd` and `rv64imafdc`, still fixed for the Machine's lifetime and passed to the Hart at construction. The ISA profile selection amendment above otherwise applies unchanged: frontends and the Runner forward an explicit selection, the Hart owns every profile-dependent rule (now also FPR and `fcsr` state, `mstatus.FS`, rounding and FP legality), and the Platform remains profile-agnostic. FP loads and stores are ordinary ADR-0002 data transactions. The DM reaches FPRs and FP CSRs only through the Hart's abstract-register boundary.

`run --isa` accepts the two new values; `ExecutionResult` keeps its shape. Reset restores the selected profile's FP reset state. This amendment defines no FFI, dynamic `misa`, profile alias, default-profile change, multi-Hart or per-Hart heterogeneous profile.

## 2026-11-04 amendment: default profile

The RV64GC Default Profile contract's D1–D10 scope was approved on 2026-11-04 under the owner's delegation of planning authority. The Machine's default ISA profile becomes `rv64imafdc`; `rv64ima`, `rv64imac` and `rv64imafd` remain selectable by name with unchanged behavior. The earlier profile amendments otherwise apply unchanged: the Machine owns the selection, frontends and the Runner forward an explicit selection when given one, the Hart owns every profile-dependent rule, and the Platform and DM stay profile-agnostic.

Evidence whose expectations belong to one profile binds to it by explicit selection instead of relying on the default. This amendment defines no alias, dynamic `misa`, ELF inference, FFI or multi-Hart profile.

## Bounded deferrals and open questions

Only these remain for later contracts or implementation design:

1. Concrete Rust layouts, traits, callbacks, lifetimes, ownership, serialization,
   and wire formats.
2. Platform address map, device/host models, and native/TLM/SystemC APIs.
3. Platform-input admission, Machine normal-grant and control-only wait-state
   re-evaluation mechanics, `iss_tick`/virtual-time/delay/budget/idle accounting,
   safe async stop, event/fact order, quantum size, and hosting-exchange details
   belong to the
   interrupt, time, and stop-event decision. Hart/profile eligibility,
   masking/delegation, architectural priority, trap/debug/WFI transitions, and
   ISA-visible counter deltas remain outside that framework decision; all details
   remain bounded by §3 and must not freeze scheduler algorithms.
4. Profile-specific Hart/device reset values not owned by an accepted contract.
5. Image-placement storage/snapshot and signature representations, plus migration
   and deprecation of existing wrappers/components.
6. Multi-Hart scheduling/fairness, shared-device arbitration mechanisms,
   DMA/coherence, inbound Platform masters, checkpoint formats, and observation
   transport/buffering. Canonical fact and shared-effect ordering, including the
   semantic order preserved by observations, follows ADR-0004 §§10–11 and is not
   deferred; these mechanisms must preserve it.

The ownership split, two hosting modes, Machine cardinality, control/observation
split, unclassified facts, quiesce requirement, image-base distinction, HTIF
retirement ordering, and compatibility constraints are decisions, not open
questions. This ADR is **Accepted**; it has no superseding record. Implementation
verification remains separate.

## 2026-11-04 amendment: blocking TLM transport

The Blocking TLM and SystemC Transport contract's D1–D12 scope was approved on 2026-11-04 under the owner's delegation of planning authority. The Machine owns an additive transport selection: native (default, unchanged) or a TLM RAM target. The Platform's single guest-RAM slot serves every RAM user, the Hart routes, the DM inbound port, image placement and the host views, from the selected backend. It installs images, polls RAM-resident `tohost` and serves host views through the target's debug transport and owns transport reset; CLINT, PLIC, UART, the fixed HTIF endpoint and the test device stay native Platform devices, and the TLM selection requires the native Platform. A narrow C ABI with opaque handles, creator-thread affinity, synchronous non-reentrant callbacks and panic poisoning is a Runner-side hosting adapter: an external SystemC kernel may host the Machine through it, granting budgets and classifying results, and no `sc_stop`, TLM status or callback becomes a ruscv-sim terminal result. This amendment defines no DMI, non-blocking transport, multi-Hart or non-Linux FFI target.

## 2026-11-05 amendment: direct memory on the TLM route

The TLM Direct Memory Interface contract's D1–D14 scope was approved on 2026-11-05 under the owner's delegation of planning authority. The Machine owns an additive `dmi` composition selection that requires the TLM transport and defaults to off. The Platform's RAM slot owns its adapter's grant lifetime: it drops them before a transport reset, at an unknown completion and at teardown, and the target invalidates every registered adapter before freeing storage, which covers a composition being replaced. The quiesce and reset rules therefore hold with no pointer left in a Hart, MMU, TLB or decoder. This satisfies the drain and invalidation requirement above for reset; checkpoint/restore stays unspecified. The C ABI's non-reentrancy keeps one narrow exception: a target callback may call the direct-memory invalidation entry on the creator thread, because it touches only the handle's direct-memory registry and no run state. Every other ABI call from a callback is still rejected. This amendment defines no non-blocking transport, multi-Hart or non-Linux FFI target.

## 2026-11-06 amendment: quantum composition

The Quantum and Temporal Decoupling contract's D1–D14 scope was approved on 2026-11-06 under the owner's delegation of planning authority. The Machine owns an additive `quantum` composition selection that requires the TLM transport and defaults to off. The Platform owns the local offset with the rest of Platform time, in the same lock domain as the CLINT, so a device access can flush it and a fresh Platform cannot inherit it; the Hart stays unaware of it. Every public stopping point syncs, so a Runner, inspection, drain or reset never sees a non-zero offset, and no offset crosses a generation. The C ABI carries the selection additively in the target table. With a quantum selected, each sync that moves committed time and each idle jump ends the grant, so the external kernel's time stays the origin of the published offset for the whole grant. A mid-turn device ordering moves committed time without moving that origin, so the kernel's lag and the Platform's local offset differ inside such a turn, and only the published offset is the kernel-relative value; they agree again at the turn-end sync. The Runner-side hosting adapter still classifies results. This amendment defines no non-blocking transport, multi-Hart or non-Linux FFI target.

## 2026-11-07 amendment: suspending callbacks

The Non-blocking TLM Transport contract's D1–D11 scope was approved on 2026-11-07 under the owner's delegation of planning authority. A C ABI target table may declare that its target suspends host time; the table is copied at create and the declaration persists across reset. Such a target cannot be combined with a quantum, because host time passing inside a grant would stop the anchor from being the external clock for the whole grant. This narrows the 2026-11-04 amendment's "synchronous non-reentrant callbacks": a callback still returns before the ABI call that made it returns and still cannot re-enter the ABI, but a transaction callback flagged `may_suspend` may suspend the calling process of the external kernel and let host time pass, provided it resumes and returns on the creator thread. While it is suspended, the callback state stays set on that thread, so every other ABI entry, including destroy, is rejected as re-entrant, except the direct-memory invalidation entry. The host must therefore not stop its kernel, kill the suspended process or destroy the handle until the callback returns, and a refused destroy leaks the handle rather than freeing it under a live frame. Every other callback still must not wait. The Runner-side hosting adapter still classifies results, and no phase, TLM status or host stop becomes a ruscv-sim terminal result. This amendment defines no multi-Hart or non-Linux FFI target.

## 2026-11-07 amendment: device targets

The TLM-Modeled Devices contract's D1–D10 scope was approved on 2026-11-07 under the owner's delegation of planning authority. It narrows the 2026-11-04 amendment's sentence "CLINT, PLIC, UART, the fixed HTIF endpoint and the test device stay native Platform devices": the UART and HTIF windows become blocking device targets on the TLM route, answered in-tree by default, and only the UART window may be served by a target the external kernel supplies; CLINT, PLIC, the HTIF atomic envelope and the test device stay Platform code, and host HTIF service stays deferred. It also narrows the ownership table's row "Device behavior and host interaction | Platform and its devices | Implements UART, HTIF/tohost, interrupt sources, and other target-local behavior; does not decide the application run result": a device target is still one of the Platform's devices, and the Platform keeps physical routing, the window map, the pre-target width and category policy, the event queue, the reset order and the presented interrupt lines, but the UART window's register state may be supplied by a target outside the crate through the C ABI, and the HTIF window's plain dword read and write are in-tree device targets. It also narrows the sentence "The public path retains UART16550-compatible byte MMIO at `0x1000_0000`, transmitted-byte callback output, and rejection of multi-byte register accesses": the window, the byte-only rule and the multi-byte rejection are unchanged, and the transmitted byte is now reported by the selected device target and published by the Platform at one site, as a Platform event and to the host output callback, still before the store retires. The Machine owns the selection as composition configuration and the C ABI carries it additively, so a host target is chosen once per handle and is copied at attach; the Machine keeps admission and lifecycle. A fresh Platform is still built for every install, and a host target is reset at that point, so no device state crosses a generation. No device target owns `mtime`, `mtimecmp`, MSIP, MEIP, SEIP, the PLIC claim/complete state or the source-1 gateway, so Platform time and line authority do not move. The Runner-side hosting adapter still classifies results. This amendment defines no multi-Hart, no DMA, no §9 inbound master beyond the existing DM and no non-Linux FFI target.

## 2026-11-08 amendment: host HTIF service

The Host HTIF Service contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It narrows the 2026-11-07 amendment's sentences "only the UART window may be served by a target the external kernel supplies" and "host HTIF service stays deferred": the HTIF endpoint may also be served by a target the external kernel supplies, through the same window-indexed table, with one table per window. The in-tree endpoint remains the default and the reference. The Platform keeps the endpoint's routing, pre-target width and category policy, event queue, single sink and reset order; the Machine owns the selection as composition configuration and the C ABI carries it additively as one appended window code, so a host target is chosen once per handle and is copied at attach. A fresh Platform is built for every install and the selected host target is reset at that point, so no endpoint state crosses a generation. The host target cannot stop the run, choose the exit code or clear a signal: the guest store retires, the Platform publishes the value through the sink, and the Runner or external kernel classifies the exit from that value in §9's accepted write, retired store, then `PlatformExit` ordering. No device target owns `mtime`, `mtimecmp`, MSIP, MEIP, SEIP, the PLIC claim/complete state or the source-1 gateway, so Platform time and line authority do not move. The Runner-side hosting adapter still classifies results. This amendment defines no multi-Hart, no DMA, no §9 inbound master beyond the existing DM and no non-Linux FFI target.

## 2026-11-08 amendment: device delay annotation and event publication order

The Device Delay Annotation contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It changes no ownership, lifecycle or composition rule: the Platform keeps physical routing, the window map, the event queue, the single sink and the presented lines; a device target still owns only one window's register state and reports at most one event; and the Machine still owns admission, lifecycle and Platform time, now converting and consuming a device target's declared delay exactly as it converts and consumes the guest-RAM target's, so no target owns `mtime` or any other time quantity. It records one ordering correction that the source already has: the window's sink runs during the accepted access, before the store retires (`src/platform/bus.rs:576-580`), and the boundary then classifies the exit from that turn's events after the turn's delay is committed. This narrows the 2026-11-08 host-HTIF amendment's sentence "the guest store retires, the Platform publishes the value through the sink", whose order does not match the source; the accepted write, retired store, then `PlatformExit` classification sequence of §6 and ADR-0004 §9 keeps its causal order. This amendment defines no multi-Hart, no DMA, no §9 inbound master beyond the existing DM and no non-Linux FFI target.

## 2026-12-08 amendment: host interrupts and bidirectional devices

The Host Interrupts and Bidirectional Devices contract's D1–D4 scope was approved on 2026-12-08 under the owner's delegation of planning authority. The native Platform remains the sole owner of the PLIC (32 sources, IDs `1..=31`, contexts 0 and 1), its per-source level gateways, and the presented `MEIP`/`SEIP` lines: no host device target owns PLIC claim/complete state or overrides presented lines directly. Source `1` keeps the simulator-only level word at `0x4000_0000`, source `10` (`SYSTEM_BUS_PLIC_UART_SOURCE`) is wired to the in-tree `Uart16550` interrupt line whenever the UART window is in-tree (and left solely to host external-IRQ assertion when a host target serves `RUSCV_DEVICE_UART`), and every valid source `1..=31` accepts host level assertion and deassertion through Machine admission (`Machine::set_external_irq` and C ABI `ruscv_machine_set_external_irq`). Bidirectional host-to-guest console input stays under Machine admission: `Machine::receive_uart` and C ABI `ruscv_machine_uart_receive` deliver one byte to the in-tree UART RX FIFO (reconciling PLIC source `10`) or to a host-served UART target's `receive` callback; `Machine::write_fromhost`/`read_fromhost` and C ABI `ruscv_machine_htif_fromhost`/`ruscv_machine_htif_read_fromhost` access the installed image's RAM-resident `fromhost` doubleword through the selected RAM slot (keeping the fixed `0x4000_8000` eight-byte HTIF MMIO window unchanged). Every new C ABI entry is append-only with no struct-layout changes, enforces creator-thread affinity, non-reentrancy, panic poisoning, and non-terminal session admission, and resets cleanly on fresh Platform build so no interrupt level, RX byte, or `fromhost` value crosses a generation. Host-served CLINT/PLIC targets, device host-time suspension, multi-Hart, DMA, and non-Linux FFI targets remain deferred.

## 2026-12-08 amendment: OS boot RAM sizing, DTB handoff, and SiFive test finisher

The OS Boot (OpenSBI & Linux Shell) contract's D1–D4 scope was approved by the owner on 2026-12-08. It preserves Platform, Machine, and Runner ownership boundaries while adding the platform facilities required to boot OpenSBI and Linux with an `initramfs`:

1. **Configurable guest RAM size:** `MachineConfig::ram_size_override` (CLI `--ram-size <SIZE>`) lets the native Platform allocate a guest-RAM backing window larger than the loaded ELF's segment span (`>= image.memory_size()`), rejecting sizes smaller than the ELF span or overflowing address arithmetic as `MachineError::Placement`. When `None`, the historical `image.memory_size()` allocation is unchanged.
2. **Boot blobs and RISC-V boot register handoff:** `MachineConfig::boot_blobs` (physical address + byte payload, e.g. DTB, raw kernel payload, or `initrd`) are installed into the RAM slot on every fresh Platform build and reset, validated to stay inside the guest-RAM window without overlapping loaded ELF bytes unless explicitly permitted. `MachineConfig::boot_regs` (`a0` hart ID, `a1` DTB physical address) initializes `x10`/`x11` on install and `fresh_reset` while keeping `x0 = 0` and all other reset invariants unchanged.
3. **SiFive Test Finisher / syscon (`0x0010_0000`, size `0x1000`):** The native `SystemBus` maps a 4-byte-aligned SiFive test finisher (`sifive,test1`) at `SYSTEM_BUS_SYSCON_BASE = 0x0010_0000`. Reads return `0`. Writes decode `0x5555` (`FINISHER_PASS` -> `PlatformEvent::SysconPoweroff(0)`), `(code << 16) | 0x3333` (`FINISHER_FAIL` -> `PlatformEvent::SysconPoweroff(code_or_1)`), and `0x7777` (`FINISHER_RESET` -> `PlatformEvent::SysconReset`), classified at the Runner/CLI stop boundary alongside HTIF `tohost` without altering the fixed `0x4000_8000` HTIF window or any C ABI struct layout.
4. **UART 16550A console readiness:** The in-tree native Platform UART retains `FIFO_EN` (`0xC0`) in `IIR` whenever FIFO mode is enabled (including `NO_INT`), implements NS16550A `THRE` interrupt latching/clearing on `IIR` read and `MCR.LOOP` -> `MSR` loopback, and keeps `LSR.THRE | LSR.TEMT` ready across arbitrarily long host-published output streams while preserving `UartInspection::tx_fifo` semantics for existing lifecycle tests.

`virtio-mmio`, host-served CLINT/PLIC targets, device host-time suspension, multi-Hart, and C ABI struct changes remain excluded.

## 2026-12-08 amendment: VirtIO-MMIO block device (`virtio-blk`)

The VirtIO-MMIO Block Device (`virtio-blk`) contract's D1–D4 scope was approved by the owner on 2026-12-08. It narrows the OS Boot amendment's exclusion of `virtio-mmio` for block storage while preserving Platform, Machine, and Runner ownership boundaries:

1. **Optional VirtIO-MMIO v2 slot (`0x1000_1000`, size `0x1000`):** When `MachineConfig::virtio_blk` is configured (CLI `--disk <PATH>` with optional `--disk-ro`), the native `SystemBus` maps an in-tree VirtIO 1.2 modern (`version = 2`) block device (`DeviceID = 2`) at `SYSTEM_BUS_VIRTIO_BLK_BASE = 0x1000_1000` and wires its level-sensitive interrupt line to PLIC source `SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE = 8` (OR'd with host external-IRQ assertion on source `8` without disturbing source `1` or UART source `10`). When `MachineConfig::virtio_blk` is `None`, `0x1000_1000..0x1000_2000` remains unmapped.
2. **Coherent Platform-owned DMA:** Split-virtqueue DMA executes synchronously on `QueueNotify` through the Platform's selected guest-RAM `RamSlot` (`host_read` / `host_write`) without bypassing Platform bounds checks, Native/TLM routing, LR/SC committed-write bookkeeping, or Hart software-TLB/block-cache generation invalidation. No guest Hart instruction fetch or trap semantics move into the device.
3. **Backing storage and reset isolation:** Image configuration (non-empty, 512-byte sector multiple, readable/writable open) is validated in `Platform::build` before RAM allocation or target resets so a rejected install cannot disturb a live generation. `VirtioBlkBackend::Memory` resets to its initial image bytes on `fresh_reset`; `VirtioBlkBackend::File` resets MMIO/virtqueue state while persisting guest writes to the configured host file across runs and flushing on `VIRTIO_BLK_T_FLUSH`.

Additional VirtIO devices (`virtio-net`, `virtio-rng`, `virtio-console`), VirtIO-PCI, host-served CLINT/PLIC targets, device host-time suspension, multi-Hart, and C ABI struct changes remain excluded.
