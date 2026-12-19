# ADR-0002: Physical-access transaction and fault contract

| Field | Value |
| --- | --- |
| Status | Accepted |
| Authority | Normative semantic contract; not an implementation-status claim |
| Date | 2026-09-03 |
| Accepted | 2026-09-07 |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) |

**2026-10-28 amendment:** The selected program-buffer profile has a bounded, non-addressable instruction-source exception described [below](#2026-10-28-amendment-program-buffer-instruction-source). All ordinary guest fetch and data-access rules remain in force. This target amendment activates with the [successor contract](../../dev-plan.md).

**2026-10-30 amendment:** The selected system-bus-access profile admits the first inbound Platform master under §9, described [below](#2026-10-30-amendment-system-bus-access-inbound-master). All Hart-initiator rules remain in force. This target amendment activates with the [successor contract](../../dev-plan.md).

**2026-11-03 amendment:** The selected compressed-instruction profile fetches instructions as one or two 16-bit parcels, described [below](#2026-11-03-amendment-compressed-instruction-fetch). All other transaction rules remain in force. This target amendment activates with the [successor contract](../../dev-plan.md).

**2026-12-19 amendment (ADR-0006):** Accepted [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) (§§4.2–4.3, 6.1) amends §§6 and 9 for per-hart reference-counted `LR`/`SC` reservation invalidation, `DirtyPageLog` cross-hart cache coherence, `MmioDevice` validation-before-commit routing, and bounded `DmaPort` (`DmaPolicy::RamOnly`) inbound-master RAM access under the [Milestone 7 contract](../../dev-plan.md).

## Context

The target architecture has one Hart implementation for the standalone ISS and the
Virtual Platform. The Hart performs architectural work—access checks, virtual-to-
physical translation, load interpretation, and retirement—while the Platform routes
physical addresses to RAM, ROM, MMIO, or an external model. That boundary must also
serve instruction fetches and page-table walks; otherwise the ISS and Virtual Platform
can acquire different memory and fault behavior.

The current implementation inventory shows why a semantic boundary is needed:

- `MemoryInterface` combines typed storage operations with RISC-V sign- and
  zero-extension helpers.
- The MMU physical-memory model and the native/TLM buses expose separate access and
  error shapes.
- AMO and LR/SC component implementations do not yet establish a composed atomicity
  or reservation contract.

Those observations motivate this ADR; they do not prescribe a refactor, a Rust API, a
transport protocol, or a claim of end-to-end integration. No simulator behavior or
public API changes are part of this ADR.

## Decision

### 1. One transport-neutral physical port

The architecture defines one conceptual `PhysicalAccess` port. It is a semantic
boundary, not a prescribed Rust trait or data structure. Every physical transaction
issued by a Hart goes through this boundary, including:

- instruction fetches;
- data reads and writes;
- atomic operations, including AMO and LR/SC; and
- page-table walks, including physical PTE reads and A/D-bit writes.

A request carries an explicit physical address, access category, and width. It is one
contiguous byte span; width is not inferred from a host integer type or a
transport-specific default. The contract can represent at least byte, halfword, word,
and doubleword spans. A backend must not silently choose another width or split a
request to make an otherwise invalid operation appear valid.

Atomic requests carry an **operation envelope** that identifies the semantic atomic
operation and the operands or conditional context needed to execute it indivisibly.
The envelope is deliberately abstract: this ADR does not prescribe its encoding, Rust
type, wire form, or any reservation token used by an implementation.

For an instruction fetch or data access, the Hart supplies a physical address after
its architectural checks and translation. During translation, the Hart/MMU likewise
supplies each physical PTE address needed by the walk. The port does not receive a
virtual address as the address to route, perform virtual-to-physical translation, or
apply RISC-V privilege, alignment, or PMP checks. An implementation may carry
provenance such as Hart identity or access origin for observation and atomic
coordination, but that metadata does not move architectural ownership into the
Platform.

### 2. Raw bytes and little-endian interpretation

The transaction boundary carries raw bytes in increasing physical-address order:

- byte `i` corresponds to physical address `paddr + i`;
- for the current RISC-V profile, an integer's least-significant byte is at the lowest
  address (little-endian); and
- a read or fetch response contains exactly the requested width of bytes.

This rule is independent of host endianness, Rust integer layout, payload layout, or a
device's internal representation. The Hart converts raw bytes to the value needed by
an instruction and owns sign extension, zero extension, narrowing, and every other
RISC-V load interpretation. A physical port or target never returns a sign-extended
`LB`, `LH`, or `LW` value. A fetch likewise returns instruction bytes; decoding remains
Hart work.

A request span must not wrap the physical address space. Range overflow, an absent
target, or an unsupported width is handled as a physical-target result under section
4 rather than by reinterpreting the address or bytes.

### 3. Ownership and boundary of checks

| Concern | Owner | Physical port behavior |
| --- | --- | --- |
| Effective virtual address, access kind, and load interpretation | Hart | Receives the selected semantic category and width. |
| Architectural alignment policy | Hart, according to the selected ISA profile | Receives only an access admitted by that policy. |
| Virtual-address canonicality, page permissions, translation, TLB, and PMP | Hart/MMU | Never performs these checks or translation. |
| Page-table walk and A/D update policy | Hart/MMU | Uses the same `PhysicalAccess` port for physical PTE reads and writes. |
| Physical map, target selection, and physical address range | Platform | Routes or reports the physical transaction result. |
| Raw byte transfer and target/device semantics | Platform target | Owns RAM/ROM/MMIO effects and target capability checks. |
| Indivisible atomic operations and competing-write visibility | Physical-access/Platform domain | Provides the atomic envelope and visibility needed by Hart reservation state; never exposes an AMO or SC as an ordinary read/write pair. |
| Per-Hart reservation architectural state and SC architectural result | Hart | Records reservation state and produces the architectural SC result from the physical operation response. |
| Trap entry, retirement, and architectural register/CSR effects | Hart; architectural cause mapping is owned by [ADR-0001](0001-hart-execution-outcome-and-observation.md) | A port call neither takes a trap nor retires an instruction. |
| Delay metadata reporting and modeled-time consumption | `PhysicalAccess`/Platform reports; Machine consumes under [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) | A delay annotation does not make the Hart sleep, cause Runner/kernel sleep, or authorize a second clock advance. |

The Hart checks architectural alignment before translation and before issuing a
physical request when the selected profile requires alignment. If a profile admits a
misaligned operation, its decomposition and architectural atomicity remain Hart
semantics; a backend must not silently split a request. A target rejecting a valid,
aligned request because it does not support that width is a physical access fault, not
a misalignment exception.

### 4. Response and fault semantics

A successful response is the complete result of one physical transaction:

- fetch/read returns raw bytes of the requested width;
- write returns completion with no fabricated read value; and
- an atomic response returns its operation-specific raw value or conditional status
  without exposing an intermediate transport operation.

The Hart interprets an atomic response and owns architectural register effects,
including the SC result. The response representation is intentionally left open.
Responses may also carry optional delay metadata described in section 7.

A **physical access fault** means that the Platform or target could not complete a
valid physical request. Examples include an unmapped physical range, target access
denial, an unsupported width or atomic capability, and a target-reported bus/device
error. The normalized fault preserves, at semantic level, the physical address/span,
requested category and width, and enough target/cause context for observation and Hart
outcome mapping. It does not require the Hart to understand `MemoryError`, TLM status,
or a host exception.

The following remain different:

| Failure | Produced by | Meaning at this boundary |
| --- | --- | --- |
| Misaligned access | Hart architectural checks | A guest architectural misalignment candidate; no physical transaction is issued. |
| Invalid/canonicality failure, invalid PTE, or page-permission failure | Hart/MMU | A page-fault/translation outcome; it is not an unmapped physical access fault. |
| Failed physical PTE read or A/D write | `PhysicalAccess` plus Hart/MMU context | A physical access fault, unless the response or adapter is malformed or otherwise a simulator failure; it is not an invalid-PTE classification. |
| Unmapped, denied, unsupported, or target bus/device failure for a valid physical request | Platform/target | A physical access fault for architectural mapping by the Hart. |
| Malformed response, violated atomicity, adapter protocol failure, poisoned synchronization, host/FFI failure, or internal invariant failure | Simulator/adapter | A simulator/internal failure, never silently converted into a guest page or access fault. |

Page-table walks use the same port as all other physical accesses. A failed PTE read
or A/D write therefore follows the physical-fault-or-simulator-failure distinction
above; it is not silently treated as an invalid PTE. [ADR-0001](0001-hart-execution-outcome-and-observation.md) defines the
architectural cause matrix: using the Hart's access kind and translation-stage context,
it maps a physical access fault to the corresponding Hart outcome and trap record.
This ADR supplies the physical classification and does not reopen or duplicate that
architectural mapping.

An adapter may translate backend-specific statuses into the normalized physical fault,
but must not collapse an internal failure into a guest-visible fault merely because
both originated during a memory call. The Hart retains original virtual-address and
instruction-stage context for architectural mapping; the physical fault retains
physical context for diagnosis.

### 5. Fault and side-effect atomicity

`PhysicalAccess` has transaction-level all-or-nothing semantics:

1. The Platform/target validates routing, width, target capability, and target
   preconditions before making the transaction's effects visible.
2. A failed read, write, or atomic request produces no partial RAM update, no partial
   device/register update, no interrupt or callback caused by the failed request, and
   no reservation invalidation caused by a write that did not commit.
3. A multi-byte write is committed as one semantic write; an adapter must not split it
   into independently visible byte writes unless that is explicitly the target's
   successful transaction semantics.
4. A successful MMIO read or write may have the device side effects defined by that
   device. Such effects are part of the successful transaction, not an excuse to expose
   a failed partial operation.
5. An AMO or successful SC is indivisible: no other initiator can observe a state
   between its read and write. If the target cannot provide that guarantee, it must
   reject the operation before mutation or report a simulator contract failure; it
   must not emulate an atomic operation with two ordinary visible accesses.
6. The Hart applies register, CSR, PC, retirement, and trap-entry effects only from the
   response it accepts. A faulting instruction does not gain a destination register or
   a committed store merely because a backend began processing it.

MMU Accessed/Dirty-bit writeback is a **separate physical transaction** on the same
port, performed as an atomic conditional update of the whole PTE as required by the
selected profile (Privileged ISA 20250508 §12.3.2 step 9). It may be implemented with
a walk-private load-reserved/store-conditional or compare-and-swap envelope; that
envelope's reservation is not the Hart's architectural reservation. It is not bundled
into the later fetch/load/store transaction and is not part of that transaction's
rollback unit. A failed conditional update performs no write and causes the walk to
resume at step 2. Its Hart-level visibility follows the
selected RISC-V profile and the architectural outcome rules owned by [ADR-0001](0001-hart-execution-outcome-and-observation.md); this ADR
does not invent a second A/D update scheme.

A target that cannot provide a failed-read-without-side-effect contract must model the
operation as a successful device read or reject it before the side effect. An unknown
or non-rollbackable completion is a simulator failure, not a fabricated guest access
fault.

### 6. Atomic operations and LR/SC

The minimum backend capability is an atomic operation envelope at the same physical
port. For a target that advertises the capability, it must support:

- a read-modify-write serialized as one transaction and returning the old raw value
  for an AMO;
- a load-reserved returning the loaded raw value, after which the Hart records a
  reservation only if the physical read succeeded; and
- a store-conditional that tests the Hart's reservation context and, when valid,
  performs one atomic write, returning conditional status without an intermediate
  ordinary write.

The Hart owns the AMO operation's arithmetic, signed/unsigned comparison, result
extension, `aq`/`rl` architectural interpretation, destination-register effects,
per-Hart reservation architectural state, and architectural SC result. The
PhysicalAccess/Platform domain supplies the indivisible operation and the visibility
of committed competing writes needed for the Hart to maintain that state. It does not
own a process-global or otherwise architectural reservation singleton.

A non-faulting SC with no valid reservation is a conditional failure and performs no
physical write; the Hart produces the profile-defined architectural result and
observation. A normal SC attempt consumes its reservation according to the selected
profile, whether the conditional operation succeeds or fails. A faulting SC's exact
reservation effects likewise follow the selected ISA profile; this ADR does not invent
a blanket clear-or-retain rule for a faulting instruction. A backend that cannot
support the required conditional atomic operation reports a physical access fault
with no write; it must not report ordinary SC failure as a substitute for missing
capability.

A committed conflicting write or AMO through the same physical-access domain must be
visible to the Hart so that an affected reservation can be invalidated. This includes
a same-Hart conflicting store and, when such agents exist, writes from other Harts or
modeled masters entering through the future Platform boundary described in §9. Hart
semantics apply the architectural invalidation; the mechanism by which the domain
reports the competing write is an implementation mechanism.

The initial contract is usable for a single Hart and targets that provide the atomic
envelope. It makes no claim of multi-Hart or DMA ordering/coherence support. A
configuration that lacks an advertised atomic or reservation capability must reject
that capability explicitly rather than weaken the semantics silently.

### 7. Delay metadata without a scheduling decision

A response may carry optional non-negative duration or latency metadata. It is
forward-compatible information about the physical transaction, not an architectural
load value, fault classification, cycle count, or permission to mutate Hart state.
Zero is a valid modeled latency; absence means that the backend has no timing
annotation. An annotation never turns a fault into a wait or a success into a trap.

`PhysicalAccess` reports optional delay metadata and the Platform preserves its
transaction provenance. Under [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md),
the Machine converts and consumes that modeled time exactly once. Neither the
Runner nor an external kernel sleeps for the annotation or advances the same
modeled clock a second time; an external kernel commits only the consumed amount
returned by the Machine. ADR-0004 owns units, precision conversion, accumulation,
whether a fault consumes modeled time, Hart budgeting, temporal decoupling, and
scheduler advancement. This ADR does not select a scheduler algorithm or require
Hart semantics to depend on a transport time type.

### 8. TLM and other backends are adapters

Flat memory, a native Platform bus, the MMU's physical target, and a future
SystemC/TLM implementation are interchangeable implementations of `PhysicalAccess`,
not alternate Hart execution paths.

A TLM adapter must preserve the semantic contract by:

- forwarding explicit physical address, width, raw-byte order, and request category;
- mapping response statuses to physical faults or simulator/internal failures under
  section 4;
- preserving the atomic operation envelope and indivisibility, never exposing a
  read-then-write AMO or SC emulation; and
- keeping DMI, when used, behind the same routing, side-effect, atomicity, and
  invalidation rules. DMI cannot bypass a device side effect or substitute for an
  atomic operation.

TLM phases, payload lifetime, byte enables, streaming, blocking or non-blocking
transport, and C++/FFI details are implementation mechanisms, not this contract.
They are described only as a **non-normative pointer** in
[`docs/integration/systemc-tlm.md`](../../integration/systemc-tlm.md). The optional TLM
field on a Hart must not become a second path that bypasses `PhysicalAccess`.

### 9. Future inbound Platform-master boundary (bounded deferral)

`PhysicalAccess` remains strictly the Hart-initiator port defined above. A future DMA
engine, co-simulation master, device-originated request, or additional modeled
initiator may need to enter the same physical world without being a Hart instruction.
This ADR therefore names, but does not define, a separate Platform-owned inbound
master/target-facing port. That port is not a second Hart execution path and is not a
bidirectional extension of `PhysicalAccess`.

When that future boundary is defined, inbound transactions must share the Platform's
physical semantics with Hart-issued transactions, including:

- physical routing, raw-byte and width rules, target side effects, and target-fault
  reporting;
- the same all-or-nothing transaction rules and atomic operation envelope wherever
  an operation claims atomicity;
- visibility of committed writes to Hart reservation invalidation and future
  watchpoint observation; and
- invalidation of any DMI-visible range when an inbound transaction changes the
  bytes or permissions covered by that range.

An inbound master must not pass through Hart virtual translation, perform Hart
architectural checks, enter a guest trap, or implement another ISA execution loop.
Its target result and any Platform event remain below the Hart/Runner policy boundary;
Hart reservation and architectural fault ownership are unchanged. Multi-Hart/DMA
ordering, arbitration, coherence, and the complete reservation/watchpoint protocol
remain future contracts. This bounded deferral deliberately specifies no inbound
protocol, coherence model, arbitration algorithm, DMA descriptor format, watchpoint
algorithm, DMI API, or SystemC interface.

## Alternatives considered

| Alternative | Why it is credible | Decision |
| --- | --- | --- |
| Keep `MemoryInterface` as the common boundary | It already serves typed storage and load helpers. | Rejected. It couples storage to RISC-V sign/zero extension, hides the raw width, lacks a normalized physical fault/delay result, and cannot express an indivisible atomic transaction. It may remain a compatibility facade during migration, but not the architectural contract. |
| Make a concrete native bus the canonical API | A native bus can route RAM and MMIO directly. | Rejected. It couples the Hart to one Platform and makes MMU/TLM integration a special case. It is one possible backend. |
| Make a TLM generic payload the canonical API | TLM carries bytes, statuses, delay, routing, and possible DMI. | Rejected. TLM command, phase, and payload mechanics would leak into Hart semantics and do not by themselves define RISC-V atomicity or traps. TLM remains an adapter. |
| Use separate fetch, data, page-walk, and atomic ports | Separate ports can simplify local implementations. | Rejected. They duplicate routing and fault rules and permit inconsistent physical address spaces. One port preserves one physical contract while allowing implementation-specific internals. |
| Implement AMO as Hart-issued read followed by write | It is simple and can pass a single-threaded RAM test. | Rejected. Another initiator can interleave between operations, and a failed write can expose the wrong side effects. The backend must provide an atomic envelope while the Hart retains operation semantics. |
| Let the Platform perform translation, alignment, or sign extension | Centralizing checks can reduce local Hart code. | Rejected. It violates Hart/Platform ownership and makes page faults, misalignment, and load interpretation transport-dependent. |

## Consequences

### Benefits

- One transaction and fault vocabulary can drive flat RAM, native MMIO, page-table
  walks, atomics, and TLM without a second ISA execution path.
- Raw byte width and order are explicit, while RISC-V load interpretation and
  architectural effects remain in the Hart.
- Physical access faults, page faults, misalignment, and simulator failures remain
  distinguishable for [ADR-0001](0001-hart-execution-outcome-and-observation.md) and observers.
- Transaction-level atomicity prevents a backend from silently weakening AMO/LR/SC
  semantics while leaving target-specific mechanisms open.
- Delay can be carried without prematurely selecting [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md)'s scheduler or time policy.

### Costs and risks

- Backends must normalize existing status taxonomies and either provide or explicitly
  reject advertised atomic capabilities.
- Device models need an explicit width and failed-transaction policy; a target that
  cannot guarantee all-or-nothing behavior must reject the request rather than mutate
  partially.
- Reservation visibility needs a coordination mechanism when multiple Harts, DMA, or
  other masters are introduced; ordering and coherence are outside the single-Hart
  baseline.
- A compatibility facade may temporarily duplicate conversions, so it must not become
  a second Hart execution path.

## Non-normative implementation and verification notes

This section records future implementation evidence and migration considerations
for the accepted contract; these notes do not claim implementation completeness.

### Compatibility and migration notes

Later implementation work may adapt `MemoryInterface`, the native `SystemBus`, the MMU
physical-memory model, and existing TLM components behind `PhysicalAccess`. The exact
Rust trait signatures, request/response representation, adapter layering, backend
atomic primitive, reservation token, TLM transport, FFI boundary, and migration
sequence are implementation mechanisms and are intentionally not selected here.
`PhysicalAccess` remains Hart-initiator only; a future inbound Platform-master port
must be added as a separate Platform boundary while sharing the physical semantics
listed in §9.

Migration must preserve the current public ELF flow and its verified RAM/UART/HTIF,
signature, and cycle-limit behavior until an approved Platform replacement exists.
Existing component tests remain regression evidence for their components, not proof of
end-to-end `PhysicalAccess` integration.

### Verification when implementing

When an implementation is introduced, verification should establish:

- **Raw access:** fetch/read/write preserve exact byte order, explicit widths, and
  complete responses without implicit sign or zero extension.
- **Ownership and fault taxonomy:** Hart-side misalignment and translation failures
  issue no physical request; physical target failures remain physical faults; malformed
  or host/adapter failures remain simulator failures.
- **Atomicity:** failed operations leave memory and device state unchanged, and AMO and
  successful SC expose no visible read/write gap.
- **Reservations:** LR/SC state is per Hart, same-Hart conflicting writes are visible,
  and competing-write invalidation is exercised within the supported agent scope.
- **MMU:** page-table reads and A/D writes use the same physical boundary, with failed
  PTE transactions retaining the physical-fault-or-simulator-failure distinction.
- **Adapter parity:** native and TLM adapters preserve the same raw data, faults,
  atomic behavior, and delay metadata semantics; transport-specific behavior stays
  below the port.

The existing MMU, A/D, AMO/LR/SC, native-bus, and TLM tests cited by
`current-state.md` are component-level evidence to preserve
when implementation begins. Acceptance of this semantic contract does not certify
those components' integration; no implementation, public API, or simulator
behavior is part of this documentation change.

## 2026-10-28 amendment: program-buffer instruction source

The owner approved the Program-buffer Debug Execution contract's D1–D9 scope on 2026-10-28. Its DM-owned, non-addressable program buffer may supply opcodes to the Hart through a Machine debug grant instead of issuing a physical instruction-fetch transaction. This is a selected instruction source, not RAM, a debug ROM, or a second execution engine.

The exception is permitted only for the bounded buffer command while the Hart remains in Debug Mode. It cannot inject instructions into normal guest execution or bypass that execution's fetch checks. The Hart still owns decode, legality, privilege and execution. The DM owns the words and command state; the Machine owns admission.

Every guest physical fetch and every debug or guest data load/store, AMO, LR/SC and page-table transaction continues through PhysicalAccess with the existing raw-byte, fault, atomic, reservation and failure semantics. Supplying an opcode creates no permission to read guest memory through a host pointer or to bypass translation/PMP rules for data access.

SBA and other inbound Platform masters remain deferred under §9. The instruction-source exception does not make the DM a physical initiator. Timing, ownership and debug control facts follow the coordinated ADR-0001/0003/0004 amendments and the selected contract. No concrete transport or Rust API is chosen here.

## 2026-10-30 amendment: system bus access inbound master

The owner approved the System Bus Access Debug contract's D1–D10 scope on 2026-10-30. The selected debug profile adds system bus access as the first inbound Platform master under §9. The DM originates physical read and write requests of 8, 16, 32, or 64 bits at an explicit physical address; the Platform routes them with the same raw-byte, width, routing, all-or-nothing, side-effect, and target-fault semantics as Hart-issued transactions. SBA performs no Hart translation, privilege, PMP, or architectural check, issues no atomic envelope, and never enters a guest trap or ISA execution path.

A committed SBA write is a competing write for reservation visibility: the Platform reports it so an overlapping Hart reservation is invalidated under the existing Hart-owned architectural rule. A failed SBA transaction invalidates nothing. An SBA transaction must not expose an intermediate state of a Hart atomic operation.

The normalized physical fault of §4 maps to the DM's SBA error taxonomy (bad address, alignment, unsupported size) at the DM boundary; simulator/internal failures retain their existing non-guest classification and unknown-completion quarantine. SBA requests and responses carry §7 delay metadata unchanged; ADR-0004 owns its consumption. The §9 DMI-range-invalidation rule is not applicable here: no direct-memory-interface mechanism exists in this profile, and the rule remains deferred with transport integration. This amendment selects no Rust API, transport encoding, arbitration, or multi-initiator ordering beyond the single-hart visibility rule above. DMA, coherence, watchpoints, and further masters remain deferred under §9.

## 2026-11-03 amendment: compressed instruction fetch

The Selectable Zca Compressed-Instruction Profile contract's D1–D10 scope was approved on 2026-11-03 under the owner's delegation of planning authority. Under its `rv64imac` profile the Hart issues instruction fetches per 2-byte parcel: one for a compressed instruction, and two for a 32-bit instruction, the second at the next parcel address only after the first identifies a 32-bit length. Each parcel fetch is an ordinary fetch transaction with the existing raw-byte, width, routing, rejection and fault semantics, and is translated separately by the Hart when it lies on another page.

The instruction, not the transaction, is the Hart's unit of completion. A fault on either parcel ends the step in one instruction fetch fault, with the first parcel's fault taking priority. Fetch transactions have no committed side effects, so a failed second parcel leaves nothing to roll back. The Hart may combine parcels into one transaction only where the result is observably identical, including fault and region-end behavior. The Platform gains no knowledge of instruction length or compression. Under the default `rv64ima` profile fetch remains one aligned 4-byte transaction. This amendment selects no Rust API.

## Bounded deferrals

Only the following concerns are intentionally bounded outside this ADR:

1. **Reservation granule:** the granule and any profile/target-specific granule rules.
2. **Multi-Hart and DMA ordering/coherence:** the complete ordering, invalidation, and
   coherence model once additional agents exist.
3. **Inbound Platform masters:** the separate DMA/co-simulation/other-master port and
   its protocol, arbitration, ordering, coherence, watchpoint, and DMI mechanisms;
   its shared physical semantics are bounded by §9 but not defined here.
4. **Implementation mechanisms:** concrete Rust types, backend atomic primitives,
   reservation-token representation, transport/FFI details, and migration structure.

The selected ISA profile, rather than this ADR, supplies exact architectural behavior
for profile-defined cases such as a faulting SC. [ADR-0003](0003-runner-machine-and-platform-ownership.md)
and [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) consume this contract for their
respective ownership and timing concerns. The cross-check with [ADR-0001](0001-hart-execution-outcome-and-observation.md)
keeps the cause matrix consistent; these records do not redefine the physical-access
contract.

## 2026-11-04 amendment: blocking TLM transport

The Blocking TLM and SystemC Transport contract's D1–D12 scope was approved on 2026-11-04 under the owner's delegation of planning authority. It selects the first §8 adapter: one physical request becomes one blocking generic-payload transaction with explicit address, command, width, raw little-endian bytes and request category, never split, merged, cached or retried. Status mapping follows §4: OK is completion; address, command, burst and byte-enable errors are guest-visible target faults; generic error is a host failure; an incomplete or target-modified payload is a protocol failure; an unvouched outcome, panic or exception is unknown completion. LR, SC and AMOs cross as one transaction with an atomic extension that the target applies indivisibly. This narrows §6 for the TLM route only: the Hart still owns the AMO definition and native execution keeps its single Hart-owned implementation, but across the transport the operation is carried as an encoded operation and the target applies it under a ruscv-sim operation table that must match that definition bit for bit, proven by parity over every operation. A target without the extension answers with a command error, which is an access fault, and read-then-write emulation stays forbidden. Reservations remain per-Hart state, and the adapter records every completed write and AMO so §6 committed-write visibility stays on the ruscv-sim side. For the selected blocking mapping, FFI, error, time-unit, re-entrancy and build items, [`docs/integration/systemc-tlm.md`](../../integration/systemc-tlm.md) becomes normative once the contract's documentation unit completes it, superseding §8's "non-normative pointer" for those items only; until then the contract itself governs. This amendment defines no DMI, non-blocking transport or TLM-modeled device.

## 2026-11-05 amendment: direct memory on the TLM route

The TLM Direct Memory Interface contract's D1–D14 scope was approved on 2026-11-05 under the owner's delegation of planning authority. It selects direct memory under §8 for the single guest-RAM target of the blocking route only. A Hart-initiated non-atomic request whose whole span lies in one granted region with the required permission may complete through the target's host pointer inside the TLM adapter, below the validated physical boundary, instead of one `b_transport` call; the request keeps the same address, width, raw bytes and all-or-nothing rule, and is never split or merged. A span that crosses a region, a missing permission and every inbound request take `b_transport`. Atomics never use a pointer, and because a target's store-conditional check reads committed-write versions that a direct store does not update, stores take `b_transport` from a completed guest LR until its conclusively completed SC, which keeps §6 reservation behavior equal to native. Translation A/D envelopes are marked and do not affect that rule. A direct store is recorded as a completed write before it returns. A grant is valid only until the target invalidates it, and reset, unknown completion and teardown drop every grant first. A target must serve the same bytes through the pointer, `b_transport` and debug transport, so a §9 inbound write to the existing DM port is visible through a granted pointer at once and needs no invalidation; a target change to a range's mapping or permissions does. This amendment defines no direct memory for a device, no non-blocking transport and no §9 inbound protocol beyond the existing DM port.

## 2026-11-06 amendment: local offset on the TLM route

The Quantum and Temporal Decoupling contract's D1–D14 scope was approved on 2026-11-06 under the owner's delegation of planning authority. A Hart transaction on the TLM route may carry the Hart's local time offset as read-only timing metadata, in the sense of the IEEE 1666 `b_transport` delay argument. It is zero when no quantum is selected, for every inbound request and for debug transport. It is not part of a request's address, width, bytes or category, a target's status may not depend on it, and it never changes a §4 outcome. The response delay remains the delay the target adds, so the offset is never charged by the adapter. A request is still never split, merged or retried. The offset is measured from an anchor that follows committed time at each synchronization, idle jump and `mtime` store, and that is the external clock's position for a whole grant, so the host's clock plus the offset is the Hart's local time. A device access is ordered after the Hart's earlier turns reach committed Platform time, under ADR-0004's 2026-11-06 amendment; that mid-turn ordering does not move the anchor, so a later RAM access in the same turn still carries its correct local time. This amendment defines no non-blocking transport and no change to direct memory.

## 2026-11-07 amendment: host elapsed time on the TLM route

The Non-blocking TLM Transport contract's D1–D11 scope was approved on 2026-11-07 under the owner's delegation of planning authority. A target of the TLM route may declare that it suspends host time. A Hart transaction issued inside a guest turn to such a target then carries a read-only `may_suspend` request flag. Its response reports the host time that passed inside the transaction's callback beside the existing response delay, which now counts from issue and so includes that time. Both are timing metadata: no address, width, byte, category or status depends on them, and a request is still never split, merged or retried. An unknown completion keeps its §4 classification before every rule below and before the overshoot rule, and is charged its host elapsed time. A written completion is recorded under §6 before the rules below apply. A non-zero host elapsed time on a request without the flag is a protocol failure of that access. So is a terminal response whose host elapsed time exceeds its delay; a terminal response is one with any status other than incomplete, including a guest-visible fault. Both failures are charged their host elapsed time, and remain the reported classification even when that charge also exceeds the declared maximum. A terminal response that passes both rules is charged its delay, as before. An incomplete response is always charged its host elapsed time, even when its delay fails validation, because the annotation is untrusted but the time has passed. An inbound request, Debug Mode work, debug transport, transport reset and a direct-memory query never carry the flag. The non-blocking phases exist only inside the external host, and the §4 outcome of a transaction is the one its final phase reports. A transaction that the host retires after its declared maximum is an unknown completion under §4. A late phase of it can neither reach ruscv-sim nor change target state, because the target applies the access when the request begins and withholds its reset acknowledgement while a transaction is open at it. The sentence above, "Neither the Runner nor an external kernel sleeps for the annotation or advances the same modeled clock a second time; an external kernel commits only the consumed amount returned by the Machine", is narrowed for a suspending target. The host never sleeps for a response's delay, but inside a transaction it waits a TLM phase's annotation, and that time is reported as host elapsed time. The kernel then commits the consumed amount minus the host time that already passed inside the grant's transactions, so its total advance is still the consumed amount and no time is advanced twice. The 2026-11-04 amendment's override of §8's "non-normative pointer" extends, once the contract's documentation is complete, to suspension, the base-protocol mapping, the commit rule, retirement and the AT target mode in the SystemC/TLM boundary document. This amendment defines no non-blocking transport for a device, no more than one outstanding transaction and no change to direct memory.

## 2026-11-07 amendment: blocking device targets

The TLM-Modeled Devices contract's D1–D10 scope was approved on 2026-11-07 under the owner's delegation of planning authority. It selects a second §8 adapter shape for the blocking TLM route: one device register access becomes one blocking generic-payload transaction carrying the existing explicit physical address, command, width, raw little-endian bytes, access category and initiator provenance, never split, merged, cached or retried. Status mapping, all-or-nothing effects, fault normalization and unknown-completion classification are §4's, unchanged. A device transaction is never an atomic envelope: the HTIF RMW envelope and every atomic rejection stay Platform-side, and a target that is handed one is a protocol failure. Its §7 delay metadata is zero and it carries no host elapsed time, so it never enters a turn's delay, a completion bound or a grant's horizon. This narrows the 2026-11-07 sentence "A target of the TLM route may declare that it suspends host time" to the single guest-RAM target: a device target reports zero host elapsed time, so host time may not pass inside a device callback. It never sets the direct-memory hint, and a device-routed request never reaches a direct-memory query or copy because the Platform routes a device span to the device path rather than to the RAM slot; that is a routing rule, not a grant-coverage rule. This amendment does not narrow the 2026-11-05 sentence "This amendment defines no direct memory for a device, no non-blocking transport and no §9 inbound protocol beyond the existing DM port." At most one guest-visible device event belongs to each accepted access, and it is a Platform event under ADR-0004 §9. The Platform applies the window's width, category and start-address policy before the target, so a target never sees a request the Platform would reject. Response validation then runs before the status mapping: an unchanged payload, zero delay, zero host elapsed time, a clear direct-memory hint, and at most one event whose tag matches its window and whose status is `Ok`. A request or response that fails validation is a protocol failure under §4, and the outcome-unknown precedence of the 2026-11-07 amendment still runs first. An event that passes validation never changes the outcome the status selects, so an `Ok` access that reports its one completion event is a completion. This narrows the 2026-11-04 sentence "This amendment defines no DMI, non-blocking transport or TLM-modeled device" and the 2026-11-07 sentence "This amendment defines no non-blocking transport for a device": this amendment defines a blocking device target, and still defines no non-blocking device transport, no device direct memory and no change to the RAM target.

## 2026-11-08 amendment: host HTIF service

The Host HTIF Service contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It names the HTIF endpoint at `0x4000_8000` with eight bytes as a device window a host target may answer, under the same §4 status mapping, all-or-nothing effects, failure normalization, unknown-completion precedence and zero-delay rule as the 2026-11-07 device amendment. The Platform keeps the exact-start, dword-width and no-fetch policy and the atomic read-modify-write envelope, so a target never sees an atomic request. An accepted dword write reports at most one event whose tag is the HTIF write tag and whose status is `Ok`; a read reports none. The event's value is the response's eight write bytes for a C ABI target and the value a Rust target reports, which must equal the request's eight data bytes. The Platform publishes it through the window's single sink only after the response passes validation. Response validation extends the 2026-11-07 list: an unchanged address, command and length, zero delay, zero host elapsed time, a clear direct-memory hint, at most one event whose tag matches its window, whose status is `Ok` and whose command is a write, and — on the HTIF window — a value equal to the request's eight data bytes. A device event on a read is a protocol failure on both windows. The response bytes are the target's register state, so this amendment makes no claim about a host that answers a read with a different value, exactly as the 2026-11-07 amendment makes none about a host that answers different UART register values. For the HTIF window the published value is the only exit vocabulary, and the Runner or external kernel decodes it; no device target selects an outcome, a stop or an exit code. The typed host view of the endpoint is unchanged: a typed dword read answers zero, and a typed dword write publishes through the same sink without reaching the target, so a host target sees guest accesses only. This amendment defines no fromhost register, no host-to-guest input entry and no HTIF console decoding, and it does not narrow the 2026-11-05 sentence "This amendment defines no direct memory for a device, no non-blocking transport and no §9 inbound protocol beyond the existing DM port."

## 2026-11-08 amendment: device delay annotation

The Device Delay Annotation contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It narrows the 2026-11-07 device amendment's sentence "Its §7 delay metadata is zero and it carries no host elapsed time, so it never enters a turn's delay, a completion bound or a grant's horizon" for the delay metadata only: a device response may carry §7 delay metadata, and a Hart-initiated device transaction inside an open guest turn is charged that delay exactly once through the turn's existing delay accounting. The annotation is bounded by the route's declared per-transaction maximum, the same value every conservative completion bound already reserves; one above it is the existing overshoot host failure, and an unrepresentable one is the existing malformed-delay host failure, so a device delay never becomes a guest fault. A terminal response that passes response validation — a completion, a guest-visible physical fault or a generic host failure — is charged once; an `Incomplete` response, a response that fails validation and an unknown completion are charged nothing, because a modeled annotation is untrusted in a response that does not vouch for the access. Host elapsed time stays zero, `may_suspend` stays clear, the direct-memory hint stays clear, and the at-most-one event rule, its window and command match and its HTIF value rule are unchanged; the response validation list of the 2026-11-07 and 2026-11-08 amendments keeps its host-elapsed, hint, event and payload items and loses only the blanket zero-delay item for a Hart access. A `DebugInbound` device response still reports zero delay, and a Debug Mode Hart-port device access outside a guest turn is validated and not charged, as the 2026-10-28 and 2026-10-30 amendments require for debug work. This amendment narrows the 2026-11-08 host-HTIF amendment's "zero delay" rule in the same way and keeps its "zero host elapsed time" rule, and it does not narrow the 2026-11-05 sentence "This amendment defines no direct memory for a device, no non-blocking transport and no §9 inbound protocol beyond the existing DM port." It defines no device host time, no suspension inside a device callback, no non-blocking device transport and no device direct memory.

## 2026-12-09 amendment: RVA23 scalar misaligned loads/stores (`Zicclsm`) and cache-block zeroing (`Zicboz`)

The RVA23 Scalar Extensions contract's D1–D4 scope was approved by the owner on 2026-12-09 under an explicit `IsaProfile::Rva23Scalar` (`--isa rva23-scalar`) profile. Existing profiles (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`) keep their exact single-transaction alignment check and trap behavior unchanged. Under `IsaProfile::Rva23Scalar`:

1. **Misaligned scalar loads and stores (`Zicclsm`):** Ordinary scalar integer and floating-point loads/stores (`LH`/`LHU`/`LW`/`LWU`/`LD`/`FLH`/`FLW`/`FLD` and `SH`/`SW`/`SD`/`FSH`/`FSW`/`FSD`, including compressed `Zca`/`Zcd`/`Zcb` expansions) targeting regular memory may be misaligned and may straddle a 4 KiB Sv39 page boundary. The Hart translates and permission-checks all spanned pages (up to two) and validates RAM-window membership across both Native and Flat platforms before writing. On multi-chunk TLM stores, the Hart snapshots original bytes via pure reads (without speculative probe writes), stages architectural memory-journal effects until every chunk succeeds, and rolls back committed earlier chunks on a late target rejection; if restoration itself fails, the Hart reports a simulator failure per §5 instead of entering a guest trap with partially mutated RAM. Transfers decompose into naturally aligned bus sub-transactions through the unified data port (preserving Native/TLM/DMI parity and LR/SC committed-write visibility), and any access fault reports the faulting sub-access virtual address in `mtval`/`stval`. Atomics (`LR`/`SC`/`AMO`) still require natural alignment, and misaligned accesses to MMIO windows still fault.
2. **Cache-block operations (`Zicbom`/`Zicboz`/`Zicbop`, `Zic64b`):** `cbo.zero` translates and write-checks the 64-byte aligned block address and always issues eight naturally aligned 8-byte zero writes through the unified data port (independent of backing RAM base alignment) so LR/SC reservations, software TLB entries, fast-path basic-block caches, and TLM RAM targets observe the writes coherently. `cbo.clean`, `cbo.flush`, and `cbo.inval` validate privilege (`menvcfg`/`senvcfg`), Sv39 translation/permissions (requiring read or write permission without setting PTE `D`), and complete 64-byte block physical addressability on the coherent memory model. `prefetch.{i,r,w}` retires as a non-faulting hint.
