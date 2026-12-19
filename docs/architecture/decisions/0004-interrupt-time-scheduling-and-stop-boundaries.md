# ADR-0004: Interrupt, time, scheduling, and stop-event boundaries

| Field | Value |
| --- | --- |
| Status | Accepted |
| Authority | Normative semantic contract; not an implementation-status claim |
| Date | 2026-09-04 |
| Accepted | 2026-09-07 |
| Owner | Runtime, time, and event architecture |
| Related decisions | [ADR-0001](0001-hart-execution-outcome-and-observation.md), [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md) |
| Supersedes | None |

> This is a documentation-only decision. It defines semantic boundaries and
> ordering rules; it does not change Rust code or public APIs. It deliberately does
> not select layouts, constructors, trait signatures, callback or queue shapes,
> serialization formats, scheduling algorithms, device maps, or SystemC APIs. It
> does not claim that the target boundaries are implemented.

**2026-10-28 amendment:** The [program-buffer work amendment](#2026-10-28-amendment-program-buffer-work) extends this target for the owner-approved [successor contract](../../dev-plan.md). Normal guest grants, interrupt ordering and physical-delay ownership remain in force.

**2026-10-30 amendment:** The [system-bus-access work amendment](#2026-10-30-amendment-system-bus-access-work) extends this target for the owner-approved [successor contract](../../dev-plan.md). Normal guest grants, interrupt ordering and physical-delay ownership remain in force.

**2026-12-10 amendment:** The [bounded resumable vector turns amendment](#2026-12-10-amendment-bounded-resumable-vector-turns) extends this target for the owner-approved RVV 1.0 milestone contract, admitting element-resumable and fault-only-first vector memory instructions on both native and bounded/TLM routes under a single composition-derived turn bound.

**2026-12-12 amendment:** The [bounded single-attempt A/D update amendment](#2026-12-12-amendment-bounded-single-attempt-ad-update) caps step-9 leaf PTE A/D updates to at most one walk-private LR/SC attempt (0 retries), preserving the `18` / `33` / `54` worst-case turn-completion bounds.

**2026-12-13 amendment:** The [capability-driven multi-level paging budget amendment](#2026-12-13-amendment-capability-driven-multi-level-paging-budget) parameterizes worst-case per-walk and per-turn §7.2 transaction counts by `MaxPagingMode` (`w = 5` for `Sv39`, `6` for `Sv48`, `7` for `Sv57`) while keeping all `Sv39` bounds (`18` / `33` / `54`) unchanged.

**2026-12-19 amendment:** The [writable `mcountinhibit`, `Sscofpmf` overflow, and fast-batch counter boundaries amendment](#2026-12-19-amendment-writable-mcountinhibit-sscofpmf-overflow-and-fast-batch-counter-boundaries) (M6-B) and the [hypervisor virtual interrupts, `vstimecmp`, and virtualized fast-batch boundaries amendment](#2026-12-19-amendment-hypervisor-virtual-interrupts-vstimecmp-and-virtualized-fast-batch-boundaries) (M6-C) reconcile writable `mcountinhibit`, `Sscofpmf` counter overflow (`OF` and `LCOFI`), three-tier `M -> HS -> VS` interrupt routing (`hvip`, `hie`, `hideleg`), unsigned modulo-2^64 `vstimecmp` + `htimedelta` timer caps, and `V = 1` native fast-batch admission for the owner-approved [Milestone 6 contract](../../dev-plan.md).

**2026-12-19 amendment (ADR-0006):** Accepted [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) (§§3, 5, 6.1, 6.3.3) amends §§5.1, 6, 8, and 10–11 for deterministic single-threaded multi-hart turn-slice scheduling, `virtual_time_bias`-linked shared writable `CLINT.mtime`, unified `next_event_tick` and 3-step due-event admission across timed `MmioDevice` (`next_deadline` / `on_time`) and replay inputs, bounded zero-wake `settle_wait` `NoProgress` / `DebugHalted` precedence, and bounded SMP `run_fast_batch` under the [Milestone 7 contract](../../dev-plan.md).

## 1. Context and scope

The first three accepted decisions establish the boundaries needed to evolve a
single-instruction ISS into a composed Virtual Platform (VP):

- [ADR-0001](0001-hart-execution-outcome-and-observation.md) makes the Hart
  transition precise and separates always-present control facts from optional
  materialized observations.
- [ADR-0002](0002-physical-access-transaction-and-fault.md) makes a Hart physical
  access transport-neutral and separates guest-visible target faults from
  simulator or adapter failures.
- [ADR-0003](0003-runner-machine-and-platform-ownership.md) assigns composition to
  the Machine and application policy, classification, and presentation to the
  Runner. It also requires the same Hart/Platform semantics in Runner-driven and
  external-kernel-driven hosting.

The remaining boundary is temporal and causal. A Hart must not fetch through an
interrupt, a device must not silently advance a Hart-owned counter, an annotated
physical delay must not become an accidental sleep or instruction count, and a
Runner must not lose the fact that a limit, trap, exit, debugger request, and
backend failure happened at one boundary. WFI makes the distinction observable:
a waiting Hart must not spin through instructions, while a timer/input event must
be admitted without inventing a retirement. Multiple Harts also need a stable
result when their events share a timestamp, without this ADR prescribing one
scheduler implementation.

This ADR therefore defines:

1. the semantic quantities and their owners;
2. the Machine exchange used for budgets, absolute virtual-time deadlines,
   control requests, and observation demand;
3. the minimal functional-ISS time policy and the rules for consuming physical
   delay;
4. Platform interrupt-input admission, the Hart/profile sampling slot and
   acceptance outcome, and block-execution precision (without defining Hart
   eligibility, masking, delegation, or architectural priority);
5. scheduler handling of Hart/profile-reported WFI/runnable/waiting state,
   the control-only wait-state re-evaluation exchange, lifecycle drain,
   timer/input admission, and legal idle jumps (without defining WFI legality or
   transitions);
6. non-lossy control facts, deterministic same-time ordering, and primary-reason
   classification; and
7. synchronization, quiesce/drain, multi-Hart ordering, and conditional replay
   input admission.

It is a semantic contract, not a Rust design. Names in this record are descriptive
and may be represented by different types or transports later.

### 1.1 Normative vocabulary

- **Must** and **shall** state an invariant of the target contract.
- **May** describes an allowed implementation choice that cannot change the
  observable contract.
- **Minimal ISS policy** is the deterministic framework accounting policy selected
  here for baseline `iss_tick`/virtual-time behavior. It is not an ISA timing
  profile or a claim about hardware cycle accuracy.
- **Precise mode** means that no architectural interrupt, stop request, or
  required time boundary is observed later than the next permitted Hart boundary.
- **Reduced-accuracy mode** is allowed only when it declares a finite interrupt
  latency and/or time-overshoot bound in the returned facts.
- **Hart turn** is one granted architectural transition slot: either one
  instruction attempt or one accepted interrupt entry. A completed Hart turn is
  an instruction attempt that retires or enters an architectural trap, or an
  accepted interrupt entry whose trap entry completes. A started turn that ends
  in `SimulatorFailure` is attempted and consumes its turn budget slot, but is
  not a completed Hart turn and receives no completed-turn framework `iss_tick`
  charge; no ISA counter delta is implied by that accounting. For an instruction
  turn, its `InstructionAttempted` progress is still reported. WFI idle time and
  Platform-only time advancement are not Hart turns.
- **Wait-state re-evaluation grant** is a control-only Machine-to-Hart/profile
  exchange offered after newly admitted normalized inputs are presented to a Hart
  that previously reported `Waiting`. The Hart/profile alone returns its current
  `Runnable` or still `Waiting` state. It is not a Hart turn or architectural
  transition: it consumes no finite turn-budget slot, instruction attempt,
  retirement, framework `iss_tick`, virtual-time increment, physical delay, or
  ISA-visible counter delta, and it does not prescribe WFI behavior or a wake
  predicate.
- **QuiesceRequested** is the lifecycle state in which an effective quiesce/drain
  request prevents new turns while already-started work is drained.
- **DrainComplete** is the lifecycle acknowledgment that no Hart transition,
  physical transaction, or observation delivery remains in flight, so lifecycle
  mutation is legal. It is not a run-level stop reason.
- **NoProgress** is a run-level fact concluded only after applicable current-time
  inputs and required wait-state re-evaluation have left no Hart `Runnable` and
  no admissible future Platform work exists. It is distinct from
  `DrainComplete`; it does not by itself make lifecycle mutation legal.
- **Boundary** is a point at which the current Hart transition and all of its
  physical effects have completed, modeled delay has been accounted for, causal
  Platform events have been admitted, and no transaction or observation delivery
  is in flight.

## 2. Decision summary

The contract adopts these rules:

1. The Hart/profile owns instruction attempts, retirement, `mcycle`, `minstret`,
   interrupt eligibility, masking, delegation, architectural priority, trap/debug/
   WFI transitions, and other architectural state. The Platform owns `mtime`,
   `mtimecmp`, interrupt sources, level/edge controller state, physical routing,
   and device events. The Machine owns Platform-input admission, grants at a
   Hart/profile-provided architectural boundary, native virtual-time cursor,
   framework event/fact ordering, and the distinct quiesce/drain lifecycle; an
   external kernel remains the time authority for its grants. The Runner owns run
   policy and final presentation. Host wall time is observation/control input
   only.
2. A Machine exchange uses an explicit finite, zero, or unbounded **Hart-turn
   budget**, an absolute virtual-time deadline, a control request, and an
   observation demand. A zero budget performs no Hart turn. A finite budget
   exactly limits started turn slots, including accepted interrupt entries and
   failed instruction attempts. A deadline is an inclusive completion bound:
   work may end exactly at it, but no work may begin if its declared bound could
   cross it.
3. In the minimal ISS, each completed Hart turn advances virtual time by one
   configured `iss_tick`; each physical response delay is added once, separately;
   and WFI idle jumps advance only virtual/Platform time. The Hart/timing profile
   returns ISA-visible `mcycle` and `minstret` deltas for each transition; the
   Machine neither computes nor writes those counters. A separately named
   optional functional Hart timing profile may relate a counter delta to a
   completed transition, but that profile is not a Machine identity and does not
   change this ownership boundary.
4. A physical success and a guest-visible physical fault consume all known
   transaction delay. A simulator/adapter failure consumes any delay known to
   have elapsed, never retries or rolls back an unknown completion, and makes the
   run non-resumable until the adapter resolves or resets the state.
5. The Machine admits Platform inputs due at the current virtual time. In a
   `continue`/`run` exchange, for a previously `Waiting` Hart that receives
   newly admitted normalized inputs, it must first offer the control-only
   wait-state re-evaluation grant; the Hart/profile alone returns `Runnable` or
   `Waiting`. Only after `Runnable` is
   returned and ordinary budget, deadline, and control conditions permit does the
   Machine grant a normal architectural turn at the Hart/profile-provided
   sampling boundary. The Hart/profile samples and decides eligibility there: an
   accepted interrupt enters trap before fetch, consumes one framework Hart turn,
   and does not retire an instruction. An in-flight instruction is never
   asynchronously preempted.
6. The Hart/profile applies WFI legality and post-retirement wake behavior,
   returning its resulting `Runnable` or `Waiting` state. The control-only
   wait-state re-evaluation after newly admitted inputs is not a turn and does not
   change Hart state on the Machine's behalf. A `continue`/`run` scheduler may
   jump a wholly idle Machine only to the next known event or grant deadline; a
   single-step request never uses that idle jump. The Machine must never simulate
   idle by retiring instructions or mutate a Hart's run state.
7. Machine returns every applicable fact in canonical order, including run-level
   `NoProgress` and any `DrainComplete` lifecycle acknowledgment. It does not
   collapse coincident facts into one reason or turn lifecycle readiness into a
   terminal result. The Runner applies a separate deterministic primary-reason
   policy after the complete fact set is available.
8. Same-time Harts and Platform events have a stable semantic commit order based
   on timestamp, causal phase, stable source identity, Hart ID, and local sequence;
   the scheduler may use any implementation strategy that is observationally
   equivalent to that order.

## 3. Ownership of quantities

The following table is the contract boundary. A quantity may be copied into an
exchange response for reporting, but copying does not transfer ownership.

| Quantity | Owner | Meaning and update rule | Explicitly not |
| --- | --- | --- | --- |
| Instruction attempt | Hart, reported by Machine | A fetch/decode/execute attempt begins after the Hart/profile boundary decision returns no accepted interrupt. It counts whether the instruction retires, enters a guest-visible synchronous trap, or fails; a failed attempt is reported as attempted but has no fabricated architectural outcome. | Retirement, a WFI idle jump, or an accepted interrupt entry |
| Retired instruction progress | Hart, reported by Machine/Runner | Increments exactly once for `InstructionRetired`, including a retired WFI. It does not increment for a faulting instruction, interrupt entry, idle time, Platform advancement, or a simulator failure. | Number of turns or host instructions executed by a block engine |
| Hart turn/step | Machine grant accounting | One accepted-interrupt transition or one started instruction attempt is one budget slot. Only a completed transition is a completed Hart turn for framework `iss_tick` accounting; a started failed attempt is reported separately and is not charged as completed. ISA-visible counter deltas are returned by the Hart/profile and are not implied by this slot. | A hardware cycle, a retired instruction, an ISA counter delta, or a unit of modeled time |
| `minstret` | Hart architectural state; delta returned by the Hart/timing profile | The selected ISA/profile's retired-instruction counter. The profile defines when it changes (the standard profile counts retired instructions and not interrupt entry or a faulting instruction); the Machine reports the returned delta without deriving or writing it. | A Runner limit, a framework budget slot, or a Platform clock |
| `mcycle` | Hart architectural state; delta returned by the Hart/timing profile | The selected ISA profile's cycle counter. The Hart/timing profile determines its rate, inhibit behavior, and delta for each architectural transition. An explicitly selected functional Hart timing profile may return one counter unit for each completed transition, including an accepted interrupt entry and WFI retirement, but the Machine does not compute or write that value. | `minstret`, `mtime`, transaction delay, a budget slot, or host elapsed time |
| `mtime` | Platform | Platform clock value derived from Machine virtual-time advancement using the configured Platform clock mapping. It is shared Platform state, not a per-Hart progress counter. Normal advancement is monotonic. | A Hart counter or host wall clock |
| `mtimecmp` | Platform, normally per Hart/source | Timer compare state. It may be changed by an architectural MMIO operation according to the selected Platform contract; timer assertion is level-based on the resulting `mtime >= mtimecmp` condition. | An interrupt acceptance count or a scheduler deadline |
| Scheduler/kernel virtual time | Machine in native hosting; outer kernel is the time authority in external hosting | Monotonic modeled time used to order Platform events and grants. A native Machine advances its cursor. An external kernel grants a bounded interval and commits the returned consumed time. | `mcycle`, wall time, or an implicit instruction count |
| Physical transaction delay | PhysicalAccess/Platform response, consumed by Machine | Nonnegative modeled elapsed duration attached to a completed physical operation. The Machine converts and consumes it exactly once, whether the target response is success or a guest-visible fault. | A request to sleep the Hart or an instruction-retirement decision |
| Host elapsed time | Runner/frontend/host | Measurement for diagnostics, throughput, watchdogs, or an explicitly requested external stop. It is not guest-visible modeled time unless an explicit adapter policy maps it into a Platform input. | `mtime`, virtual time, or deterministic replay time |

### 3.1 Progress vocabulary and counter independence

A normal retired instruction produces one instruction attempt, one completed Hart
turn, and one retirement-progress increment. The Hart/timing profile returns the
`minstret` and `mcycle` deltas required by the selected ISA/profile; the Machine
reports those returned deltas but does not derive or write them. A synchronous
faulting instruction produces one instruction attempt and one completed Hart
turn, enters a trap, and produces no retirement progress; its counter deltas are
returned by the Hart/profile. An accepted interrupt produces one completed
framework Hart turn and one trap entry, but zero instruction attempts and zero
retirement progress; its ISA-visible counter deltas likewise come only from the
Hart/profile. A started simulator-failed turn consumes one finite budget slot,
but is not a completed Hart turn and receives no completed-turn `iss_tick`
charge; the Hart/profile supplies whatever counter facts are valid for the
failure according to its own contract. For an instruction attempt it produces
`InstructionAttempted` progress; for a failed accepted-interrupt entry it
produces no completed `TrapEntered` fact. Any known consumed physical delay is
still accounted for. It leaves the deterministic run non-resumable until the
adapter resolves the failure or the Machine is reset. A WFI instruction is a
normal retired instruction under the selected Hart/profile; the subsequent wait
is not a turn.

The framework relation is intentionally limited to scheduler quantities:

```text
virtual_time_delta = completed_turns * iss_tick
                    + converted_transaction_delay
                    + Platform_idle_advance
mtime               = Platform_clock_map(virtual_time)
```

The Hart/timing profile independently returns `mcycle_delta` and
`minstret_delta`; ADR-0004 does not identify either with turns, `iss_tick`, or
virtual time. A separately named optional **unit-transition functional Hart
timing profile** may return one `mcycle` unit for each completed architectural
transition and one `minstret` unit for each retired instruction, subject to the
selected profile's counter rules. This optional profile is selected by Hart/profile
configuration and is not a Machine identity. A Runner that wants an
instruction-only compatibility limit must express that as a separate run policy
or adapter; it must not relabel `mcycle` or virtual time.

## 4. Machine exchange

The Machine is the one semantic exchange point between Hart execution and outer
run control. The concrete representation is deferred, but every exchange has the
following meaning.

### 4.1 Request/grant contents

A Runner-driven or external-kernel-driven caller supplies the run-control fields
below. Time authority is hosting-specific and cannot be transferred by an
ordinary native grant:

- **Native cursor check:** in native hosting, the Machine owns its current
  virtual-time cursor. A caller may include an expected cursor for a consistency
  check, but a native grant cannot set or rewind that cursor.
- **External start and horizon:** in external-kernel hosting, the kernel supplies
  the authoritative starting cursor and maximum end time (or synchronization
  horizon) for the grant. The Machine uses a local cursor within that grant and
  returns the consumed amount for the kernel to commit.
- **Hart-turn budget:** zero, a finite nonnegative number, or unbounded. The unit
  is always Hart turns as defined in §1.1. An accepted interrupt or a started
  instruction attempt consumes one turn budget slot, so a pending-interrupt storm
  or a failed attempt cannot bypass a zero or finite limit. A failed attempt does
  not receive completed-turn `iss_tick` accounting; any ISA-visible counter deltas
  are supplied by the Hart/profile according to its own failure contract. A
  control-only wait-state re-evaluation is not a Hart turn and never consumes
  this budget.
- **Wait-state re-evaluation:** in a `continue`/`run` exchange, after newly
  admitted inputs are presented to a previously `Waiting` Hart, the Machine must
  issue the control-only grant defined in §1.1. The Hart/profile returns only
  `Runnable` or `Waiting`; this exchange does not fetch, execute, retire, accept
  an interrupt, advance virtual time, consume physical delay, or produce an ISA
  counter delta. It may occur in the same exchange as the input admission,
  including after an idle jump.
- **Absolute virtual-time deadline:** optional. It is an inclusive completion
  bound. A grant without one is not allowed to cross another caller-imposed
  bound; an unbounded grant still stops at mandatory semantic boundaries.
- **Control request:** continue, single-step, request external stop, or request
  quiesce/drain. A control request is sampled at boundaries and never mutates a
  Hart in the middle of a physical transaction.
- **Observation demand:** disabled, or the set of materialized observations and
  delivery guarantees requested by subscribers. The demand can force a precise
  boundary, but absence of demand never removes control facts or changes Hart
  semantics.
- **Accuracy/deadline demand:** precise, or reduced accuracy with explicit finite
  interrupt-latency and time-overshoot bounds. A precise request cannot be silently
  fulfilled by an unbounded block or temporal-decoupling quantum.
- **Admitted input watermark:** when an external source or replay stream is in
  use, the caller supplies only inputs admitted through the synchronization
  boundary. Host threads do not write Platform state directly.

The grant may be shorter than the requested budget or deadline. Returning early
is required when a mandatory boundary is reached; it is not a violation of the
request.

### 4.2 Response contents

The Machine returns, at a coherent boundary:

- per-Hart instruction attempts, retired instructions, accepted interrupt entries,
  trap entries, Hart/profile-returned ISA counter deltas, Hart/profile-reported
  wait/runnable state, and the outcomes of any control-only wait-state
  re-evaluation, including a started attempt that failed before architectural
  completion;
- start and end virtual time, total converted transaction delay, and any
  Platform-only idle advance, kept distinguishable from Hart progress;
- the next known Platform event/input, timer crossing, or grant deadline, if any;
- the current per-Hart state (`Runnable`, `Waiting`, or a terminal/stopped state),
  the run-level progress state (including `NoProgress` when applicable), and the
  lifecycle state (`QuiesceRequested` or `DrainComplete` when applicable);
- all applicable **control facts** in canonical causal order, without selecting a
  primary reason; and
- optional materialized commit/trap observations requested by subscribers, in
  the same semantic order as their transitions.

A response with no optional observation demand is still complete for control and
progress. An observer failure is a control fact; it does not turn an already
committed instruction into an unretired one.

### 4.3 Required observable phases

The following phases are normative observable requirements, not a prescribed
control-flow algorithm. They define which facts and state effects must be visible
at each boundary; an interpreter, block engine, or scheduler may arrange its
internal control flow differently when it produces the same observable contract
under the declared accuracy mode.

For each exchange, the Machine must provide the equivalent of these phases:

1. **Validate the grant and time authority.** A native exchange uses the
   Machine-owned cursor (and may check an expected value, rejecting a mismatch);
   an external exchange validates the kernel-provided start and horizon without
   permitting a backward start outside reset.
2. **Admit current-time inputs.** Admit all Platform and externally admitted input
   events whose timestamp is at or before the cursor. In a `continue`/`run`
   exchange, for each previously `Waiting` Hart to which a newly admitted
   normalized input is presented, the Machine must offer one control-only
   wait-state re-evaluation grant. The Hart/profile alone returns `Runnable` or
   `Waiting`; this is not an architectural transition or Hart turn and consumes
   no turn-budget slot,
   instruction attempt, retirement, framework `iss_tick`, virtual-time advance,
   physical delay, or ISA-visible counter delta. The result is available to the
   later phases in this same exchange, including after a legal idle jump. No
   direct host/device callback may mutate Hart state between synchronization
   boundaries.
3. **Evaluate the boundary facts together.** Evaluate every fact applicable at
   this boundary, including effective external stop, `QuiesceRequested`, zero
   budget, `DeadlineReached`, and `NoProgress` only after current-time input
   admission and any required wait-state re-evaluation have completed. At an idle
   destination, phase 7 repeats that admission and re-evaluation before making
   the same `NoProgress` determination; a pre-re-evaluation `Waiting` report
   alone cannot establish it. The completion-bound check may additionally make
   `DeadlineBlocked` applicable. A control condition found early must not suppress
   another coincident fact.
4. **Honor effective control without starting new work.** An effective external
   stop prevents a new turn. An effective quiesce request stops new turns and
   drains already-started work until it can return `DrainComplete`; that
   lifecycle acknowledgment is not a run-level terminal reason.
5. **Honor a zero budget.** With zero budget, perform no Hart turn, instruction
   fetch, interrupt acceptance, WFI transition, idle clock advance, or
   Platform-event time jump. A required control-only wait-state re-evaluation
   after current-time input admission may still report `Runnable` or `Waiting`,
   because it is none of those actions; it must not perform architectural work
   or any framework/ISA accounting. Return the applicable facts, including
   `BudgetExhausted`, without allowing it to hide same-boundary facts.
6. **Honor a reached deadline.** If the cursor equals the inclusive deadline,
   admit due events and complete any required control-only wait-state
   re-evaluation, then perform no normal Hart turn. Re-evaluation may report
   `Runnable` or `Waiting`, but no normal turn begins at the reached deadline.
   Return `DeadlineReached` together with every other applicable fact.
7. **Handle an idle Machine.** If no Hart is reported `Runnable` after the
   required wait-state re-evaluation, apply the scheduler idle rules in §8. A
   legal idle advance may proceed only to the earliest permitted event or
   deadline. At an idle destination, repeat current-time input admission and
   wait-state re-evaluation in this same `continue`/`run` exchange before
   deciding whether a normal turn can start. If no Hart is Runnable after that
   re-evaluation and no admissible future work exists, expose `NoProgress` as a
   run-level fact without inferring lifecycle `DrainComplete` from it. The
   Machine does not evaluate Hart eligibility or change a Hart's run state while
   handling idle.
8. **Check completion safety before a turn.** If a Hart is Runnable and a
   deadline is present, establish conservative completion bounds for enough
   candidate turns to determine whether one can fit, including each candidate's
   `iss_tick` and any declared or bounded physical delays. Start a candidate only
   when its bound fits the remaining deadline slack. If no Runnable candidate fits,
   do not start one; return `DeadlineBlocked` with the residual slack
   `deadline - current_time` and the relevant candidate bound. With no deadline,
   this deadline-fit check does not apply, but other precise boundary requirements
   still do. If a required precise completion bound cannot be established, return
   a simulator/adapter failure before speculative work unless reduced accuracy was
   explicitly requested with finite bounds.
9. **Grant and receive one boundary result.** After any required wait-state
   re-evaluation, at the selected Hart/profile-provided architectural boundary,
   the Machine grants one normal Hart turn only when the Hart/profile has
   reported `Runnable`, with the admitted normalized inputs. A Hart reported as
   `Waiting` receives no normal turn; its state is the result of the control-only
   re-evaluation (or the previously reported state when no new input requires
   one). The Hart/profile samples its inputs and applies its own eligibility,
   masking, delegation, priority, and trap/debug/WFI rules, then returns exactly
   one architectural transition: accepted interrupt/trap entry, an instruction
   attempt yielding retirement or synchronous trap, Debug Mode/trigger entry
   when implemented, or failure. A control-only wait-state re-evaluation is not
   an architectural transition returned here. A started failure consumes its
   framework budget slot but is not a completed Hart turn; the Machine does not
   fetch, accept, trap, execute WFI, or change Hart state on the Hart's behalf.
10. **Account and admit causal effects.** A control-only wait-state re-evaluation
    has no architectural or framework accounting. For a normal Hart turn,
    consume each returned physical delay exactly once, charge framework `iss_tick`
    only for completed turns when that accounting is selected, record the
    Hart/profile-returned ISA counter deltas without deriving or writing them,
    update Platform time, and append causal Platform facts after the parent
    transition.

11. **Expose the completed boundary.** Deliver requested observations, record any
    delivery or simulator failure, update the grant accounting, and re-evaluate
    all facts made applicable by the transition. Return at a required boundary
    such as single-step, stop, quiesce/drain, deadline, budget, precise event,
    failure, or no-progress. No return path may discard a coincident fact.

The synchronization and observable phases above are the contract; they do not
require one Hart call per phase or an interpreter-shaped loop. A block or
translated engine may internalize or batch phases only if its committed
architectural effects, delay/time accounting, interrupt and deadline boundaries,
and returned facts are observationally equivalent to precise single-step
execution, or satisfy the finite bounds declared for reduced accuracy. It may not
defer an accepted interrupt without that declared bound or fabricate a batch
retirement.

### 4.4 Hosting modes

**Runner-driven native mode** has a Machine-associated scheduler. The Machine
owns the native virtual-time cursor; a grant carries budget, deadline, control,
and observation demand but cannot set that cursor. A caller may provide an
expected cursor for validation only; a mismatch is a simulator/adapter failure
and cannot overwrite the Machine-owned cursor. The Runner submits grants and
receives the same response described above; it may choose another grant after
classifying or inspecting the response.

**External-kernel mode** uses the same exchange. The external kernel owns global
simulation time and the outer execution thread. It grants an authoritative start
time and a maximum end time (or a synchronization horizon); the Machine uses a
local cursor inside that grant and returns consumed time, facts, next-event
information, and whether it reached the grant boundary. A start earlier than the
Machine's last committed virtual time, except as part of reset, is an
adapter/simulator failure; the Machine must not rewind to honor it. The kernel
commits global time only from the returned amount. The Runner remains the
ruscv-sim adapter and classifier; it does not need to own `sc_start`, an HDL loop,
or any other external kernel API.

A Machine must not advance the external kernel's global time behind its back. A
native scheduler must not invent a second Hart execution engine or treat a grant
as ownership of the Machine cursor. Both modes use the same input-admission,
control-only wait-state re-evaluation, normal-grant boundary, delay rules,
Hart/profile WFI outcomes, deadline checks, and fact ordering. Hart/profile
eligibility, masking, delegation, architectural priority, trap/debug transitions,
and ISA-visible counter behavior remain outside the Machine exchange.

## 5. Modeled time and physical delay

### 5.1 Framework `iss_tick` policy and optional Hart timing profile

The baseline framework uses a configured abstract duration called one `iss_tick`.
This is scheduler accounting, not an ISA-visible counter rule:

- The virtual-time cursor advances by one `iss_tick` for each completed Hart turn:
  an instruction retirement, a synchronous architectural trap entry, or an
  accepted interrupt trap entry. A failed turn is not a completed turn and gets
  no completed-turn `iss_tick` charge.
- A completed WFI transition receives the normal one-`iss_tick` charge when this
  framework policy is selected. The subsequent `Waiting` interval receives no
  normal per-step Hart turn or `iss_tick` charge. After newly admitted inputs,
  a required control-only wait-state re-evaluation may invoke the Hart/profile
  solely to return `Runnable` or `Waiting`; it consumes no turn-budget slot,
  instruction attempt, retirement, `iss_tick`, virtual-time advance, physical
  delay, or ISA-visible counter delta. The Machine does not invoke the Hart for
  an architectural turn while it reports `Waiting`.
- Every physical transaction contributes its converted nonnegative delay once,
  after that transaction completes. Delays from multiple accesses in one Hart
  turn are accumulated in their semantic completion order. A Platform event whose
  due time falls inside an in-flight turn is not delivered mid-turn; it is
  admitted at turn completion, with its due time retained separately from its
  effective boundary time.
- A Platform-only idle jump advances virtual time directly to the next permitted
  event or grant deadline. It does not increment instruction attempts or Hart
  turns, does not invoke the Hart, and does not infer or fabricate any ISA
  counter delta.
- The default functional mapping is one virtual-time tick to one Platform
  `mtime` tick. This is a reproducible logical-clock choice, not a hardware
  frequency claim. A configured clock ratio may replace it.
- A simulator failure does not create a completed Hart turn or a fabricated
  retirement. A started failed turn consumes one finite turn-budget slot, but it
  does not add `BudgetExhausted` as the return story merely because that slot was
  the last one. It reports an `InstructionAttempted` fact when the failed turn
  began as an instruction attempt, together with any known attempted work and
  consumed delay, then stops the deterministic run in a non-resumable state until
  the adapter resolves the failure or the Machine is reset.

The framework policy intentionally relates only scheduler quantities:

```text
virtual_time_delta = completed_turns * iss_tick
                    + converted_transaction_delay
                    + Platform_idle_advance
mtime               = Platform_clock_map(virtual_time)
```

The Hart/timing profile independently returns `mcycle_delta` and `minstret_delta`
for each architectural transition. ADR-0004 reports those deltas but neither
computes nor writes them. A configuration may explicitly select the separately
named **unit-transition functional Hart timing profile**: that Hart/profile may
return one `mcycle` unit for each completed architectural transition (including an
accepted interrupt entry and retired WFI) and one `minstret` unit for each retired
instruction, subject to its ISA/profile counter rules. This optional Hart profile
is not the Machine's identity, and another profile may return different deltas;
physical delay and idle advance never silently become ISA counter updates. A
Runner that wants an instruction-only compatibility limit must express that as a
separate run policy or adapter; it must not relabel `mcycle` or virtual time.

### 5.2 Units, precision, and conversion

A Machine configuration declares the canonical virtual-time unit and its supported
precision. Physical and external-kernel delays are converted before they enter the
cursor:

1. exact conversion is used when the source unit is representable in the
   canonical timebase;
2. otherwise a positive delay is rounded **up** to the next canonical tick, while
   zero remains zero; and
3. conversion overflow, a negative delay, or an otherwise malformed annotation
   is a simulator/adapter failure, not a negative or wrapped clock update.

The round-up rule prevents a real modeled delay from disappearing and makes a
precise deadline conservative. A richer timebase may use exact rational/fixed
point accumulation, provided it gives the same monotonic no-loss guarantee. The
chosen conversion and any rounding remainder are part of the run configuration
or returned diagnostic accounting; they are not inferred from host clock
resolution.

Platform `mtime` conversion uses a declared clock mapping. A mapping may be exact
or use an integer ratio with retained remainder so repeated advances do not drift.
Normal clock advancement never decreases `mtime`. Reset establishes a new initial
value. `mtimecmp` is compared in Platform time and may move independently when an
MMIO write changes it. A timer source is asserted whenever the selected Platform
contract says the `mtime >= mtimecmp` condition is true; the assertion is updated
at the same synchronization boundary as the clock advance.

### 5.3 Delay consumption by outcome

The Hart does not sleep on a delay annotation. The Machine/outer scheduler consumes
it as modeled elapsed time.

| Physical response | Architectural result | Delay rule |
| --- | --- | --- |
| Successful access | Hart may complete its transition and retire if all other semantics succeed | Consume the entire reported delay exactly once. |
| Guest-visible target/device fault | Hart applies the original access kind's architectural fault and enters trap; the instruction does not retire | Consume the entire reported delay exactly once, including a successful earlier page-table/A-D transaction in the same attempt. |
| Known adapter/transport failure before completion | No invented guest trap or success | Consume only the delay explicitly marked as elapsed/committed before failure; if a turn was started, consume its budget slot without charging a completed turn; then return `SimulatorFailure`. |
| Unknown completion or partial transport result | Architectural state after the operation is not trusted | Preserve known committed delay and facts, do not retry or roll back, report time/state uncertainty, and require adapter resolution or reset before another deterministic grant. |

A delay already consumed is never undone because a later access faults or a Runner
chooses a different primary reason. If a backend violates a declared deadline
bound by reporting an unanticipated delay, the completed facts remain ordered and
the response includes the overshoot plus `SimulatorFailure`; rollback is not a
baseline requirement. A started turn that fails is not converted into a completed
Hart turn: its known consumed delay still advances modeled time exactly once, but
it contributes no completed-turn `iss_tick` charge and does not imply any ISA
counter delta; it leaves the run non-resumable
until adapter resolution or reset. In this record, every reference to reset as
failure recovery is subject to §12.2: reset is not a way to bypass unresolved
in-flight work or permit a late completion to mutate a fresh run.

A missing delay annotation means zero delay under the minimal ISS policy. A richer
profile must explicitly select a missing-delay policy; the Hart must not guess one.
Host elapsed time is never added to this accounting unless an adapter explicitly
turns it into an admitted external control/input event.

## 6. Interrupt contract

### 6.1 Source assertion, pending state, and ownership

Interrupt handling has three distinguishable stages:

1. **Source assertion:** a Platform source becomes active because of a timer,
   device condition, software request, external input, or another modeled event.
   The Platform/controller owns source levels, queued edge tokens, controller
   priority, claim/complete state where applicable, and the wiring target. The
   exact CLINT/PLIC map is deferred.
2. **Normalized presentation:** Machine admits timestamped normalized interrupt
   inputs at a synchronization boundary. Each admitted edge remains a distinct
   Platform fact and input event even when the selected Hart profile exposes only
   a Boolean architectural pending bit. A level source remains presented while
   its level is active; deasserting a level removes the source condition if no
   architectural latch requires it, while deasserting an edge source does not
   erase already queued Platform tokens.
3. **Architectural pending and acceptance:** the Hart owns only its
   profile-defined architectural pending bits, enables, delegation state, and
   architectural cause priority among the normalized inputs presented to it. At
   a pre-fetch boundary it evaluates those inputs and accepts an eligible cause,
   entering the architectural trap path. It does not evaluate
   Platform/controller priority or perform controller claim/complete; those
   operations remain in the Platform/controller domain.

Pending is not acceptance. A source that the Hart/profile reports as masked or
lower priority remains observable as pending and is not reported as an accepted
interrupt. A level source that remains asserted may become pending again after an
acceptance. Platform/controller edge queues are never collapsed into one Boolean
fact, even if Hart architectural pending state is Boolean. A source may be
reported as asserted even when it is not yet eligible, and accepting a Hart
interrupt does not by itself claim or discard a Platform token unless the
Platform/controller contract explicitly defines that operation.

The Platform/controller resolves controller-specific source priority and claim
before it presents normalized inputs; the Hart/profile applies the selected
architectural priority among the presented causes. ADR-0004 supplies no numeric,
admission-sequence, or other fallback tie-break for architectural causes. If a
selected profile permits an otherwise unspecified tie, that profile must define
how it is resolved; the Machine only preserves the resulting Hart decision and
keeps source identity/sequence for Platform fact ordering and diagnosis. These
rules do not prescribe a PLIC register layout or a container iteration order.

### 6.2 Sampling and acceptance boundary

At every precise grant boundary the Machine first admits all Platform events whose
modeled timestamp is at or before the current cursor. If that admission presents
new normalized inputs to a previously `Waiting` Hart in a `continue`/`run`
exchange, the Machine first offers the control-only wait-state re-evaluation
specified in §8.2. The Hart/profile alone returns `Runnable` or `Waiting`; this
exchange is not an instruction turn. Only a `Runnable` result, after ordinary
budget, deadline, and control checks, permits the Machine to offer one normal turn
at the architectural boundary supplied by that Hart/profile. A `Waiting` result
receives no normal turn. The Hart/profile samples normalized inputs and applies the
selected ISA and debug rules; the Machine does not sample eligibility, choose an
architectural cause, or perform a trap/debug/WFI transition.

- If the Hart/profile returns an accepted interrupt, that transition enters trap
  before instruction fetch. No instruction attempt starts, and the Machine does
  not begin a fetch after the accepted-interrupt result. The transition consumes
  one framework Hart-turn budget slot and is returned with its Hart-owned trap and
  counter facts; no `minstret` delta is inferred by the Machine.
- If the Hart/profile returns an instruction attempt, the attempt may retire,
  enter a synchronous trap, enter Debug Mode/trigger halt when implemented, or
  fail according to ADR-0001 and the selected profile. An interrupt that becomes
  asserted while the attempt is in flight is not an asynchronous Machine
  preemption; its handling at a later Hart boundary follows the profile.
- If an interrupt, synchronous breakpoint/exception, trigger, or other
  architectural/debug condition could compete at one boundary, the selected
  Hart/profile decides which single architectural transition occurs. The Machine
  grants the boundary and returns that result; it has no interrupt-over-breakpoint
  or other framework winner rule. Unselected Platform inputs and control facts
  remain non-lossy where applicable.
- If a synchronous exception and a newly admitted interrupt are both relevant to
  an in-flight instruction, the Hart/profile applies the selected ISA ordering
  and returns one transition; the Machine does not arbitrate between them or
  fabricate a second transition.

Trap-entry effects, saved PC/cause, privilege transitions, debug state, WFI state,
and ISA-visible counter deltas remain Hart/profile-owned
under ADR-0001 and the selected profile. ADR-0004 fixes only input admission,
the grant/sampling slot, framework budget/`iss_tick` accounting, and the return
of the Hart result.

### 6.3 Precise versus reduced-accuracy execution

An optimized block or translated execution strategy must be observationally
equivalent to single-step execution under the declared accuracy mode. The
following is the required observable ordering, not an identical control-flow
algorithm:

```text
admit due Platform inputs
  -> for a previously Waiting Hart with newly presented inputs:
     control-only wait-state re-evaluation
     -> Hart/profile returns Runnable or Waiting
  -> if Runnable and budget/deadline/control permit:
     grant Hart at its profile-provided architectural boundary
     -> Hart/profile returns exactly one transition
        (accepted interrupt, instruction attempt/trap, Debug Mode, or failure)
  -> consume delay and admit causal events
  -> expose the next boundary and all applicable facts
```

In precise mode, the resulting committed architectural effects, per-instruction
observations when requested, delay/time accounting, interrupt and deadline
boundaries, and returned fact order must match single-step execution. A block may
use conservative lookahead, internal batching, or another control flow, but it
must not defer an accepted interrupt, stop, or required time boundary. Reduced-
accuracy execution is permitted only for a caller that explicitly requests it. It
must declare a finite maximum interrupt latency (in Hart turns and/or virtual
time) and a finite maximum deadline overshoot if applicable. It may observe a line
at block exit rather than retroactively interrupting an earlier instruction, but
must return the declared bound and the fact that reduced accuracy was used. An
unbounded hidden block is not a conforming implementation.

## 7. Budgets, deadlines, and mandatory early returns

### 7.1 Budget semantics

The Hart-turn budget is a budget of started turn slots, while framework
`iss_tick` accounting uses only completed Hart turns:

- **Zero:** admit already-arrived inputs/events at the current boundary if needed
  for reporting, but perform no Hart turn, instruction fetch, interrupt
  acceptance, WFI transition, idle clock advance, or Platform event-time jump.
  Return a `BudgetExhausted` fact. The admitted input remains represented for the
  Hart/profile; the Machine does not evaluate its eligibility or accept it.
- **Finite N:** start at most N turn slots. If a turn retires an instruction,
  enters a trap, or accepts an interrupt, finish all causal delay and
  Platform-event accounting for that completed turn, append the resulting facts,
  then return `BudgetExhausted` before starting slot N+1. If a turn started in
  one of those slots fails as `SimulatorFailure`, consume the slot and report the
  attempted progress when it was an instruction attempt, together with known
  delay, but do not add `BudgetExhausted` merely because that failed slot was the
  last one; the failure is the return/control fact and the run is non-resumable
  until resolution or reset.
- **Unbounded:** no count limit is imposed, but deadlines, stop requests, precise
  event boundaries, single-step, failures, and no-progress still force return.

A single-step control request is a one-turn budget with a `SingleStepBoundary`
fact, including when that one turn is an accepted interrupt entry. It is not
necessarily one retired instruction. If the selected Hart is `Waiting`,
single-step returns `Waiting` plus `SingleStepBoundary` without an idle jump,
normal turn, wait-state re-evaluation, or modeled-time advance; `continue`/`run`
may idle-jump a wholly waiting Machine under §8.

### 7.2 Deadline semantics

A deadline is an absolute virtual-time value, not a number of instructions and
not host wall time. The bound is inclusive for completion:

- if `now == deadline`, any required control-only wait-state re-evaluation may
  report `Runnable` or `Waiting`, but no normal Hart turn begins;
- a known-cost turn may begin only when its conservative completion bound is
  `<= deadline`;
- a turn that completes exactly at the deadline is valid, and the Machine admits
  all Platform events due at that timestamp before returning `DeadlineReached`;
- if the next known idle event/input is after the deadline, an idle Machine may
  advance to the deadline and return `DeadlineReached`, without retiring a fake
  instruction; and
- if precise deadline safety cannot be established because a required cost/delay
  bound is unavailable, the Machine returns a simulator/adapter failure before
  speculative work, unless the caller explicitly selected reduced accuracy.

If the current time is before the deadline but every Runnable Hart's
conservative completion bound exceeds the remaining slack, no turn is started.
The Machine returns a `DeadlineBlocked` fact with
`residual_slack = deadline - current_time` and the relevant candidate bound. This
is distinct from `DeadlineReached`: the cursor remains before the deadline, no
Runnable Hart is skipped by an idle jump, and no fake progress is reported. A
precise request with no available completion bound instead fails before
speculative work as described above, unless reduced accuracy was explicitly
selected.

A timer or input event at the same timestamp as the deadline is not lost. It is
admitted and included in the response before `DeadlineReached`; a required
control-only wait-state re-evaluation may report `Runnable` or `Waiting`, but no
normal Hart turn is started after the deadline in that exchange.

### 7.3 Mandatory early returns

Regardless of budget, a Machine must return at the next coherent boundary for:

- an effective external stop or quiesce/drain request;
- budget exhaustion or an inclusive deadline, including `DeadlineBlocked` when
  no Runnable Hart can legally fit before the deadline;
- a requested single-step boundary;
- a precise interrupt or Platform event boundary that cannot be crossed safely;
- a materialized-observation demand that requires the response now;
- Platform exit, a terminal guest trap under the active trap policy, Hart Debug
  Mode, observer failure, or simulator/adapter failure; and
- `NoProgress` after current-time input admission and any required wait-state
  re-evaluation leave no Hart `Runnable` and no admissible future event to
  advance to.

The list describes return conditions, not a one-value result enum. `DrainComplete`
is a lifecycle acknowledgment after an effective quiesce/drain request, not an
automatic terminal return reason. All applicable facts are returned together.

## 8. WFI, waiting, runnable, no-progress, and lifecycle drain state

### 8.1 WFI and profile-owned waiting transition

WFI legality and behavior belong to the selected Hart/profile, not to the
Machine. At a granted architectural boundary, the Hart/profile samples its
admitted inputs and applies the selected ISA and debug rules:

1. If the profile accepts an interrupt before WFI fetch, it returns that accepted
   interrupt/trap transition; WFI does not retire.
2. Otherwise the profile determines whether WFI is illegal (including any `TW`
   rule), a legal no-op, a stall/wait operation, or another profile-defined
   transition. When the profile implements waiting semantics, a WFI attempt
   retires once and the Hart/profile returns the instruction progress and
   ISA-visible counter deltas for that transition.
3. After a waiting WFI transition, the Hart/profile evaluates its own
   locally-enabled wake predicate and returns `Runnable` when it may receive a
   turn, or `Waiting` when it remains stalled. The Hart/profile also owns the
   associated architectural state transition and counter deltas. It is never both
   waiting and executing.

The selected profile may allow WFI to resume for any reason or implement it as a
NOP, and may impose privilege behavior. A profile that treats WFI as a NOP must
say so in Hart policy rather than silently spinning in the scheduler. A profile
that implements waiting semantics must consume the applicable RISC-V WFI/TW and
local-enable rules; ADR-0004 neither repeats an ISA priority table nor chooses
between them.

There is no framework masked-pending WFI wake policy. The Machine admits
normalized Platform inputs and may account for Platform time, but it does not
mark a source as a wake source, evaluate whether an interrupt is masked or
locally enabled, or change a Hart's wait state. Platform/controller sources may
provide inputs (including any profile-defined wake-capable event); the
Hart/profile alone decides WFI legality, NOP/stall behavior, local wake, state
transition, and counter deltas, then returns `Runnable` or `Waiting`.

### 8.2 Runnable, no-progress, and lifecycle drain states

**Control-only wait-state re-evaluation.** After a `continue`/`run` exchange
admits new normalized inputs for a Hart that previously reported `Waiting`, the
Machine must offer the wait-state re-evaluation grant from §1.1 before deciding
whether the run is idle or can start a normal turn. The input connection selects
which Harts receive the offer; the Machine neither evaluates wake eligibility nor
changes Hart state. The Hart/profile alone returns `Runnable` or `Waiting`. This
grant may occur in the same exchange as admission, including
after an idle jump, and has none of the turn, architectural, framework-time, or
ISA-counter effects listed in §1.1. A `Runnable` result does not itself start
work: phases 8 and 9 still apply budget, deadline, and control checks.

- **Runnable:** the Hart/profile reports that the Hart can receive a turn. The
  Machine may grant a turn, and the Hart/profile then decides whether to accept
  an interrupt or attempt an instruction.
- **Waiting:** the Hart/profile reports that the Hart has entered or remains in a
  waiting state. Waiting cannot receive an ordinary instruction turn until the
  profile returns `Runnable`; a newly admitted input causes the control-only
  re-evaluation above, not a Machine-inferred state transition. Waiting does not
  consume a framework turn budget slot or advance time by itself; it is neither
  `NoProgress` nor `DrainComplete` by itself.
- **Stopped/terminal:** the Hart or run has been halted by a terminal architectural
  or control fact. Its state is reported; it is not selected by a normal grant.
- **NoProgress:** only after current-time input admission and any required
  wait-state re-evaluation, no Hart is reported `Runnable` and no admissible
  future Platform work exists. Waiting Harts may remain in the Machine.
  `NoProgress` is a run-level fact (idle with no future work), not a lifecycle
  state and not permission to mutate the Machine.
- **QuiesceRequested:** an effective explicit quiesce/drain request has stopped
  new turns while already-started work is being drained. It is a lifecycle state,
  not a run-level stop reason.
- **DrainComplete:** the requested drain has completed with no Hart turn,
  physical transaction, or observation delivery in flight. Lifecycle mutation is
  legal in this state, even if a Hart would otherwise be Runnable; the state does
  not mean that the run has made no progress or that it must terminate.

If one Hart is reported `Runnable`, the Machine must not idle-jump merely because
another Hart is reported `Waiting`. If all Harts are reported `Waiting` and a
known timer/input/Platform event exists, `continue`/`run` may advance to the
earliest such event and admit its inputs. In that same exchange, each previously
`Waiting` Hart to which the admitted input is presented receives the control-only
wait-state re-evaluation above and the Hart/profile returns `Runnable` or
`Waiting`; the Machine does not wake or mutate the Hart directly. If a Hart
returns `Runnable`, a normal turn may follow in that exchange only after the
ordinary budget, deadline, and control checks. If all Harts remain `Waiting` and
no admissible future work exists, it returns `NoProgress` rather than polling
WFI. Thus `NoProgress` can be concluded only after applicable current-time input
admission and required wait-state re-evaluation have left all Harts `Waiting`.
An explicit quiesce/drain request returns its `DrainComplete` acknowledgment only
after the lifecycle drain, independently of `NoProgress`.

### 8.3 Legal idle jumps

An idle jump is legal only when no Hart is reported `Runnable` and no in-flight
operation exists, and only for `continue`/`run` rather than a single-step
request. The destination is the minimum of:

- the earliest known timer compare crossing or other Platform event;
- the earliest admitted external/replay input timestamp;
- the external-kernel synchronization/grant end; and
- the caller's virtual-time deadline.

A single-step request for a Waiting Hart returns `Waiting` plus
`SingleStepBoundary` without this jump, a normal turn, or any modeled-time
advance. The Machine must not jump over an earlier event or invent an
instruction, retirement, Hart turn, or ISA counter delta during the jump. At the
destination it advances `mtime`, asserts due level sources, enqueues due edge
sources, and records all Platform input/event facts. It does not mark wake
sources or change any Hart run state. In the same `continue`/`run` exchange,
each previously `Waiting` Hart to which a newly admitted input is
presented receives the control-only wait-state re-evaluation; the Hart/profile
alone returns `Runnable` or `Waiting`, with no turn or accounting. If it returns
`Runnable`, the normal grant remains subject to the checks in phases 8 and 9.
An already-due event has destination `now` and requires no positive jump.

## 9. Platform events, exit, and causal commit order

A Platform event is a fact emitted by Platform state advancement, an MMIO/device
operation, an external input, or a host service. It carries an occurrence/due time
when one is known and an effective boundary time at which it becomes observable.
An event due during an in-flight turn is effective when that turn completes; it is
not an asynchronous preemption. A Platform event is not automatically a Runner
stop. The Machine carries it with the Hart transition that caused it or with the
Platform admission that produced it.

A successful physical write that requests a Platform exit is ordered as:

```text
physical write accepted -> Hart architectural store completes
-> instruction retires and counters/observation update
-> Platform emits PlatformExit with the parent transition provenance
```

Thus a `tohost`/HTIF-style exit cannot erase a successful store or make a retired
instruction appear unretired. A target faulting write emits a guest-visible fault
instead of a successful exit; an adapter failure with unknown write completion
emits `SimulatorFailure` and never fabricates either result.

Causal Platform events are admitted after their parent transition at the same
effective boundary time. Independent events that were already due are admitted
before any required control-only wait-state re-evaluation and before the next
Hart/profile architectural sample. A re-evaluation result precedes any normal
transition it permits. This rule makes the interrupt input visible to the next
boundary without allowing it to preempt the operation that caused it.

## 10. Non-lossy facts, deterministic ordering, and primary reason

### 10.1 Fact categories

The Machine returns an ordered, non-lossy collection of facts. The representation
may be a list, set plus sequence metadata, or another structure later; the
semantics are the same. Facts include, as applicable:

- `InstructionRetired` and `InstructionAttempted` progress;
- `TrapEntered`, with synchronous versus interrupt cause and Hart provenance;
- interrupt source assertion, pending, deassertion, Hart/profile-reported wake
  state, wait-state re-evaluation result, and acceptance;
- timer/Platform events and `PlatformExit`;
- `BudgetExhausted`, `DeadlineReached`, `DeadlineBlocked`,
  `SingleStepBoundary`, and `ExternalStop`;
- Hart Debug Mode or trigger halt when that feature exists;
- observer/reporting failure;
- simulator/adapter failure, including unknown completion or deadline-safety
  failure;
- lifecycle `QuiesceRequested` state and `DrainComplete` acknowledgment; and
- run-level `NoProgress` (idle with no admissible future work).

An interrupt accepted as a normal architectural transition is a fact but is not a
terminal stop in the minimal Runner policy. An input that the Hart/profile reports
as pending but not accepted is not renamed as an acceptance. `DrainComplete` confirms lifecycle mutation readiness
only; it is not an automatic run termination or a substitute for `NoProgress`.
A fact is never removed because another fact is selected as primary.

### 10.2 Canonical ordering

Facts are ordered by effective boundary time, causal edges, and stable identities,
not by thread completion, hash-map order, or callback arrival order. An event due
inside an atomic turn may retain an earlier occurrence/due time for diagnostics,
but its effective boundary time is the turn's completion time and it cannot sort
before the parent transition. The canonical order is:

1. increasing effective boundary timestamp;
2. for one timestamp, causal predecessors before their descendants;
3. at a boundary, Platform/input admission before any required control-only
   wait-state re-evaluation, and re-evaluation before the Hart/profile's normal
   architectural sampling at its granted boundary;
4. the single Hart/profile transition (interrupt acceptance or instruction
   outcome) before its causal Platform event;
5. completed transition/event facts before the boundary facts that caused the
   exchange to return (`SingleStepBoundary`, budget, deadline including
   `DeadlineBlocked`, effective stop, `NoProgress`, or the
   `QuiesceRequested`/`DrainComplete` lifecycle facts);
6. for otherwise independent Platform facts, stable Platform source identity then
   admitted source sequence; and
7. for otherwise independent Hart transitions, ascending stable Hart ID then the
   Hart's local transition sequence.

A causal event inherits its parent's position and is ordered immediately after the
parent's completed architectural effects, subject to any earlier timestamped
Platform event that must be admitted first. At one timestamp, all due timer
levels are updated before the ordered Harts sample them; Hart 0 accepting a timer
interrupt therefore cannot prevent Hart 1 from seeing its independently eligible
timer input. If two transitions contend for a shared Platform effect, the effect
is committed in this same canonical order or the configuration is rejected as
unable to provide deterministic semantics.

This is a required observable order, not a required scheduler algorithm. A
round-robin scheduler, event queue, batched interpreter, or parallel scheduler
may be used if its committed facts and shared-state effects are equivalent to the
order above.

### 10.3 Primary-reason policy

The Machine does not select a primary reason. After it has collected and ordered
all facts for a response, the minimal Runner policy selects the first applicable
terminal category by this explicit rank:

1. simulator/adapter failure;
2. observer/reporting failure;
3. effective external stop request;
4. Hart Debug Mode or trigger halt;
5. requested single-step boundary;
6. successful Platform exit;
7. terminal synchronous guest exception or breakpoint under the active
   `stop-on-synchronous-trap` policy;
8. virtual-time deadline (`DeadlineReached` or `DeadlineBlocked`);
9. Hart-turn budget exhaustion; and
10. run-level `NoProgress` (idle with no admissible future work).

`QuiesceRequested` and `DrainComplete` are lifecycle acknowledgments and do not
participate in this rank. `DrainComplete` therefore cannot become a terminal
reason merely because lifecycle mutation is now legal. `DeadlineBlocked` uses the
same virtual-time-deadline rank as `DeadlineReached`, while preserving the fact
that the cursor remains before the deadline and reporting its residual slack.
`NoProgress` is primary at rank 10 only when the active Runner policy treats idle
with no future work as terminal; otherwise it remains a returned control fact
while the caller may await newly admitted input. Accepted interrupts do not stop
by themselves. The minimal ISS policy continues
after accepted interrupts and treats every synchronous `TrapEntered` (including a
breakpoint exception) as terminal. A Runner may explicitly select a different
trap-continuation policy, but it must report that policy and must not discard the
trap fact. Platform exit outranks a coincident budget because
the guest completed its causal exit operation. Deadline outranks budget because
its time safety is the stronger bound. External stop outranks a coincident guest
exit because it records the user's explicit control request; both facts remain.

The rank is presentation policy, not architectural precedence. For example, a
successful instruction, `PlatformExit`, `BudgetExhausted`, and an external stop
may all be present after one final boundary; the Runner reports external stop as
primary under this policy while preserving the exit and budget facts and the
retired instruction.

## 11. Multi-Hart determinism and conditional replay

### 11.1 Same-time Harts

Every Hart has a stable semantic Hart ID. For N Harts sharing a Platform:

- Platform clock advancement and due-source updates happen once for the shared
  timestamp before any wait-state re-evaluation or normal Hart/profile
  architectural sampling.
- Independent Hart wait-state re-evaluations and normal transitions at the same
  timestamp are canonically ordered by Hart ID and each Hart's local transition
  sequence, after already-admitted Platform facts; a re-evaluation result is
  available before that Hart's normal transition is considered.
- Independent Hart transitions at the same timestamp are canonically ordered by
  Hart ID and each Hart's local transition sequence, after already-admitted
  Platform facts.
- A transition's physical effects, retirement/trap facts, and causal Platform
  events form one ordered unit. Another Hart cannot observe a shared effect before
  that unit's commit point.
- The scheduler is not required to run Harts serially in its implementation, but
  parallel execution must preserve the canonical commit order or prove that the
  effects commute. Host thread scheduling must not choose the guest-visible order.
- An interrupt accepted by one Hart does not clear another Hart's pending source
  unless the Platform/controller contract explicitly makes it a claimed shared
  source. A shared source's claim/complete semantics belong to Platform, not to
  Hart ID iteration.

The exact fairness algorithm, quantum size, and inter-Hart memory/DMA coherence
mechanism are deferred. The determinism rule is not deferred: an unsupported
combination must be rejected rather than silently produce host-order-dependent
facts.

### 11.2 Conditional replay input ordering

This ADR does not promise a replay file format. If deterministic replay is offered,
all asynchronous host inputs that can affect guest-visible state must first be
admitted as timestamped Platform events at a Machine synchronization boundary.
Each input carries a stable source identity and admission sequence. The canonical
ordering is `(modeled timestamp, source identity, admission sequence)` for
independent inputs, with causal ordering taking precedence. Same-timestamp inputs
therefore have one repeatable order, and an input cannot arrive by mutating a
Hart or device from an arbitrary host thread.

If no replay mode is selected, host arrival order may be nondeterministic and is
not converted into a false deterministic claim. A replay-capable adapter must
record the admitted order it replays, not merely the wall-clock order in which
host threads happened to receive data.

## 12. Synchronization, quiesce, and drain

### 12.1 Required synchronization points

A Machine synchronizes and exposes a boundary before a Hart can observe any of the
following:

- a newly asserted/queued interrupt or timer crossing;
- an external/replay input;
- a non-local physical transaction result or delay;
- a Platform event or exit;
- a debugger, trigger, stop, or quiesce request;
- a deadline or precise observation demand; or
- a DMI/translation/block-execution invalidation that can change a result.

A native scheduler may combine adjacent points when the resulting committed order
and declared precision are identical. An external kernel may use its own delta
cycles or synchronization primitive; the Machine contract remains the same.

The baseline is **no rollback**. A scheduler must use conservative grants/lookahead
when it needs a precise bound. It may use reduced accuracy only with the declared
finite bounds in §6.3 and §7.2. Completed architectural effects and consumed
modeled delay are never undone to honor a later stop or to retry an unknown
transaction.

### 12.2 Quiesce and drain

A quiesce request takes effect at the next coherent boundary. The Machine then:

1. stops starting new Hart turns and new Platform transactions;
2. completes/drains the already active atomic transaction and any already-accepted
   observation delivery, or reports a failure if completion is unknown;
3. admits and returns all facts caused by that work;
4. confirms that no Hart turn, physical transaction, callback, or observation
   delivery remains in flight; and
5. exposes a `DrainComplete` lifecycle acknowledgment to the Runner or external
   kernel.

Only after that acknowledgment may lifecycle operations such as reset, image
installation, Platform composition changes, debugger memory/register mutation, or
teardown change architectural or Platform state. A future checkpoint/restore
operation must use the same drain boundary and must invalidate any cached
translation, compiled block, DMI, or Hart/profile-derived interrupt state that its
implementation uses. The checkpoint representation itself is deferred.

**Recovery after unknown completion.** A failed drain does not grant
`DrainComplete`. Before retrying drain, the adapter must establish that every
started operation has either finished or been conclusively terminated, with no
remaining transaction, callback, or late effect able to reach the composed state.
Merely timing out, requesting cancellation, disconnecting a callback, or clearing
an error flag is not that evidence. If the adapter cannot establish this
condition, the Machine remains failed: ordinary reset, mutation, teardown and
further deterministic grants remain unavailable. This contract provides no
force-reset exception or force-reconstruction API.

Once the adapter establishes that condition, Machine may complete drain without
reissuing the uncertain transaction. `DrainComplete` then certifies absence of
in-flight work, not correctness of the prior run's uncertain state. Resuming that
run additionally requires adapter resolution of its state/time uncertainty;
otherwise a coordinated fresh reset must restore the promised initial state
before any new deterministic grant. A backend unable to restore that state must
reject fresh reset. The failed outcome and known prefix remain failure evidence;
recovery must not retrospectively fabricate retirement, trap entry, or successful
Platform exit for the uncertain operation.

Quiesce is not an implicit reset, and a waiting Hart is not an in-flight Hart.
`DrainComplete` is independent of run-level `NoProgress`: a drained Machine may
still contain Runnable Harts whose next turn is merely forbidden until a new
control request, while a Machine can report `NoProgress` without thereby granting
lifecycle mutation. An external kernel must hold or explicitly coordinate global
time while a Machine is being drained; it must not call into the Machine
concurrently with mutation.

## 13. Alternatives considered

### A. Treat one instruction as one architectural cycle

Rejected. It conflates `mcycle`, `minstret`, Hart attempts, transaction delay, and
Platform time, making WFI and external-kernel timing incorrect. The minimal ISS
uses an explicit abstract tick policy instead.

### B. Let the Hart poll interrupts opportunistically

Rejected. Polling only at Runner loop boundaries or block exits can lose precise
interrupt entry and makes latency depend on the chosen execution strategy. The
Machine therefore grants at the Hart/profile-provided architectural boundary;
the profile owns the sample and reduced accuracy must declare a finite bound.

### C. Return only one stop reason

Rejected. A final store can retire, emit Platform exit, exhaust a budget, and
coincide with a user stop. Collapsing those facts loses evidence and makes
classification order-dependent. The Machine returns facts first; the Runner
selects a primary reason second.

### D. Drive guest time from host wall time

Rejected. Wall time is variable, hard to replay, and unrelated to guest progress.
It remains an observation/watchdog input unless explicitly admitted as a control
source.

### E. Use rollback to make deadlines exact

Rejected as a baseline. Rollback complicates device side effects, host services,
observers, and external kernels. Conservative grants provide precision without
requiring rollback; reduced accuracy is explicit when conservative bounds are not
available.

### F. Spin WFI one instruction at a time

Rejected. It consumes budgets and host work while no architectural progress is
possible, and it can prevent timer/input admission when time is only advanced
by execution. Waiting plus legal idle jumps and a control-only Hart/profile
re-evaluation after input admission are the contract.

### G. Fix a scheduler algorithm or quantum in the ADR

Rejected. The observable boundary and same-time commit order are architectural
contracts; round-robin, event-driven, block, and parallel strategies remain
replaceable implementation choices.

## 14. Consequences

### Positive

- Interrupt input admission and the Hart/profile-provided trap boundary are
  stable across interpreter, block, native, or external-kernel hosting without
  moving architectural decisions into the framework.
- Hart/profile-returned `mcycle`/`minstret`, Platform `mtime`, Machine virtual
  time, physical delay, and host elapsed time cannot be accidentally substituted
  for one another.
- Exact zero/finite limits and absolute deadlines can be implemented without
  retroactive unretirement or rollback.
- WFI can let a Hart/profile report genuine waiting while the Machine idles and
  advances Platform time to a timer/input event with no fake instruction progress;
  the required control-only re-evaluation then closes the loop without a Machine
  wake predicate.
- Exit, trap, debug, budget, deadline, observer, and simulator facts remain
  available for diagnosis and deterministic Runner classification.
- Stable same-time ordering gives N-Hart and replay-capable implementations a
  semantic target without freezing their scheduling machinery.
- Native and external-kernel hosting share one exchange and one Hart engine.

### Costs and risks

- A physical backend must report delay semantics and, for precise bounded grants,
  a conservative completion bound.
- Optimized execution must preserve or explicitly bound interrupt/event latency.
- Multi-Hart parallelism may need ordered commits or commutativity checks.
- Platform event sources need stable identities and admission sequence metadata.
- Primary-reason policy remains Runner configuration, so callers must not mistake
  the presentation result for the complete Machine fact set.
- The minimal logical clock is useful for functional simulation but is not a
  performance or silicon-timing model; richer timing requires a later explicit
  profile.

## 15. Invariants and edge-case ordering

The implementation and later ADRs must preserve these invariants:

1. Virtual time and normal Platform clock advancement are monotonic within a run.
2. A consumed delay is counted once and never erased by a later fault, stop, or
   classification decision.
3. The Hart/profile supplies ISA-visible `minstret`/`mcycle` deltas according to
   the selected profile; the Machine does not derive or write them. In the
   standard profile, `minstret` counts only retired instructions, while interrupt
   entry and faulting instructions do not retire.
4. No instruction is fetched after the Hart/profile reports an accepted
   pre-fetch interrupt, and no interrupt preempts an in-flight instruction.
5. A retired instruction cannot be unretired because it caused exit or because an
   observer failed.
6. Zero budget and an reached deadline perform no subsequent normal Hart turn;
   a required control-only wait-state re-evaluation may still report state
   without architectural, framework-time, budget, or ISA-counter accounting.
7. A waiting Hart receives no normal instruction-turn grant while idle. After
   newly admitted inputs in a `continue`/`run` exchange, the control-only
   wait-state re-evaluation may return `Runnable` or `Waiting`, but the Machine
   does not infer that result, and the re-evaluation consumes no turn-budget
   slot, instruction attempt, retirement, `iss_tick`, virtual-time advance,
   physical delay, or ISA counter delta.
8. A started simulator-failed attempt consumes its finite budget slot but is not a
   completed Hart turn: it adds no completed-turn `iss_tick` charge, and it does
   not add `BudgetExhausted` merely because that slot was last. Any ISA counter
   delta is supplied by the Hart/profile.
9. Every applicable fact is returned, including facts that are not primary.
10. Same-time independent facts and shared effects do not depend on host thread,
    map, queue, or callback iteration order.
11. `DrainComplete` exposes no in-flight architectural, physical, or observation
    work after an effective quiesce/drain request; it is not `NoProgress`.
12. Unknown completion is never retried as if it were a clean failure and never
    converted into a guest-visible trap without evidence.
13. `NoProgress` is concluded only after applicable current-time input admission
    and every required wait-state re-evaluation leave all Harts `Waiting` with no
    admissible future work. A re-evaluation may occur in the same `continue`/`run`
    exchange after an idle jump; a `Runnable` result still requires the normal
    budget, deadline, and control checks before a Hart turn.

The following cases make the required ordering concrete:

| Situation at one exchange boundary | Required semantic order | Facts/primary under minimal policy |
| --- | --- | --- |
| Zero budget with an admitted input that could be accepted by the Hart/profile | Admit current-time inputs; perform only any required control-only wait-state re-evaluation; do not grant a Hart turn, accept, or fetch; return | Input/pending facts, Hart/profile `Runnable`/`Waiting` state, and `BudgetExhausted`; primary budget |
| One remaining turn and the Hart/profile reports an accepted interrupt | Grant the final turn; complete returned trap and framework accounting; stop | `TrapEntered`, then `BudgetExhausted`; primary budget unless a higher fact exists |
| One remaining turn and the instruction retires then writes exit | Complete write; retire/counters; emit exit; return | Retirement, `PlatformExit`, `BudgetExhausted`; primary Platform exit |
| Deadline equals the end of the final instruction | Complete instruction and delay; admit due events; return | Retirement/events, then `DeadlineReached`; primary deadline unless exit/failure |
| Runnable Harts cannot fit before a future deadline | Do not start a turn or idle-jump; return at the current cursor | `DeadlineBlocked` with residual slack and candidate bound; primary deadline unless a higher fact exists |
| Timer crosses during a non-WFI instruction | Finish instruction; advance/admit timer; sample at next boundary | Retirement, timer assertion/pending; no mid-instruction trap |
| Interrupt, breakpoint, or Debug/trigger condition could compete at one boundary | Grant the boundary; let the Hart/profile select and return exactly one architectural transition | The returned Hart transition and all applicable unselected input/control facts; no framework winner rule |
| Synchronous exception and interrupt asserted during that instruction | Finish synchronous exception; leave interrupt pending | Synchronous `TrapEntered`, pending interrupt; primary synchronous trap if terminal |
| WFI followed by a future timer/input | Hart/profile applies WFI and returns retirement plus `Waiting`; `continue`/`run` may idle-jump, admit the event, and offer control-only wait-state re-evaluation; only a resulting `Runnable` plus permitted controls can lead to a later normal turn, while all-`Waiting` no-future-work returns `NoProgress` | Retirement, waiting state, idle/input facts, re-evaluation result, and later Hart/profile transition or `NoProgress` |
| Single-step of a Waiting Hart | Return without an idle jump, normal turn, wait-state re-evaluation, or time advance | `Waiting` + `SingleStepBoundary`; primary single-step |
| Timer/input exactly at deadline while all Harts report `Waiting` | Advance/admit event at deadline; offer any required control-only wait-state re-evaluation; do not start a normal Hart turn | Event and Hart/profile `Runnable`/`Waiting` state, plus `DeadlineReached`; primary deadline |
| Guest exit and external stop admitted at the same boundary | Preserve commit and both facts | `ExternalStop` primary, `PlatformExit` retained |
| Observer fails after a committed instruction | Keep commit/progress; stop delivery and return | Retirement, observer failure; primary observer failure |
| Started instruction attempt fails | Preserve attempted progress and known delay; do not charge a completed turn or fabricate a trap/commit | `InstructionAttempted` + `SimulatorFailure`; consume the budget slot without adding `BudgetExhausted`; primary simulator failure |
| Adapter reports unknown write completion | Do not claim commit, exit, or guest trap; preserve known prefix | `SimulatorFailure` with uncertainty; primary simulator failure |
| Two Harts have due timers at the same timestamp | Update shared clock/inputs once; grant Harts in stable canonical order and let each profile decide | Both Hart/profile transition facts and all Platform inputs; no Hart's result hides the other's pending state |

## 16. Verification scenarios

These scenarios are acceptance evidence for a future implementation. They are
not claims about the current public ELF path.

| Scenario | Required evidence |
| --- | --- |
| Counter separation | A normal instruction, faulting instruction, accepted interrupt, WFI, idle jump, and started failed attempt show distinct attempts, completed turns, framework `iss_tick`, and Hart/profile-returned `mcycle`/`minstret` deltas; failure has no completed-turn `iss_tick` charge. |
| Zero/exact/exhausted budget | Zero performs no Hart turn; N permits exactly N started turn slots including interrupt entries and failed attempts; a normal Nth outcome and all causal facts precede `BudgetExhausted`, while a failed Nth attempt reports `SimulatorFailure` without that fact. |
| Deadline safety | A turn ending before, exactly at, and beyond a deadline is tested; exact completion is allowed, crossing is rejected or reported with the declared reduced-accuracy/adapter-failure fact, a Runnable-but-unfitting turn returns `DeadlineBlocked` with residual slack, and no rollback occurs. |
| Delay matrix | Success, guest-visible target fault, known adapter failure, and unknown completion verify the table in §5.3, including page-table/A-D delay, failed-attempt accounting, and no retry. |
| Interrupt lifecycle | Platform-owned level assertion/deassertion, queued edge tokens, multiple pending causes, controller priority/claim/complete, Hart/profile pending/enable/delegation/masking and architectural priority, and Hart/profile pre-fetch acceptance are tested without a framework fallback tie-break. |
| Interrupt versus instruction | An interrupt admitted during fetch/load/store is not a Machine preemption; the Hart/profile returns the selected architectural result at its next boundary and preserves any remaining inputs/facts. |
| Block equivalence | Precise block execution matches single-step observable effects, outcomes, time accounting, and facts without requiring identical control flow; reduced accuracy reports a finite measured/configured latency bound. |
| WFI/timer | Hart/profile WFI legality, NOP/stall/TW behavior, local-enable wake predicate, retirement, counter deltas, and `Runnable`/`Waiting` result are exercised; for WFI plus a future timer, `continue`/`run` idle-jumps to `mtimecmp`, admits normalized inputs, performs the control-only wait-state re-evaluation, and then permits a later normal turn and interrupt acceptance only if the Hart/profile returns `Runnable` and budget/deadline/control conditions allow it. No-event WFI returns `NoProgress` only after the required admission/re-evaluation check; deadline-at-now may report re-evaluation state but starts no normal turn; single-step of Waiting returns `Waiting` + `SingleStepBoundary` without a jump. |
| Exit ordering | A successful exit-causing MMIO write is visible as a retired instruction before `PlatformExit`; a faulting or unknown write is not reported as a successful exit. |
| Co-incident facts | Exit, trap, budget, deadline, external stop, observer failure, and simulator failure combinations retain every fact and apply the rank in §10.3. |
| N-Hart same-time order | Repeated runs under different host thread/container iteration orders produce the same canonical facts and shared-state effects, or reject unsupported conflict configurations. |
| Hosting parity | Runner-driven and external-kernel-driven grants produce the same Hart/Platform transitions, delay accounting, interrupt boundaries, and fact order; native grants cannot set or rewind the Machine cursor, and backward external starts fail outside reset. |
| Replay admission | A replay-capable adapter reproduces same-timestamp inputs by source identity and admission sequence rather than host arrival order. |
| Quiesce/drain | A successful drain proves no work remains in flight and returns `DrainComplete` only as a lifecycle acknowledgment; an unknown completion returns failure without that acknowledgment or mutation permission. `NoProgress` remains separate. |
| Unknown-completion recovery | A delayed write/callback after a failed drain cannot reach reset state: reset and deterministic grants are rejected while completion remains unresolved. Proven completion/termination permits a new drain without retrying the transaction; uncertain state still requires restoration by fresh reset unless the adapter resolves it. Failed cancellation and a backend unable to restore initial state remain failures, with no fabricated commit or exit. |

## 17. Compatibility, explicit deferrals, and relationship to earlier ADRs

This ADR is documentation-only. It does not change current CLI behavior, the
current `load_and_run` loop, Rust APIs, or component test results. Existing cycle
limits, HTIF/tohost handling, UART behavior, and public result construction remain
as implemented until a later implementation change adopts this contract. Current
CLINT, PLIC, TLM time, debug, MMU, and executor components are evidence and
integration inputs; their presence does not prove end-to-end support.

The following are explicit deferrals, not unresolved semantic choices:

- Rust layouts, enum/field names, constructors, trait signatures, lifetimes,
  callback/channel/queue structures, serialization, and compatibility shims;
- scheduler algorithm, fairness, exact quantum, batching strategy, performance
  defaults, and the concrete representation of canonical sequence metadata;
- the richer cycle/timing model and hardware-frequency calibration beyond the
  selected minimal ISS policy;
- CLINT/PLIC/UART/HTIF device maps, register details, interrupt-controller
  claim/complete registers, and full Platform composition;
- DMA/inbound Platform masters, memory ordering, cache coherence, reservation
  granules, and full N-Hart shared-memory semantics;
- checkpoint/save-state formats and restore tooling, while retaining the required
  quiesce/drain and cache-invalidation boundary;
- full RISC-V Debug Mode, trigger-module halt, `dcsr`/`dret`, and their detailed
  Hart outcomes; and
- SystemC/TLM/HDL FFI, callback, delta-cycle, and external-kernel APIs.

Amendment, 2026-10-19, owner decision recorded with the Stage 6 contract. The
Debug Mode deferral in the list above is superseded for that profile. Stage 6
implements RISC-V Debug Specification 1.0, ratified, tag `5695c0a`, including
Sdext and an abstract-command Debug Module. Trigger-module halt stays deferred.
`dret` stays illegal. A `haltreq` entry and an `ebreak` entry are not completed
Hart turns, so they do not move `mtime`, `mcycle`, `minstret`, or
`ExecutionResult.cycles`. A single-step still retires its instruction, and that
retirement counts. The detailed outcomes live in the Stage 6 contract. This ADR still does not copy a
priority table or choose the WFI behavior.

The selected ISA/profile still owns exact trap causes, interrupt pending and
eligibility predicates, masking/enables, delegation, architectural priority,
trap/debug/WFI legality and transitions, and ISA-visible `mcycle`/`minstret`
behavior. Its timing profile returns the counter deltas for each transition.

Amendment, 2026-10-10, recorded with the Stage 4 contract decision D11. The
Stage 4 Hart profile implements the supervisor pending and enable bits and
takes those interrupts into M. `mip` and `mie` use write mask `0x222` (SSIP,
STIP, SEIP and SSIE, STIE, SEIE). MEIP, MTIP, and MSIP, and the matching
enables, are read-only 0 because this profile has no CLINT and no PLIC. There
is no Sstc, so STIP is the software-written bit. `mideleg` is read-only 0, so
`sip` and `sie` are read-only 0, and a taken interrupt uses M-mode trap entry.
The hart takes interrupt i when bit i of `mip & mie & ~mideleg` is set and
either the privilege is below M or the privilege is M with `mstatus.MIE` set.
It samples at each instruction boundary, and again after xRET and after a
write to `mip`, `mie`, `mstatus`, or `mideleg`. Among pending causes the order
is SEI, then SSI, then STI. This is the profile predicate §6.2 already assigns
to the Hart. It is not Platform source admission, a controller, `mtime`, or a
Machine idle jump. Roadmap Stage 5 still owns those. Nothing in this ADR
deferred the profile predicate to Stage 5. The Stage 4 contract is the record
that selects it.

The
framework consumes the applicable rules of the [RISC-V ISA Manual, document
version 20250508, ratified](https://github.com/riscv/riscv-isa-manual/releases/tag/20250508).
Those are the §3.1.9 interrupt rules, §3.1.10 counter rules, §3.2.1 timer
rules, §3.3.1 synchronous environment-break rules, §3.3.3 WFI/TW rules, and
the selected profile's synchronous-exception priority table. The same edition
supplies the unprivileged counter rules this profile uses for `cycle` and
`instret`. The Stage 4 hart does not claim Zicntr, because that extension
comprises `cycle`, `time`, and `instret` together and this profile has no
`time`. It also
consumed the selected debug profile, including [RISC-V External Debug Support
0.13.2](https://github.com/riscv/riscv-debug-spec/tree/0.13-test-release) §4,
when that sentence was written. Amendment, 2026-10-19, owner decision. When
Debug Mode is implemented, the profile consumes [RISC-V Debug Specification
1.0, ratified, tag `5695c0a`](https://github.com/riscv/riscv-debug-spec/releases/tag/1.0)
instead of 0.13.2. These references
are Hart/profile inputs, not additional framework rules: ADR-0004 does not copy a
priority table or choose WFI/debug behavior. It fixes the boundary at which
profile results interact with scheduler accounting and Platform time.

ADR-0001 remains the source of truth for Hart transition effects and optional
observations. ADR-0002 remains the source of truth for raw physical transactions,
target faults, adapter failures, and delay metadata. ADR-0003 remains the source of
truth for Runner/Machine/Platform ownership, dual hosting, and final result
assembly. This ADR supplies the detailed temporal/event contract those records
left to a subsequent decision; it does not move instruction or physical-access
ownership across their boundaries.

## 2026-10-28 amendment: program-buffer work

The owner approved the Program-buffer Debug Execution contract's D1–D9 scope on 2026-10-28. A Machine may grant bounded debug instructions to an architecturally halted Hart. This is control work distinct from an ordinary guest Hart-turn grant: completing it does not charge guest instruction attempts, retirement, a guest-turn budget slot or framework `iss_tick`.

The Hart masks interrupts and applies the selected Debug Mode execution/exception rules. The Machine samples inputs and services DMI between debug instruction boundaries without turning that admission into guest execution, interrupt entry, a WFI wait grant or an idle jump. A pending command is admissible work and cannot be discarded as NoProgress. The selected buffer/control-transfer restrictions bound the command without a new application work-budget option.

For the selected fixed stopcount/stoptime profile, debug work adds no automatic guest counter, platform-clock or application cycle charge. Explicit legal counter/CSR/MMIO writes retain their effects. Existing physical-delay consumption rules remain unchanged; this milestone introduces no nonzero-delay transport or external-kernel integration.

Command completion/error, debug instruction effects, Platform events and simulator failure remain distinguishable and causally ordered. A buffer exception terminates the command without guest trap entry. Resume cannot preempt unfinished command work; completion facts precede any permitted guest resume. Reset stops new grants and drains started physical work before lifecycle mutation. Unknown completion remains non-resumable without adapter proof, regardless of command-error clear, DM reset or a reset request.

Guest single-step, WFI, interrupt eligibility/priority and ordinary grant semantics remain unchanged. DRET remains illegal in the selected non-ROM design. SBA, triggers and additional harts remain deferred.

## 2026-10-30 amendment: system bus access work

The owner approved the System Bus Access Debug contract's D1–D10 scope on 2026-10-30. A Machine may admit DM-originated system bus transactions at coherent Hart boundaries while the Hart runs or is halted. This is control work distinct from an ordinary guest Hart-turn grant: completing it does not charge guest instruction attempts, retirement, a guest-turn budget slot, or framework `iss_tick`.

SBA requests and responses carry ADR-0002 §7 delay metadata unchanged; consumption follows this ADR's existing physical-delay ownership and adds no guest counter, platform-clock, or application cycle charge in the selected profile. Explicit SBA writes to counter, CSR, or MMIO targets retain their defined device effects.

The Machine services DMI and admits SBA between Hart boundaries without turning that admission into guest execution, interrupt entry, a WFI wait grant, or an idle jump. Pending SBA work is admissible work and cannot be discarded as NoProgress.

SBA completion, error, and Platform effects remain distinguishable and causally ordered from guest retirement and trap entry. A reset request stops new grants and drains started physical work before lifecycle mutation. Unknown completion remains non-resumable without adapter proof, regardless of SBA error clear, DM reset, or a reset request.

Guest single-step, WFI, interrupt eligibility/priority, and ordinary grant semantics remain unchanged. Additional masters, arbitration, and coherence remain deferred.

## 2026-11-04 amendment: blocking transport time

The Blocking TLM and SystemC Transport contract records this owner decision. The SystemC/TLM FFI and external-kernel deferral in §17's list is narrowed for blocking transport only. A TLM response's annotated delay is converted with a declared tick period under §5.2 and consumed under §5.3, advancing the same Platform time as completed turns; it never enters `mcycle` or `minstret`, and native responses carry zero delay. Each target declares a per-transaction maximum delay; the §7.2 conservative completion bound adds it once per transaction in the turn's worst case; a response above it is a §5.3 overshoot and `SimulatorFailure`. Delay of SBA accesses and of Debug Mode accesses is validated but not charged to Platform time, so the 2026-10-28 and 2026-10-30 amendments above still hold. In the SystemC host the external kernel owns global time: each C-ABI grant carries an authoritative start and maximum end time plus a turn budget, returns the consumed time (turns, idle jumps and transport delay), and the kernel commits only that amount; an earlier start, except after reset, is an adapter failure (§4.4). Delta-cycle semantics, temporal decoupling, quantum policy and non-blocking callbacks remain deferred.

## 2026-11-05 amendment: direct-memory latency and invalidation

The TLM Direct Memory Interface contract records this decision, approved on 2026-11-05 under the owner's delegation of planning authority. A granted latency is the annotated delay of one access: it is bounded by the target's declared per-transaction maximum when the grant is accepted, and is converted, consumed, excluded for debug work and reported exactly as the 2026-11-04 amendment above says for a `b_transport` response, so a target whose latency equals its annotated delay gives identical Platform time with direct memory on or off. For the invalidation entry in §12.1's list, an invalidation of direct memory needs no extra Machine boundary on this route: no pointer is held above the adapter, the invalidation takes effect before the next access, and that access takes `b_transport`, the authoritative route, so the invalidation cannot change a result. Quantum policy, temporal decoupling and non-blocking callbacks remain deferred.

## 2026-11-06 amendment: quantum and temporal decoupling

The Quantum and Temporal Decoupling contract's D1–D14 scope was approved on 2026-11-06 under the owner's delegation of planning authority. It selects one reduced-accuracy mode for one Hart on the TLM route and narrows the temporal-decoupling and quantum deferrals in the 2026-11-04 and 2026-11-05 amendments for that mode only; Alternative G stands, because the quantum is a selected configuration of this route, not a scheduler fixed in this ADR. The Hart may lead committed Platform time by a local offset in Platform ticks. With `Q` the selected quantum and `t` the turn's conservative delay bound in ticks, the offset is below `Q` at every boundary that does not sync and reaches at most `Q + t` inside the end-of-turn accounting of a completed turn. Each turn's §5.3 consumed delay and §5.1 tick enter that offset once, through the existing accounting, and never enter `mcycle` or `minstret`; debug-work delay stays uncharged under the 2026-10-28 and 2026-10-30 amendments. A sync moves committed time to local time and changes no other fact. `Q` of 0 is off and identical to precise execution, and `Q` of 1 syncs at every boundary and is precise. `Q` of 2 or more is the explicit §6.3 request: the maximum interrupt latency is `Q - 1 + t` in both ticks and completed turns, for a timer crossing derived only from time, and deadline overshoot is zero because deadline tests use local time. The declared bound and the reduced-accuracy fact are returned at each boundary. Interrupt lines are still sampled every turn, device accesses and WFI sync, so a line caused by a device access and a timer crossing that happens during a wait are not late. For §12.1 the contract's enumerated forced syncs discharge the entries for Platform events, physical results with non-local effect, debugger and stop requests, deadlines, quiesce and reset; the only entry relaxed is a timer crossing, within the bound above. External and replay input needs no forced sync: this profile has no replay input, and host UART input reaches the Platform only through a Machine control that runs at a zero offset. Direct-memory invalidation stays under the 2026-11-05 amendment. A RAM transaction is treated as local, and its delay still reaches committed time through the offset. No rollback is introduced. After a late recognition a run's later instruction sequence may differ from its precise run, while committed time still equals the sum of that run's own completed turns, charged delay and idle jumps. In the SystemC host each sync that moves committed time and each idle jump ends the grant, and each grant return is a sync, so the kernel still commits only a grant's consumed amount. Non-blocking callbacks remain deferred.

## 2026-11-07 amendment: host time inside a transaction

The Non-blocking TLM Transport contract's D1–D11 scope was approved on 2026-11-07 under the owner's delegation of planning authority. It narrows the non-blocking-callback deferral of the 2026-11-04, 2026-11-05 and 2026-11-06 amendments for a target that declares host-time suspension, with no quantum. Here host time means the external kernel's clock. This narrows the §5.3 sentence "Host elapsed time is never added to this accounting unless an adapter explicitly turns it into an admitted external control/input event": the TLM adapter adds host time that passed inside a guest-turn transaction as below, and no other host elapsed time is added. Host time that passes inside a guest-turn transaction is part of that transaction's §5.3 delay. It is converted, bounded by the declared per-transaction maximum, consumed by the turn, never charged to `mcycle` or `minstret`, and charged even when the response does not complete. The 2026-11-04 rule that the external kernel commits only a grant's consumed amount, and the §4.1 statement that a grant "returns the consumed amount for the kernel to commit", therefore become this: the kernel commits the consumed amount minus the host time that already passed inside that grant's transactions, which each grant returns, so its clock still ends at the grant's committed end. Debug work keeps its zero charge under the 2026-10-28 and 2026-10-30 amendments, so host time may not pass inside it. A target that lets host time pass there fails the access. Inside a grant the external clock lags the Hart's local time by the grant's uncommitted ticks; the two agree at the grant's end. A target that lets no host time pass gives exactly the preceding behavior. Interrupt lines, sync points and the §7.2 completion bound are unchanged, because the bound already reserves the declared maximum for every transaction; a retired transaction's host time of one femtosecond above that maximum can exceed it only on the turn that fails. TLM-modeled devices and SystemC-modeled interrupt lines remain deferred.

## 2026-11-07 amendment: device targets and their events

The TLM-Modeled Devices contract's D1–D10 scope was approved on 2026-11-07 under the owner's delegation of planning authority. It narrows the last sentence of the 2026-11-07 amendment above, "TLM-modeled devices and SystemC-modeled interrupt lines remain deferred": a device register window on the blocking TLM route may now be served by a device target, in-tree or supplied by the external kernel, while SystemC-modeled interrupt lines stay deferred. It also narrows the 2026-11-07 amendment's sentence "It narrows the non-blocking-callback deferral of the 2026-11-04, 2026-11-05 and 2026-11-06 amendments for a target that declares host-time suspension, with no quantum" to the guest-RAM target: a device target must report zero host elapsed time, so host time may not pass inside a device callback. A device transaction carries zero delay and zero host elapsed time and is not charged to Platform time, so §5.3, the §7.2 completion bound, the §4.4 grant accounting, the quantum anchor and each grant's host elapsed total keep exactly the values a run without device targets has. A device access is still ordered after the Hart's earlier turns reach committed Platform time, and the target therefore observes committed time. For §9, "A Platform event is a fact emitted by Platform state advancement, an MMIO/device operation, an external input, or a host service" covers the at most one event an accepted device transaction reports: the Platform publishes it only for an accepted access, a faulted or failed access publishes none, and it is effective at the boundary like any other Platform event, with a successful exit-causing write still ordered as §9's accepted write, retired store, then `PlatformExit` classification. Interrupt sources, the presented lines and every sync point are unchanged, and no device target owns a line, `mtime` or `mtimecmp`. SBA and Debug Mode device accesses remain validated and uncharged under the 2026-10-28 and 2026-10-30 amendments. This amendment defines no device time, no non-blocking device transport and no SystemC-modeled interrupt line.

## 2026-11-08 amendment: host HTIF service

The Host HTIF Service contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It narrows none of §5.3, §7.2 or §4.4: a host-served HTIF access is a device transaction under the 2026-11-07 device amendment, so it carries zero delay and zero host elapsed time, is not charged to Platform time, does not enter the turn completion bound or a grant's horizon, and the F1 flush and boundary sync around a Hart device access keep their values. For §9, the at-most-one `HtifWrite` event an accepted host-served write reports is a Platform event with the same boundary and ordering as the in-tree event: the accepted write, the retired store, then the `PlatformExit` classification when the value decodes as an exit. The event's value is the response's write bytes, which on the HTIF window must equal the request's eight data bytes, and the exit decode is the existing Platform vocabulary, so a host target adds no stop boundary and no host stop. A host-served read answer is the window's register state, observed as a retired load like any device register, and adds no synchronization point beyond the device access's existing flush. This amendment defines no device time, no non-blocking device transport, no SystemC-modeled interrupt line and no new host-to-guest input admission.

## 2026-11-08 amendment: device delay annotation

The Device Delay Annotation contract's D1–D10 scope was approved on 2026-11-08 under the owner's delegation of planning authority. It narrows the 2026-11-07 device amendment's sentences "A device transaction carries zero delay and zero host elapsed time and is not charged to Platform time" and "so §5.3, the §7.2 completion bound, the §4.4 grant accounting, the quantum anchor and each grant's host elapsed total keep exactly the values a run without device targets has", and the 2026-11-08 host-HTIF amendment's "carries zero delay and zero host elapsed time, is not charged to Platform time, does not enter the turn completion bound or a grant's horizon, and the F1 flush and boundary sync around a Hart device access keep their values", for the delay only: the F1 flush keeps its value and still commits only the offset the turn had already accrued before the device access, while the turn-end boundary sync now commits the turn's advance including the charged device delay, and the set of sync points is unchanged. Those narrowed clauses still hold for host elapsed time: a device transaction carries zero host elapsed time and `may_suspend` clear, so the host elapsed total and the commit rule keep their values. This also narrows the 2026-11-07 sentence "Interrupt sources, the presented lines and every sync point are unchanged" to the set of points: the points are unchanged, and a marked turn's boundary sync now commits the turn's advance including the charged device delay. It also narrows both amendments' "This amendment defines no device time" to mean no device-owned clock: a device delay is Platform time that the Machine charges from the target's reported annotation. A Hart-initiated device transaction inside an open guest turn contributes its converted §5.3 delay once, under the same rounding, declared-maximum and turn-bound rules as a guest-RAM response, and a guest-visible fault consumes it as §5.3 requires. The delay enters the turn's pending delay before that turn's boundary, so §5.1's "contribute its converted nonnegative delay once, after that transaction completes" holds and the boundary's facts report the advanced time. The §7.2 completion bound keeps its value: a device fetch is rejected before any target, every transaction the bound counts is bounded by the same declared per-transaction maximum whether RAM or a device target answers it, and a device transaction is one of those counted transactions, so `18 x maximum` still bounds the turn and the bound, the grant reserve, the horizon test and `deadline_blocked` keep their values. A page-table read is an ordinary doubleword `DataRead` and can itself reach a device window, so this amendment bounds the turn by its transaction count, never by a count of device accesses. The 18-transaction count is the single-attempt arithmetic of this composition, which has one Hart, no DMA, no inbound master beyond the DM and a device target that owns only its window and never writes guest RAM, so no competing agent updates a page table inside a turn; the A/D walker retries a lost conditional update without a budget (`src/core/translation.rs:219-230`), so a composition with a competing PTE writer would need its own bound and is outside this amendment. A device delay is committed at the turn's end-of-turn sync, so the quantum anchor, the `Q + t` bound and the F1 flush keep their rules: a device access still commits mid-turn and moves `O`, not `E`, and the charge is part of the same turn advance that the sync commits. Host elapsed time and suspension stay refused: a device transaction carries zero host elapsed time and `may_suspend` clear, so §4.4's host elapsed total and its commit rule are unchanged. For §9, the event is still published at the access, before the store retires, and the `PlatformExit` classification is still taken from that turn's events at the boundary after the delay is committed, so an annotation neither delays the event to its annotated time nor moves the stop to another turn. Debug work stays validated and uncharged under the 2026-10-28 and 2026-10-30 amendments. This amendment defines no device host time, no suspension inside a device callback, no non-blocking device transport and no SystemC-modeled interrupt line.

## 2026-12-08 amendment: host-injected external interrupts and bidirectional host input

The Host Interrupts and Bidirectional Devices contract's D1–D4 scope was approved on 2026-12-08 under the owner's delegation of planning authority. It narrows the deferred "no SystemC-modeled interrupt line" and "no new host-to-guest input admission" clauses of the 2026-11-07 and 2026-11-08 amendments for boundary-admitted host inputs only:

1. **Level-gateway assertion and presentation (§6.1):** The native Platform's PLIC level gateways cover all valid external sources `1..=31`, including in-tree UART source `10` and host-driven levels admitted via `Machine::set_external_irq` or `ruscv_machine_set_external_irq`. Each gateway follows PLIC 1.0.0 level semantics: asserting a level sets pending only when the source is not currently claimed/in-service, deasserting a level never retracts an already-forwarded pending bit, and completing a claimed source re-evaluates its effective level and re-pends if still asserted. The Platform still presents normalized `MEIP`/`SEIP` lines from the PLIC contexts, and the Hart alone owns architectural masking, delegation, priority, and trap entry (§6.2).
2. **Admission boundary, zero offset, and non-reentrancy (§6.2, §12.1):** Host external-IRQ updates, UART RX byte injection (`Machine::receive_uart` / `ruscv_machine_uart_receive`), and RAM `fromhost` writes (`Machine::write_fromhost` / `ruscv_machine_htif_fromhost`) are admitted strictly between Hart turns and between C ABI grants—never mid-turn and never re-entrantly from inside a target callback (`RUSCV_ERROR_REENTRANT`). Because every C ABI grant return and every `Machine::step` boundary already commits the local offset `O` to zero, external host inputs always run at a zero local offset and require no new quantum sync point or change to `Q`, `t`, the §7.2 completion bound, or grant accounting.
3. **WFI wake and fast-path coherence (§6.3, §8):** Host-injected external interrupts and in-tree UART RX interrupts advance no Platform time, invent no turn, and never mutate Hart state directly. At the next Hart boundary (or next C ABI grant), the Machine republishes `MEIP`/`SEIP` from the PLIC, the Hart evaluates its own `mip & mie` wake predicate (§8.1–§8.2) to leave `Waiting` and either enter the trap or continue past `WFI`, and unobserved native fast batches observe presented `MEIP`/`SEIP` lines and `wfi_wait` before executing so no takeable external interrupt or WFI wake is deferred. `NoProgress` on an unbounded native wait without a future timer compare or virtual deadline is unchanged.

Host-served CLINT/PLIC targets, device host-time suspension, non-blocking device transport, and asynchronous mid-turn preemption remain deferred.

## 2026-12-08 amendment: trap delegation, counter gating, and Sstc

The OS Boot (OpenSBI & Linux Shell) contract's D1–D4 scope was approved by the owner on 2026-12-08. It supersedes the 2026-10-10 read-only-zero delegation/counter and no-Sstc clauses of this ADR as follows:

1. **Writable `medeleg` and `mideleg` (§6.2):** `medeleg` (`0x302`) is writable over implemented non-M-ecall synchronous exception bits (`0x0000_0000_0000_B3FF`: causes `0..=9`, `12`, `13`, `15`; bit 11 `EcallM` and reserved bits remain read-only zero). `mideleg` (`0x303`) is writable over `SUPERVISOR_INTERRUPTS` (`0x222`: `SSIP`, `STIP`, `SEIP`); machine interrupt bits remain read-only zero. `sie` (`0x104`) reads/writes `mie` bits selected by `mideleg`; `sip` (`0x144`) reads `mip() & mideleg` and writes only `SSIP` (bit 1) when delegated (Privileged Spec §4.1.3).
2. **Delegated S-mode trap and interrupt delivery (§6.2):** Exceptions and interrupts occurring in U-mode or S-mode whose cause bit is set in `medeleg`/`mideleg` enter Supervisor mode (`sepc`, `scause`, `stval`, `sstatus` `SPIE`/`SIE`/`SPP`, `stvec`). Machine-mode interrupts (`mip & mie & ~mideleg`) are taken when `privilege < M` or `mstatus.MIE == 1` and always outrank Supervisor-mode interrupts (`mip & mie & mideleg`), which are taken when `privilege == U` or `(privilege == S && mstatus.SIE == 1)` and never in M-mode. Priority within M-mode is `MEI > MSI > MTI > SEI > SSI > STI`; within S-mode is `SEI > SSI > STI`.
3. **Counter gating (`mcounteren` / `scounteren`):** `mcounteren` (`0x306`) and `scounteren` (`0x106`) are writable over implemented Zicntr bits `0x7` (`CY`, `TM`, `IR`). M-mode may always read `cycle`/`time`/`instret`; S-mode requires the matching `mcounteren` bit; U-mode requires both `mcounteren` and `scounteren` bits.
4. **Sstc (`stimecmp` and `menvcfg.STCE`, §6.1–§6.3, §8):** `menvcfg` (`0x30A`) adds writable `STCE` (bit 63) alongside `FIOM` (bit 0), and `mcountinhibit` (`0x320`) is implemented as read-only zero so Privileged v1.11+/v1.12 firmware (OpenSBI) discovers `menvcfg` and enables `STCE`. `stimecmp` (`0x14D`, Supervisor R/W, reset `u64::MAX`) is accessible in M-mode always and in S-mode iff `menvcfg.STCE == 1 && mcounteren.TM == 1` (otherwise `IllegalInstruction`). While `menvcfg.STCE == 1`, `STIP` (bit 5 of `mip`/`sip`) is read-only and equals `mtime >= stimecmp`; while `STCE == 0`, `mip.STIP` remains the software-writable bit. WFI idle jumps (`settle_wait`) and unobserved native fast batches bound time by the earliest active compare across `mtimecmp` (when `MTIE` is set) and `stimecmp` (when `STCE` and `STIE` are set).

## 2026-12-09 amendment: per-profile turn completion bound for `IsaProfile::Rva23Scalar`

The RVA23 Scalar Extensions contract's D4 scope was approved by the owner on 2026-12-09. For all four existing profiles (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`), the §7.2 worst-case guest transaction bound remains `MAX_GUEST_TRANSACTIONS_PER_TURN = 18` unchanged (preserving C ABI `bound_ticks` and existing quantum/horizon behavior). Under the opt-in `IsaProfile::Rva23Scalar` profile, a misaligned 8-byte scalar store straddling a 4 KiB page boundary (`Zicclsm`) on a TLM target can perform up to two Sv39 page walks with A/D updates (`2 × 5 = 10`) plus up to four naturally aligned bus chunks with read-snapshot and rollback protection (`4` snapshot reads + `4` writes + up to `3` rollback writes = `11`) alongside a two-parcel straddling fetch (`12`), for a worst-case total of `RVA23_SCALAR_MAX_GUEST_TRANSACTIONS_PER_TURN = 33` (which also bounds `cbo.zero`'s `12 + 5 + 8 = 25` transactions). `TurnCompletionBound` therefore uses `33 × per_transaction_ticks` when `IsaProfile::Rva23Scalar` is selected and `18 × per_transaction_ticks` otherwise. `menvcfg` and `senvcfg` additionally expose writable `CBIE` (bits 5:4), `CBCFE` (bit 6), and `CBZE` (bit 7) under `Rva23Scalar`.

## 2026-12-10 amendment: bounded resumable vector turns

The RVV 1.0 milestone contract was approved by the owner on 2026-12-10. It extends ADR-0004 to admit element-resumable (`ElementResumable`) and fault-only-first (`FaultOnlyFirst`) RVV 1.0 vector memory instructions on **both** native and bounded/TLM routes without inflating `TurnCompletionBound` proportionally to `VLEN` or `LMUL`:

1. **Single composition-derived turn bound & normative element transfer plan (§7.2):**
   - The extension composition oracle, the blocking TLM adapter, and the C ABI / external-kernel host MUST derive their turn transaction cap from a **single** composition-aware calculation (`TurnCompletionBound::new_for_composition(max_delay, period, isa, registry)`), preserving checked delay conversion and checked multiplication/addition:
     - Baseline profiles (`rv64ima`, `rv64imac`, `rv64imafd`, `rv64imafdc`) without an `ElementResumable`/`FaultOnlyFirst` module: **`18`** transactions (unchanged).
     - `IsaProfile::Rva23Scalar` without an `ElementResumable`/`FaultOnlyFirst` module: **`33`** transactions (unchanged).
     - Any bounded composition containing an `ElementResumable` or `FaultOnlyFirst` RVV 1.0 module: **`RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN = 54`** transactions, independent of `VLEN` (`128..=65536`) and `LMUL` (`1/8..8`).
   - Horizon admission MUST reserve `1 iss_tick + bound.ticks()` (where `bound.ticks() = 54 × per_transaction_ticks` is the transport-delay bound `t`), including the `1 iss_tick` completed-turn charge even when `t == 0`.
   - **Per-element transfer plan (establishing the 54-transaction proof):**
     - Under the existing single-Hart / no-competing-PTE-writer assumption (2026-11-08 amendment), every RVV 1.0 memory element is one contiguous virtual byte range `[base_va .. base_va + elem_bytes)` whose length belongs to the legal RVV element-width domain `elem_bytes = nf × (data_EEW / 8)` with `nf ∈ 1..=8` and `data_EEW ∈ {8, 16, 32, 64}` bits (`data_EEW / 8 <= 8` bytes, `elem_bytes <= 64` bytes; per RVV 1.0 §7.8, the `nf` fields of one segment element are contiguous). The Hart splits this range at most once at a 4 KiB page boundary into 1 or 2 page-confined sub-spans (`span0`, optional `span1`), translates each sub-span **at most once**, and **reuses** the resulting physical base address for every bus chunk in that sub-span (at most `2 × 5 = 10` translation transactions; never one walk per field or per chunk).
     - **Idempotent / reversible RAM restriction & RAM-backed `tohost` exclusion (PMA rule):** Consistent with RISC-V RVV 1.0 §7.1 and [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md) §2.2.3, `ElementResumable` and `FaultOnlyFirst` vector memory instructions are admitted **only** on reversible guest RAM targets. Before issuing **any explicit element data read or write** for element `i` (after any required implicit Sv39 page-table walks, which follow existing ADR-0004 translation rules), the Hart verifies that both translated sub-spans (`span0` and `span1`) lie wholly inside the configured reversible RAM window and, for vector stores, do **not** overlap (even partially) the configured RAM-backed `tohost` word (`[tohost_paddr .. tohost_paddr + 8)` when enabled). If any byte falls outside reversible RAM (including MMIO/device windows such as UART, CLINT, PLIC, HTIF, or VirtIO) or overlaps RAM-backed `tohost` on a store, the element raises `LoadAccessFault` / `StoreAccessFault` with the virtual address of the first offending byte and **zero** explicit element data accesses issued (for `FaultOnlyFirst` at active element `i > 0`, this access fault is suppressed and shortens `vl = i` with zero explicit element data accesses). This preserves ADR-0005 §2.2.3's terminal destructive-read invariant and ADR-0004 §9's retirement-before-`PlatformExit` ordering.
     - **Coalesced bus-chunk decomposition & odd-RAM-base alignment policy:** On reversible RAM, the Hart decomposes each page-confined sub-span greedily across field boundaries into naturally aligned `1/2/4/8`-byte bus chunks. Over the legal RVV element-length domain `nf × (data_EEW / 8)` (`nf ∈ 1..=8`, `data_EEW ∈ {8, 16, 32, 64}`), exhaustive enumeration across every starting offset in a 4 KiB page establishes **at most `11` chunks** (worst case: 64 bytes at offset `1 mod 8`, e.g., `1 + 2 + 4 + 7×8 + 1 = 11`). Each coalesced chunk MUST satisfy the Hart's existing `hart_issued_paddr` storage-offset alignment check; the bounded vector path MUST NOT sub-split a storage-misaligned chunk past the 11-chunk / 54-transaction budget (a rejected chunk traps `LoadAccessFault`/`StoreAccessFault` before issuing a physical request).
     - **Per-element rollback & worst-case sum:** For a multi-chunk reversible RAM store, the Hart snapshots each chunk before writing, writes in address order, and on a `TargetRejected` at chunk `c` rolls back chunks `0..c` in reverse order and reports the virtual address of the first byte of chunk `c`. A rollback restoration failure latches `SimulatorFailure`; `UnknownCompletion` immediately halts all further physical requests (including rollback) and quarantines the Machine. Worst-case total for one complete element: `12` (straddling fetch) + `10` (2 reused Sv39 walks) + `32` (`11` snapshots + `11` writes + `10` rollbacks) = **`54`** transactions (loads take at most `12 + 10 + 11 = 33 <= 54`), guaranteeing that at least one active element fits in every bounded turn.
2. **Effective endpoint (`evl`), restart units, empty-suffix retirement, and stateless resume:**
   - Effective endpoint (`evl`) and `vstart` unit per encoding family:
     - Ordinary unit-stride / strided / indexed (`nf = 1`): `evl = vl`, element index `0..vl`, `elem_bytes = data_EEW / 8` (`SEW / 8` for indexed), masked (`vm`).
     - Segment unit-stride / strided / indexed (`nf = 2..=8`): `evl = vl`, segment index `0..vl`, `elem_bytes = nf × (data_EEW / 8) <= 64` (`data_EEW = SEW` for indexed), masked (`vm`).
     - Mask load/store (`vlm.v`, `vsm.v`): `evl = ceil(vl / 8)` (`0` if `vl == 0`), byte index `0..evl`, `elem_bytes = 1`, unmasked.
     - Whole-register load (`vlNr.v`, `N ∈ {1, 2, 4, 8}`): `evl = N × (VLEN / load_EEW)` (independent of `vl` and `vtype`/`vill`), `load_EEW`-element index `0..evl`, `elem_bytes = load_EEW / 8`, unmasked.
     - Whole-register store (`vsNr.v`, `N ∈ {1, 2, 4, 8}`): `evl = N × (VLEN / 8)` (encoded `EEW = 8` per RVV 1.0 §7.9, independent of `vl`, `SEW`, and `vill`), byte index `0..evl`, `elem_bytes = 1`, unmasked.
   - **Empty suffix / non-memory `vstart`:** For a legal vector memory instruction with `evl == 0`, `vstart >= evl`, or all elements in `[vstart .. evl)` masked off, the instruction issues zero explicit element data accesses, clears `vstart = 0`, applies destination tail/mask policy, marks `mstatus.VS = Dirty` when required, and retires once (`InstructionRetired`). Successful non-memory vector instructions clear `vstart = 0`; instructions forbidding nonzero incoming `vstart` (e.g., `vcompress`, reductions) raise `IllegalInstruction` and preserve incoming `vstart`, as does any synchronous exception other than a precise element memory fault.
   - **Bounded slice execution & stateless resume:** On `CompositionRoute::Bounded`, when active elements `[vstart .. k)` complete with `k < evl` and remaining active elements exist and starting the next active element could exceed the `54`-transaction bound, the Hart commits `[vstart .. k)`, sets `vstart = k` and `mstatus.VS = Dirty` (`SD = 1`), leaves `PC` unchanged and `minstret` unincremented, and returns **`InstructionInProgress`** with `k > vstart_in`. The Hart retains **no hidden internal continuation state** across turns: every resumed turn refetches and executes solely from current architectural state (`PC`, `vstart`, `vl`, `vtype`, `mstatus.VS`, GPRs, VRF, memory under normal instruction-fetch synchronization rules). Continuing at `k` and completing in **at most `max(1, evl)` instruction turns** hold under uninterrupted, fault-free execution with stable restart state.
   - **Native vs bounded equivalence scope:** Under fixed inputs, no intervening timer/interrupt/external events, and identical memory access results, `UnboundedNative` (single-turn completion) and `Bounded` (multi-slice `InstructionInProgress` + terminal turn) produce identical final GPR, VRF, non-timing CSR (`vstart`, `vl`, `vtype`, `mstatus.VS`), and RAM state. Timing-dependent CSRs (such as `mcycle` under a per-completed-turn timing profile) and Platform virtual time reflect each run's own completed-turn count; precise cross-route temporal/interrupt equivalence requires identical slice boundaries.
3. **Accounting, interrupts, `FaultOnlyFirst`, Debug Mode, quantum, and drain:**
   - **Turn accounting & public host facts (§3.1, §4.1, §5.1–§5.3):** An `InstructionInProgress` turn is one started and completed Hart turn: it consumes 1 finite turn-budget slot, advances Platform virtual time by `1 iss_tick + converted_transaction_delay` (consuming all slice physical delay once), reports `instruction_attempted = true`, `retired = false`, `trap_entered = false`, `minstret_delta = 0`, `Runnable`, unchanged `PC`, the profile-returned `mcycle_delta`, and the applicable budget/single-step boundary reason. Hosts (`Machine::step` and C ABI grants) MUST treat `InstructionInProgress` as forward progress (never as a stall).
   - **Interrupt sampling & `dcsr.step` priority (§6.2):** Between slices in normal execution, the Machine admits due Platform inputs and the Hart samples interrupts normally before resumed fetch (an accepted interrupt has `mepc`/`sepc = PC`, `vstart = k`, `instruction_attempted = false`, and no fetched instruction identity). Under Debug Mode hardware single-step (`dcsr.step == 1`), `dcsr.stepie = 0` is fixed so architectural interrupts stay masked across all slices; a sampled `haltreq` takes priority between slices and halts cleanly at `PC` with `vstart = k`; otherwise `InstructionInProgress` does not enter Debug Mode, and only the terminal `InstructionRetired` or synchronous `TrapEntered` completes the step and enters Debug Mode at the resulting `PC`. `InstructionInProgress` is forbidden in Debug Mode program-buffer execution (`cmderr = 3`).
   - **`FaultOnlyFirst` (`vle*ff`, RVV 1.0 §7.7):** For suppressible element memory exceptions (`PageFault`, `AccessFault`, `TargetRejected`, alignment faults), only absolute element index `0` (`i == 0`) raises a synchronous trap; any suppressible memory exception at active element `i > 0` (including when element `0` is masked off or in a resumed slice with `vstart > 0`) preserves `[0 .. i)`, shortens `vl = i`, clears `vstart = 0`, sets `mstatus.VS = Dirty`, and retires cleanly once (`InstructionRetired`). Instruction illegality, interrupts, and debug triggers are never suppressed. `UnknownCompletion` at element `0` or `i > 0` always stops further requests and quarantines the Machine.
   - **Quantum, `NoProgress`, and `DrainComplete`:** `InstructionInProgress` follows the existing quantum offset, forced-sync, and `Q + t` rules with `t = 54 × per_transaction_ticks`. A Hart returning `InstructionInProgress` remains `Runnable` (never `NoProgress`). Under `QuiesceRequested`, no new slice turn is admitted; the already-started slice finishes at a coherent outcome, and `DrainComplete` is acknowledged only by the ordinary Machine drain check after boundary receipt delivery, live host leases, and callbacks all finish (preserving `UnknownCompletion` quarantine).

## 2026-12-12 amendment: bounded single-attempt A/D update

The Architectural Hardening Wave 2 contract (`W2-2`) was approved by the owner on 2026-12-12. It supersedes the unbounded A/D-retry note in the 2026-11-08 device-delay amendment (`src/core/translation.rs`) so the composition-derived worst-case per-turn transaction bounds hold unconditionally against misbehaving or concurrently mutating external targets:

1. **Single-attempt cap (`0` retries):** Each page-table walk performs at most **one** walk-private load-reserved / store-conditional (`LR`/`SC`) attempt for step-9 leaf PTE `A`/`D` updates (`0` retries). A walk never loops back to step 2 or re-issues `LR`/`SC`.
2. **Immediate `HostBackend` termination on contention or SC failure:** If an external physical target returns `ConditionalStatus::Failure` on the `SC`, or if the `LR` observes that the PTE value changed between the walk read and the `LR` (after releasing the walk-private reservation), the walk terminates immediately with `SimulatorFailureKind::HostBackend` (`SimulatorFailure` at the Hart boundary per §5.3) rather than retrying unboundedly.
3. **Preserved `18` / `33` / `54` transaction bounds (§7.2):** Because a leaf PTE step-9 update consumes at most 2 physical transactions (`LR` + `SC`) alongside at most 3 Sv39 walk reads (`5` transactions total per walk), the exact composition-derived `TurnCompletionBound` values (`18` baseline, `33` `rva23-scalar`, `54` bounded RVV 1.0) remain strict upper bounds on every started turn without needing a competing-writer retry budget.

## 2026-12-13 amendment: capability-driven multi-level paging budget

The RVA23 Privileged Foundation Phase A contract (`Sv48`/`Sv57`) was approved on 2026-12-13. It parameterizes the §7.2 worst-case physical transaction counts by the configured `MaxPagingMode` capability while keeping every `Sv39` bound (`18` / `33` / `54`) and `src/capi` legacy profile behavior completely unchanged:

1. **Worst-case transactions per page-table walk `w(mode)`:** With at most `levels` PTE reads (`3` for `Sv39`, `4` for `Sv48`, `5` for `Sv57`) and at most one walk-private step-9 `LR`/`SC` A/D update (`2` transactions, `0` retries per the 2026-12-12 amendment), each walk consumes at most `w = levels + 2` transactions:
   - `Sv39`: `3 + 2 = 5` transactions per walk (`w = 5`, unchanged).
   - `Sv48`: `4 + 2 = 6` transactions per walk (`w = 6`).
   - `Sv57`: `5 + 2 = 7` transactions per walk (`w = 7`).
2. **Parameterized fetch and bounded-turn completion bounds (§7.2):**
   - **Instruction fetch:** Up to two 4 KiB-page-straddling parcels under compressed instruction sets (`2 × (w + 1)`): `12` (`Sv39`), `14` (`Sv48`), `16` (`Sv57`); uncompressed (`w + 1`): `6` / `7` / `8`.
   - **Baseline scalar profiles without `Zicclsm` (`rv64ima*` / `rv64imafd*`):** One 2-page-straddling fetch (`2 × (w + 1)`) plus one naturally aligned, page-confined data access (`w + 1`), totaling `3 × (w + 1)`: **`18`** (`Sv39`), **`21`** (`Sv48`), **`24`** (`Sv57`).
   - **`IsaProfile::Rva23Scalar` (`Zicclsm` + `Zicbom`) without resumable RVV:** One straddling fetch (`2 × (w + 1)`) plus two data-side walks (`2 × w`) plus up to `11` bus data/snapshot/rollback transactions (`4 × w + 13`): **`33`** (`Sv39`), **`37`** (`Sv48`), **`41`** (`Sv57`). (Misaligned `cbom`/`cbo.zero` consumes at most `2 × (w + 1) + w + 8 = 3 × w + 10`, which is strictly smaller for all `w >= 3`.)
   - **Bounded resumable RVV 1.0 (`ElementResumable` / `FaultOnlyFirst`):** One straddling fetch (`2 × (w + 1)`) plus at most `2` reused element sub-span walks (`2 × w`) plus up to `32` element coalesced bus transactions (`11` snapshots + `11` writes + `10` rollbacks) (`4 × w + 34`): **`54`** (`Sv39`), **`58`** (`Sv48`), **`62`** (`Sv57`).
3. **Capability-derived invariant:** Every `TurnCompletionBound`, `TransactionBudget`, `ext::oracle` budget check, and extension data-side transaction check derives its limit from `(isa, max_paging_mode, composition)`, so configuring `Sv39` yields identical `18` / `33` / `54` numbers and configuring `Sv48` or `Sv57` never hits false turn-budget exhaustion or underestimates TLM worst-case completion horizons.

## 17.3 Amendment (2026-12-16): Hypervisor two-stage paging walk budgets (`H` M4-B)

When `hypervisor == true` (`H` enabled), a virtualized (`V=1`), `MPRV=1 && MPV=1`, or `hlv.*`/`hlvx.*`/`hsv.*` memory translation composes VS-stage (`vsatp`) with G-stage (`hgatp`). With `w1 = max_paging_mode.max_walk_transactions()` (`5` / `6` / `7` for `Sv39` / `Sv48` / `Sv57`), one two-stage walk issues at most:

- `(w1 - 2) × (w1 + 1)` physical transactions to read the VS-stage levels through G-stage (including implicit G-stage `A`-bit updates), plus
- `w1 + 2` transactions for an implicit VS-stage PTE `A`/`D` update (translated via G-stage `Store` walk including implicit G-stage `D`-bit update), plus
- `w1` transactions for the final GPA-to-HPA G-stage translation,

which equals **`w_2stage = w1 × (w1 + 1)`** (`30` for `Sv39`/`Sv39x4`, `42` for `Sv48`/`Sv48x4`, `56` for `Sv57`/`Sv57x4`).

The existing parameterized §7.2 formulas apply unchanged with `w = max_paging_mode.max_walk_transactions_for_hypervisor(hypervisor)`:

| Mode | `w` (H=false / H=true) | Fetch (`2×(w+1)`) | Baseline (`3×(w+1)`) | `Rva23Scalar` (`4×w+13`) | `RVV / Resumable` (`4×w+34`) |
|---|---|---|---|---|---|
| `Sv39` | `5` / `30` | `12` / `62` | `18` / `93` | `33` / `133` | `54` / `154` |
| `Sv48` | `6` / `42` | `14` / `86` | `21` / `129` | `37` / `181` | `58` / `202` |
| `Sv57` | `7` / `56` | `16` / `114` | `24` / `171` | `41` / `237` | `62` / `258` |

When `hypervisor == false`, every bound preserves its exact prior value unchanged.

## 2026-12-19 amendment: writable mcountinhibit, Sscofpmf overflow, and fast-batch counter boundaries

The Milestone 6 contract (`M6-B`, [Milestone 6 development plan](../../dev-plan.md)) was approved by the owner on 2026-12-19. When `Sscofpmf` 1.0 is enabled (`sscofpmf == true`, default on `IsaProfile::Rva23S64` and configurable via `MachineConfig::with_sscofpmf`), this amendment supersedes the read-only-zero `mcountinhibit` and Zicntr-only (`0x7`) counter-gating clauses of the 2026-12-08 OS Boot amendment, extends that amendment's items 1 and 2 by widening `mideleg` with bit 13 (`LCOFI`), making delegated `sip.LCOFIP` writable, and appending `LCOFI` to intra-tier interrupt priority, and defines the target `M6-B` fast-batch counter and overflow boundary (`src/csr/mod.rs`, `src/core/fast.rs`, `src/core/mod.rs`):

1. **Writable `mcountinhibit`, `Sscofpmf` CSRs, and `LCOFI` state (§3, §6.2):**
   - When `sscofpmf == false`, `mcountinhibit` (`0x320`), `mhpmevent3..31` (`0x323..=0x33F`), and `mhpmcounter3..31` (`0xB03..=0xB1F`) remain read-only zero, `mcounteren`, `scounteren`, and (when `hypervisor == true`) `hcounteren` (`0x606`) retain writable mask `0x7` (`CY`, `TM`, `IR`), `scountovf` (`0xDA0`) and `hpmcounter3..31` (`0xC03..=0xC1F`) remain unimplemented, and bit 13 (`LCOFI`) of `mip`, `mie`, and `mideleg` remains read-only zero.
   - When `sscofpmf == true`, `mcountinhibit` (`0x320`) is writable over `MCOUNTINHIBIT_MASK = 0x0000_0000_FFFF_FFFD` (`CY` bit 0, `IR` bit 2, and `HPM3..HPM31` bits `3..=31`, while bit 1 `TM` and bits `[63:32]` remain read-only zero). `mcounteren` (`0x306`), `scounteren` (`0x106`), and (when `hypervisor == true`) `hcounteren` (`0x606`) widen to `0x0000_0000_FFFF_FFFF` (`CY`, `TM`, `IR`, and `HPM3..HPM31`), gating lower-privilege reads of `hpmcounter3..31` (`0xC03..=0xC1F`) and filtering the read-only Supervisor overflow summary `scountovf` (`0xDA0`, bits `[31:3]` reflecting `mhpmevent3..31.OF`: unmasked in M-mode, masked by `mcounteren` in `V = 0` S-mode, masked by `mcounteren & hcounteren` in `V = 1` VS-mode, and trapping on writes or on U-mode and VU-mode reads).
   - `mhpmevent3..31` (`0x323..=0x33F`) expose `OF` (bit 63), mode-inhibit bits `MINH` (bit 62), `SINH` (bit 61), and `UINH` (bit 60), plus `VSINH` (bit 59) and `VUINH` (bit 58) when `hypervisor == true`, and `EVENT_MASK` (`bits [55:0]`). `mhpmcounter3..31` (`0xB03..=0xB1F`) are 64-bit read-write counters.
   - Local Counter Overflow Interrupt (`LCOFI`, interrupt cause `13`, `LCOFI_BIT = 1 << 13`) is writable in `mip`, `mie`, and `mideleg`. When `mideleg[13] == 1`, `LCOFI` is visible in `sie` and `sip` (including software-writable `sip.LCOFIP`). Because `hideleg[13]` is read-only zero, `LCOFI` targets M-mode (`mideleg[13] == 0`) or HS-mode (`mideleg[13] == 1`) and never targets VS-mode directly. When `sscofpmf == true && hypervisor == false`, M-mode interrupts outrank S-mode interrupts and intra-tier priority is `MEI (11) > MSI (3) > MTI (7) > SEI (9) > SSI (1) > STI (5) > LCOFI (13)` (yielding `SEI > SSI > STI > LCOFI` among delegated S-mode causes; see the `M6-C` amendment below when `hypervisor == true`).
2. **Base-counter inhibition (`mcountinhibit.CY` and `mcountinhibit.IR`) versus active event-counting HPMs (§3.1, §5.1, §6.3):**
   - Base counters `mcycle` (`CY`, bit 0) and `minstret` (`IR`, bit 2) have no `OF` flag and never assert `LCOFI`. Because all CSR instructions (including writes to `mcountinhibit`, `mcycle`, and `minstret`) exit fast blocks before executing ([ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md) §2.4.2), `mcountinhibit.CY` and `mcountinhibit.IR` cannot change inside an admitted fast batch (while single-step CSR writes to `mcountinhibit` continue to apply the pre-instruction `mcountinhibit` snapshot on the writing instruction so changes take effect starting on the next instruction).
   - M6-B shall admit native fast batches in `RiscvCore::can_run_fast_batch` regardless of `mcountinhibit.CY` and `mcountinhibit.IR`, removing Milestone 3's conservative `(mcountinhibit & 0b101) != 0` rejection in `CsrFile::has_active_hpm_counter`. Unobserved bulk retirement via `CsrFile::add_retired_counters(executed)` advances `mcycle` by `executed` (wrapping modulo `2^64`) only when `!sscofpmf || mcountinhibit.CY == 0` and advances `minstret` by `executed` (wrapping modulo `2^64`) only when `!sscofpmf || mcountinhibit.IR == 0`. Platform `mtime`, completed Hart-turn budgets, and Machine virtual time (`completed_turns * iss_tick`) advance unconditionally by `executed` regardless of `mcountinhibit` (§3, §5.1).
   - By contrast, an HPM counter `k` (`3..=31`, selector `mhpmevent[k - 3]`) is actively counting in the Hart's current `(privilege, V)` mode iff `sscofpmf == true`, `mcountinhibit[k] == 0`, `(mhpmevent[k - 3] & EVENT_MASK)` selects an implemented architectural event (`EVENT_FENCE = 1`, counting retired ordinary 32-bit RV64I `FENCE` instructions while excluding `FENCE.TSO` `0x8330_000F` and, when `has_rva23_scalar()` is enabled, `Zihintpause` `PAUSE` `0x0100_000F`; `src/core/mod.rs:3288-3295`), and the inhibit bit for the current `(privilege, V)` mode in `mhpmevent[k - 3]` is `0`: `MINH` in M-mode (`V = 0`), `SINH` in HS-mode (`Supervisor, V = 0`), `UINH` in U-mode (`User, V = 0`), `VSINH` in VS-mode (`Supervisor, V = 1`), and `VUINH` in VU-mode (`User, V = 1`). HPM counters with `EVENT_NONE` (`0`), unimplemented non-matching selectors, `mcountinhibit[k] == 1`, or the current mode's inhibit bit set to `1` cannot increment or overflow in `(privilege, V)` and remain eligible for fast batching.
3. **Exact fallback and overflow boundary for active HPMs and `LCOFI` across `M`, `S`, `U`, `VS`, and `VU` (§6.2, §6.3, §15):**
   - Because `FastBlockCache` lowers base `FENCE` instructions as in-block no-ops without per-instruction HPM updates, the fast path must never retire a counted event instruction without exact single-step `mhpmcounter`, `mhpmevent.OF`, `scountovf`, and `mip.LCOFIP` equivalence:
     - Whenever any HPM counter `3..=31` is actively counting `EVENT_FENCE` and uninhibited in the current `(privilege, V)` mode (`CsrFile::has_active_hpm_counter`), fast-batch admission (or per-op execution before any counted `FENCE`) must fall back to single-step unless in-batch execution explicitly increments every matching uninhibited `mhpmcounter3..31` register on the retiring event instruction and enforces the exact post-retirement overflow boundary below.
   - Across all five execution modes (`M`, `S` / `HS`, `U`, `VS`, and `VU`) and all `LCOFI` enable and delegation states, a `u64::MAX -> 0` wrap on an uninhibited active `mhpmcounter[k - 3]` obeys these rules:
     - **Prior `OF == 0` at `u64::MAX -> 0` wrap:** Retirement of the overflowing event instruction wraps `mhpmcounter[k - 3]` to `0`, sets `mhpmevent[k - 3].OF = 1` (immediately reflected in `scountovf`), and sets `mip.LCOFIP = 1` (bit 13). Any batched execution must stop at that exact post-retirement boundary before any following instruction can observe stale counter, `OF`, `scountovf`, `mip`, or `sip` state or fetch past a newly takeable interrupt:
       - If `LCOFI` is locally enabled (`mie.LCOFIE == 1`) and globally enabled at its target tier (M-mode when `mideleg[13] == 0` and `privilege != Machine || mstatus.MIE == 1`, covering `S` and `HS`, `U`, `VS`, `VU`, and `M` with `mstatus.MIE == 1`, or HS-mode when `mideleg[13] == 1` and `V == 1 || privilege == User || (privilege == Supervisor && mstatus.SIE == 1)`, covering `VS`, `VU`, `V = 0` `U`, and `V = 0` `HS` with `mstatus.SIE == 1`, and never `M`), the next Hart turn takes `LCOFI` (or a higher-priority takeable interrupt at that boundary) before fetching the next instruction.
       - If `LCOFI` is masked (`mie.LCOFIE == 0`, or `mideleg[13] == 0` in M-mode with `mstatus.MIE == 0`, or `mideleg[13] == 1` in M-mode or in `V = 0` HS-mode with `mstatus.SIE == 0`), the masked `LCOFI` itself causes no interrupt trap at that boundary (any other pending eligible interrupt evaluated by `RiscvCore::accepted_interrupt()` still applies normally), while `mhpmcounter[k - 3] == 0`, `mhpmevent[k - 3].OF == 1`, and `mip.LCOFIP == 1` remain latched for later CSR reads, `WFI` wake (`mip & mie`), or subsequent unmasking, delegation, or privilege transitions.
     - **Prior `OF == 1` at `u64::MAX -> 0` wrap (or explicit software CSR write setting `OF = 1`):** `mhpmcounter[k - 3]` wraps to `0` (or `OF` becomes `1` on the CSR write) without setting `mip.LCOFIP`.
     - **Pre-existing pending `mip.LCOFIP == 1` at batch admission:** `RiscvCore::can_run_fast_batch` rejects batch admission (`executed == 0`) via `RiscvCore::accepted_interrupt().is_some()` whenever `LCOFI` is takeable in the current `(privilege, V)` state. When `LCOFI` is masked, a masked pending `LCOFI` itself causes neither an interrupt trap nor a fast-batch admission rejection (because no instruction inside an admitted fast batch can read CSRs or modify `mie`, `mideleg`, `mstatus`, `privilege`, or `V`), while any other pending eligible interrupt via `RiscvCore::accepted_interrupt()` or independent admission guard in `RiscvCore::can_run_fast_batch` still applies.

## 2026-12-19 amendment: hypervisor virtual interrupts, vstimecmp, and virtualized fast-batch boundaries

The Milestone 6 contract (`M6-C`, [Milestone 6 development plan](../../dev-plan.md)) was approved by the owner on 2026-12-19. When the Hypervisor extension (`H` 1.0, `hypervisor == true`, default on `IsaProfile::Rva23S64` and configurable via `MachineConfig::with_hypervisor`) is enabled, this amendment reconciles the 2026-12-08 M-and-S interrupt and `Sstc` rules with three-tier `M -> HS -> VS` interrupt delivery, virtual timer compare (`vstimecmp` + `htimedelta`), and target `M6-C` native `V = 1` fast-batch execution (`src/csr/mod.rs`, `src/core/mod.rs`, `src/core/trap.rs`, `src/core/fast.rs`, `src/machine/mod.rs`):

1. **Three-tier `M -> HS -> VS` interrupt delegation, `hvip` / `hie` / `hideleg` aliasing, and priority (§6.1, §6.2):**
   - **Delegation masks (`mideleg` and `hideleg`):** When `hypervisor == true`, `mideleg` (`0x303`) hardwires `VIRTUAL_SUPERVISOR_INTERRUPTS` (`0x444`: `VSSI` bit 2, `VSTI` bit 6, `VSEI` bit 10) to read-only `1` alongside writable `SUPERVISOR_INTERRUPTS` (`0x222`: `SSI` bit 1, `STI` bit 5, `SEI` bit 9) and (when `sscofpmf == true`) `LCOFI` (bit 13). Machine interrupt bits (`3`, `7`, `11`) and `SGEI` (`bit 12`, with `GEILEN = 0` and read-only-zero `hgeip`, `hgeie`, and `hstatus.VGEIN`) remain read-only zero. `hideleg` (`0x603`) is writable solely over `VIRTUAL_SUPERVISOR_INTERRUPTS` (`0x444`). All non-VS bits in `hideleg`, including `SSI`, `STI`, `SEI`, and `LCOFI`, remain read-only zero: `VSSI`, `VSTI`, and `VSEI` always delegate past M-mode to HS-mode (`hideleg[i] == 0`) or VS-mode (`hideleg[i] == 1`), whereas `LCOFI` delegates at most from M-mode (`mideleg[13] == 0`) to HS-mode (`mideleg[13] == 1`).
   - **Injected pending state (`hvip`), virtual timer pending (`VSTIP`), and CSR views (`hip`, `hie`, `sip`, `sie`, `vsip`, `vsie`):** `hvip` (`0x645`) holds hypervisor-injected pending bits over `0x444` (`VSSIP`, `VSTIP`, `VSEIP`). Effective `mip()` (`0x344`) synthesizes bits `2`, `6`, and `10` from `(hvip & 0x444)`, and when `vsstc_enabled()` holds (`hypervisor && menvcfg.STCE == 1 && henvcfg.STCE == 1`), ORs bit `6` (`VSTIP`) with the unsigned 64-bit virtual-time comparison `mtime.wrapping_add(htimedelta) >= vstimecmp` (unlike `mip.STIP`, where `menvcfg.STCE == 1` replaces the software bit with `mtime >= stimecmp`, `VSTIP` is the logical OR of `hvip.VSTIP` and the `STCE`-gated `vstimecmp` comparator, and reduces to `hvip.VSTIP` alone whenever `menvcfg.STCE == 0` or `henvcfg.STCE == 0`). `hip` (`0x644`) reads `mip() & 0x444` and writes only `VSSIP` (bit 2, updating `hvip.VSSIP`). `hie` (`0x604`) reads and writes `mie & 0x444`. Host `sip` (`0x144`) and `sie` (`0x104`) at `V = 0` expose only `mideleg & (0x222 | LCOFI_BIT)`. `vsip` (`0x244`) and `vsie` (`0x204`), together with `sip` and `sie` accessed at `V = 1`, project `((mip() & hideleg & 0x444) >> 1)` and `((mie & hideleg & 0x444) >> 1)` onto standard supervisor positions `1`, `5`, and `9` (`vsip` writes only `SSIP` bit 1 into `hvip.VSSIP` when `hideleg.VSSI == 1`, while `VSTIP` and `VSEIP` are read-only in `vsip` and `mip`).
   - **Target-tier selection (`M -> HS -> VS`) and intra-tier priority (`RiscvCore::accepted_interrupt`):** From `mip_mie = mip() & mie()`, the Hart evaluates target privilege tiers in strict order `M -> HS -> VS` (Privileged Spec `20250508` §21.6.2, Hypervisor Trap Entry) before comparing cause priority within the winning tier:
     1. **M-mode target (`mip_mie & ~mideleg`):** Globally enabled when `privilege != Machine` (across `HS`, `U`, `VS`, and `VU`) or `(privilege == Machine && mstatus.MIE == 1)`. Traps into M-mode (`V <- 0`, `mstatus.MPV <- prev_v`, `mstatus.MPP <- source_privilege`).
     2. **HS-mode target (`mip_mie & mideleg & ~hideleg`):** Globally disabled in M-mode, globally enabled at `V = 0` when `privilege == User` or `(privilege == Supervisor && mstatus.SIE == 1)`, and always globally enabled throughout `V = 1` (`VS` and `VU`, independent of `mstatus.SIE` and `vsstatus.SIE`). Traps into HS-mode (`V <- 0`, `hstatus.SPV <- prev_v`, `hstatus.SPVP` recording interrupted `V = 1` privilege, and `scause` preserving raw cause codes including `2`, `6`, `10`, and `13`).
     3. **VS-mode target (`mip_mie & mideleg & hideleg`):** Globally disabled whenever `V = 0` (`M`, `HS`, and `U`), and globally enabled at `V = 1` when `privilege == User` (`VU`) or `(privilege == Supervisor && vsstatus.SIE == 1)` (`VS`). Traps into VS-mode (`V <- 1`, `vscause` translating virtual causes `2`, `6`, and `10` to supervisor codes `1`, `5`, and `9`, and `vstvec` vectoring by the translated code).
     - Within the first globally enabled target tier that has a nonzero pending-and-locally-enabled set, cause priority follows Privileged Spec `20250508` §21.2.3 (`hvip` / `hip` / `hie`) and `Sscofpmf`: `MEI (11) > MSI (3) > MTI (7) > SEI (9) > SSI (1) > STI (5) > VSEI (10) > VSSI (2) > VSTI (6) > LCOFI (13)`.
2. **Unsigned modulo-`2^64` `vstimecmp` + `htimedelta` fast-batch cap and `WFI` idle jump (`run_fast_batch` and `settle_wait`, §6.3, §8):**
   - **Comparator gate and virtual clock:** `vstimecmp` (`0x24D`, reset `u64::MAX`, accessed directly or via `stimecmp` `0x14D` at `V = 1`) drives `VSTIP` iff `vsstc_enabled()` holds (`hypervisor && menvcfg.STCE == 1 && henvcfg.STCE == 1`; `mcounteren.TM` and `hcounteren.TM` gate lower-privilege CSR accesses to `stimecmp` and `vstimecmp`, not comparator evaluation). Virtual time is the unsigned modulo-`2^64` sum `vtime = mtime.wrapping_add(htimedelta)`, compared with unsigned 64-bit ordering (`vtime >= vstimecmp`).
   - **Fast-batch timer cap (`Machine::run_fast_batch`):** After publishing `mtime` and Platform interrupt lines to the Hart and confirming `can_run_fast_batch()` (`accepted_interrupt().is_none()`), `run_fast_batch` caps `limit = max_steps.min(4096)` across all locally enabled comparators before applying the Platform `mtime` non-wrap cap (`mtime + limit <= u64::MAX`, falling back to single-step when `limit == 0`):
     - `mie.MTIE == 1` (bit 7) and `mtime < mtimecmp`: `limit = limit.min(mtimecmp - mtime)`.
     - `menvcfg.STCE == 1`, `mie.STIE == 1` (bit 5), and `mtime < stimecmp`: `limit = limit.min(stimecmp - mtime)`.
     - `vsstc_enabled()`, `mie.VSTIE == 1` (bit 6, shared with `hie.VSTIE` and `hideleg`-gated `vsie.STIE`), and `vtime < vstimecmp`: `limit = limit.min(vstimecmp - vtime)`.
   - **Compare equality, mid-batch compare, wraparound in both directions, and masked-pending versus locally enabled behavior:**
     - *Compare equality (`vtime == vstimecmp`) or already-pending (`vtime > vstimecmp`) at batch admission:* `VSTIP` is already `1`. If `VSTI` is takeable (locally enabled in `mie.VSTIE` and globally enabled in HS or VS), `accepted_interrupt()` returns `Some(...)`, `can_run_fast_batch()` refuses admission (`executed == 0`), and single-step enters the interrupt trap before fetching. If `VSTI` is masked (either `mie.VSTIE == 0`, or globally masked such as `hideleg.VSTI == 1` while `V = 0` or while `V = 1` in VS-mode with `vsstatus.SIE == 0`, or `hideleg.VSTI == 0` in M-mode or in `V = 0` HS-mode with `mstatus.SIE == 0`), `vtime < vstimecmp` is false and the masked pending timer itself neither blocks nor zero-caps fast batching.
     - *Mid-batch compare (`vtime < vstimecmp` with `vsstc_enabled() && mie.VSTIE == 1`):* Capping on locally enabled `mie.VSTIE == 1` independent of current global enable guarantees that `vtime` never crosses `vstimecmp` mid-batch whether `VSTI` targets HS-mode (`hideleg.VSTI == 0`) or VS-mode (`hideleg.VSTI == 1`). Retiring the full `delta = vstimecmp - vtime` steps advances `mtime` by `delta`, publishes `next_mtime` with `next_mtime.wrapping_add(htimedelta) == vstimecmp` (`VSTIP = 1`), and returns to the Machine boundary so the next step re-evaluates `accepted_interrupt()` before fetching step `delta + 1`.
     - *Unsigned modulo-`2^64` wraparound in both directions and invariant masking versus dynamic `VSTIP`:* Because each native fast-batch retirement advances `mtime` by `1` (`iss_tick = 1`, zero transport delay) with `mtime + limit <= u64::MAX` and constant `htimedelta`, step `j` (`0 <= j <= limit`) observes `vtime_j = (mtime + j).wrapping_add(htimedelta) = vtime.wrapping_add(j)`. Both forward wraparound (`mtime + htimedelta >= 2^64`, including two's-complement negative guest offsets `htimedelta = 2^64 - D` once `mtime >= D`, placing `vtime` in `[0, vstimecmp)` whenever the wrapped `vtime < vstimecmp`, while `vstimecmp == 0` or any wrapped `vtime >= vstimecmp` already satisfies `vtime >= vstimecmp`) and high-range underflow wraparound (`mtime < D` with `htimedelta = 2^64 - D`, placing `vtime = 2^64 - (D - mtime)` near `u64::MAX`) preserve exact unsigned distance whenever `vtime < vstimecmp`: `vtime + j < vstimecmp <= u64::MAX` cannot wrap past `u64::MAX` before reaching `vstimecmp`. Conversely, when `vtime >= vstimecmp` at batch admission (`VSTI` masked-pending, since takeable `VSTI` is rejected before admission), `vtime_j` *can* wrap past `u64::MAX -> 0` during the batch; when `hvip.VSTIP == 0`, effective `VSTIP` (`hvip.VSTIP || (vtime_j >= vstimecmp)`) can therefore transition `1 -> 0` upon wrapping into `[0, vstimecmp)` (when `vstimecmp > 0`) and potentially `0 -> 1` again within the same batch for sufficiently small `vstimecmp`. This remains exact because **interrupt masking is invariant** inside an admitted batch (`privilege`, `V`, `mideleg`, `hideleg`, `mstatus.MIE`, `mstatus.SIE`, `vsstatus.SIE`, and `mie` cannot change) and CSR reads and `WFI` are excluded from `FastBlock` execution, so `VSTI` is neither takeable nor guest-observable at any mid-batch step, and effective `VSTIP` / `mip()` is recomputed directly from republished `next_mtime` at the next architectural boundary on batch exit.
   - **`WFI` wake and idle jump (`execute_turn`, `wfi_wake_pending`, and `settle_wait`):** Per Privileged Spec `20250508` §3.3.3 (`WFI`) and §21.6.2 (Hypervisor Trap Entry, after applying `TW` and `VTW` trap checks on `WFI` execution), the Hart's architectural `WFI` wake check in `RiscvCore::execute_turn` wakes whenever `(mip() & mie()) != 0`, independent of `mstatus.MIE`, `mstatus.SIE`, `vsstatus.SIE`, `mideleg`, `hideleg`, and `(privilege, V)` (whereas `Machine::wfi_wake_pending` checks whether a waiting Hart can wake or advance, additionally returning `true` when `haltreq` is pending or when any locally enabled future timer compare across `mtimecmp`, `stimecmp`, or `vstimecmp` is armed). Consequently, `settle_wait` executes only while `(mip() & mie()) == 0`: whenever `vsstc_enabled() && mie.VSTIE == 1`, `VSTIP` is `0` (`hvip.VSTIP == 0` and `vtime < vstimecmp`), producing `vstimer_delta = vstimecmp - vtime` (`> 0`). `settle_wait` takes the minimum across all locally enabled future timer deltas (`mtimer_delta` from `mtimecmp`, `stimer_delta` from `stimecmp`, and `vstimer_delta` from `vstimecmp`) and any `virtual_deadline` delta, advances Platform time via `advance_idle_jump` (checked against monotonic `virtual_time` overflow and wrapping on `mtime`), republishes `mtime` (reaching `mtime.wrapping_add(htimedelta) == vstimecmp` and asserting `VSTIP` when `vstimecmp` wins or ties that minimum, or stopping earlier when another enabled timer compare or `virtual_deadline` precedes it), and performs the §8.2 control-only wait-state re-evaluation before any normal turn.
3. **Exact next-boundary re-evaluation and `V = 1` native fast-batch admission (§6.2, §6.3, §12.1):**
   - **Next-boundary re-evaluation on delegation, enable, and competing interrupts:** Every CSR write, `mret`, `sret`, `wfi`, `ecall`, `ebreak`, `hlv.*` / `hlvx.*` / `hsv.*`, `hfence.*` / `hinval.*`, MMIO transaction, and synchronous trap is excluded from `FastBlock` execution and runs on the single-step path, and every retiring fast batch republishes `next_mtime` and Platform lines on exit. Any mutation to `hvip`, `mip` / `hip` / `sip` / `vsip`, `mie` / `hie` / `sie` / `vsie`, `mideleg`, `hideleg`, `mstatus` / `sstatus` / `hstatus` / `vsstatus`, `menvcfg` / `henvcfg`, `stimecmp` / `vstimecmp` / `htimedelta`, `privilege`, or `V`, or any timer crossing or host-admitted PLIC, UART, or HTIF input at a batch boundary, re-evaluates `accepted_interrupt()` (and `mip & mie` `WFI` wake) at the immediately following pre-fetch architectural boundary, resolving competing M, HS, and VS causes by `M -> HS -> VS` target tier and intra-tier priority before any subsequent instruction or fast batch executes.
   - **`V = 1` native fast-batch admission rule:** Milestone 6 (`M6-C`) shall replace Milestone 4's blanket `V = 1` fast-batch exclusion (`!state.virtualized && !state.effective_data_virtualized()`, still active prior to `M6-C`) on the unobserved native RAM route (`Transport::Native`, `quantum == 0`) in `RiscvCore::can_run_fast_batch` with an exclusion of **only** `state.privilege == PrivilegeMode::Machine && state.effective_data_virtualized()` (M-mode with `mstatus.MPRV == 1`, `mstatus.MPP != Machine`, and `mstatus.MPV == 1`, where `V = 0` M-mode fetch mixes with two-stage `V = 1` data translation), unless a later amendment backed by profiling evidence and dedicated fast-vs-single-step parity proof explicitly admits that mixed mode. Admitted `V = 1` (`VS` and `VU`) fast batches must remain observationally indistinguishable from single-step execution across all four `(vsatp, hgatp)` `Bare` and paged combinations (never routing `vsatp == Bare && hgatp != Bare` into untranslated bare host RAM), full two-stage `SoftwareTlb` tagging and VS+G tracked page-table store coherence, `Svade` / `Svadu` (`menvcfg.ADUE` and `henvcfg.ADUE`), `Svnapot`, `Svpbmt`, host `PMP`, `vsatp`-driven pointer-mask sign- versus zero-extension, dual `fp_state_not_off` (`mstatus.FS != Off && vsstatus.FS != Off`) gating and dirty updates to both `mstatus.FS` and `vsstatus.FS`, `VS` and `Smstateen` / `Ssstateen` context guards, and warmed `FastBlockCache` reuse across `(privilege, V)` transitions with zero-effect pre-instruction fallback on any disallowed or trapping operation.
4. **Preservation of ADR-0001, ADR-0002, ADR-0003, and ADR-0005 boundaries (§17):**
   - [ADR-0001](0001-hart-execution-outcome-and-observation.md) single-step semantic authority, exact pre-instruction zero-effect fallback, and complete bypass of fast batching whenever `observation_demand` or Debug Mode is active remain unchanged.
   - [ADR-0002](0002-physical-access-transaction-and-fault.md) physical access transactions, target fault versus `SimulatorFailure` and `UnknownCompletion` quarantine, blocking and non-blocking TLM + DMI delay accounting (2026-11-04 through 2026-11-08 amendments), temporal-decoupling `quantum` semantics, and this ADR's §7.2 / §17.3 two-stage `TurnCompletionBound` budgets (`w_2stage = w1 × (w1 + 1)`) remain completely unchanged; fast batching remains restricted to `Transport::Native` with `quantum == 0`.
   - [ADR-0003](0003-runner-machine-and-platform-ownership.md) Runner, Machine, Platform, and Hart ownership boundaries and external-kernel C ABI grant accounting remain unchanged.
   - [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md) three-tier modularity and §2.4.2 mandatory fast-path exclusions (all `Custom` and unratified draft extensions, CSR instructions, privileged and hypervisor system instructions including `hlv.*` / `hlvx.*` / `hsv.*` and `hfence.*` / `hinval.*`, `Zicbom` / `Zicboz`, atomics, `ElementResumable` and `FaultOnlyFirst` vector memory operations, traps, interrupts, and Debug Mode) remain strictly enforced.

## 18. Source and test map

The current repository evidence that motivates this contract includes:

- Hart stepping, fetch/decode/execute integration, and current result boundaries:
  [`src/core/mod.rs`](../../../src/core/mod.rs),
  [`src/execute/mod.rs`](../../../src/execute/mod.rs), and
  [`src/executor.rs`](../../../src/executor.rs).
- Trap causes/context and CSR counter/interrupt state:
  [`src/core/trap.rs`](../../../src/core/trap.rs),
  [`src/csr/mod.rs`](../../../src/csr/mod.rs), and
  [`src/isa/rv64i/system.rs`](../../../src/isa/rv64i/system.rs).
- Physical/MMU access paths and translation-stage effects:
  [`src/memory/mod.rs`](../../../src/memory/mod.rs),
  [`src/mmu/mod.rs`](../../../src/mmu/mod.rs),
  [`src/mmu/pte.rs`](../../../src/mmu/pte.rs), and
  [`src/mmu/sv39.rs`](../../../src/mmu/sv39.rs) (standalone legacy translator/tlb/physical submodules existed when accepted and were removed in P1-4).
- Existing Platform/peripheral vocabulary:
  [`src/peripherals/clint.rs`](../../../src/peripherals/clint.rs),
  [`src/peripherals/plic.rs`](../../../src/peripherals/plic.rs), and
  [`src/peripherals/uart16550.rs`](../../../src/peripherals/uart16550.rs) (legacy standalone TLM time/bus/payload/status/traits modules existed when accepted and were removed in P1-4).
- The debugger and breakpoint/watchpoint boundaries under src/debug that existed
  when this ADR was accepted (removed with the unused GDB RSP debugger in Stage 6 U6).
- Focused component/integration evidence for executor behavior, traps, privilege,
  CSR state, and peripherals:
  [`tests/executor.rs`](../../../tests/executor.rs),
  [`tests/trap_test.rs`](../../../tests/trap_test.rs),
  [`tests/privilege_transition_test.rs`](../../../tests/privilege_transition_test.rs),
  [`tests/csr_basic_test.rs`](../../../tests/csr_basic_test.rs),
  [`tests/csr_access_test.rs`](../../../tests/csr_access_test.rs),
  [`tests/peripheral_tests.rs`](../../../tests/peripheral_tests.rs), and
  [`tests/peripheral_proptest.rs`](../../../tests/peripheral_proptest.rs) (legacy standalone TLM/MMU test suites existed when accepted and were removed in P1-4).

These sources and tests show the current component vocabulary and gaps; they are
not evidence that interrupt/time/stop integration already exists. Future
implementation work must add focused tests for the verification scenarios above
and then update the current-state evidence with actual results. This accepted ADR
has no superseding record.
