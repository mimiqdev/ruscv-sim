# ADR-0008: Advanced Interrupt Architecture (`Smaia`/`Ssaia`, IMSIC, APLIC)

**Status:** Accepted
**Authority:** Normative architectural contract for Milestone 10 (active in [docs/dev-plan.md](../../dev-plan.md)). It amends [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md) §§6.1, 6.2, 8.1 and its Milestone 6 interrupt amendment, [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) §§5, 6.1 and 6.2, and [ADR-0007](0007-architectural-checkpoint-and-restore.md) §§3.1, 4 and 6.4. It is not an implementation-status claim: source code and passing tests establish implemented behavior.
**Date:** 2026-12-22
**Accepted:** 2026-12-22
**Owner:** Interrupt architecture and state ownership
**Related decisions:** [ADR-0002](0002-physical-access-transaction-and-fault.md), [ADR-0003](0003-runner-machine-and-platform-ownership.md), [ADR-0004](0004-interrupt-time-scheduling-and-stop-boundaries.md), [ADR-0005](0005-pluggable-isa-csr-and-fast-path-boundaries.md), [ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md), [ADR-0007](0007-architectural-checkpoint-and-restore.md)

> This record decides who owns each piece of AIA state, how a message-signaled interrupt (MSI) travels from its writer to a Hart, how AIA changes interrupt selection and WFI, and which optional parts of the specification are implemented. The specification is *The RISC-V Advanced Interrupt Architecture*, ratified version 1.0, document version `20250312` ("AIA" below).

## 1. Context and problem statement

`ruscv-virt` and `ruscv-ref-soc` deliver external interrupts through a PLIC 1.0.0 and IPIs through CLINT `msip` ([ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) §5). This has four consequences:

1. **KVM guests have no hardware interrupt delivery.** `GEILEN` is `0`, so `hgeip`, `hgeie`, and `hstatus.VGEIN` are read-only zero. The hypervisor must trap and emulate every guest interrupt-controller access, and inject every guest external interrupt through `hvip`.
2. **S-mode IPIs go through M-mode.** Linux must make an SBI call for each IPI. With an IMSIC, S-mode sends an IPI with one store.
3. **There is no MSI target.** PCIe and a RISC-V IOMMU both need one, so neither can start.
4. **Current server-class software paths are untested.** The pinned software already contains them, but no `ruscv-sim` board can reach them.

The pinned artifacts were checked for this record. No pin has to change:

| Artifact | AIA support found |
| --- | --- |
| OpenSBI v1.9 | IMSIC and APLIC drivers, `mtopi` trap loop, `mstateen0` AIA bits |
| Alpine `linux-lts-6.12.120-r0` | `CONFIG_RISCV_APLIC`, `CONFIG_RISCV_APLIC_MSI`, `CONFIG_RISCV_IMSIC` all `=y` |
| Linux 6.12.120 KVM build | The same three options `=y`, plus the in-kernel KVM AIA device |
| Pinned `kvmtool` | Creates the KVM AIA device when `Ssaia` is available |
| ACT4 (pinned commit) | **None.** No AIA tests; only documentation and `Smcsrind` coverpoint files mention it |
| Sail `0.17.1` | **None.** It models `Smcsrind`/`Sscsrind`, not `Smaia`/`Ssaia` |

The last two rows mean there is no ACT4 or Sail oracle for this work. §10 says what replaces it and what may be claimed.

## 2. Decision summary

| # | Decision |
| --- | --- |
| D1 | AIA is **opt-in per Machine** and off by default. With AIA off, every observable, including CSR legality, checkpoint bytes, and replay headers, is unchanged. (§3) |
| D2 | **IMSIC interrupt files are Hart state.** The Platform owns only their memory-mapped doorbell pages. (§4.1) |
| D3 | An MSI is a Platform write that becomes a set-pending deposit. The Machine moves deposits into the target Hart **before the turn result is returned**, so no deposit is outstanding at an inter-turn boundary. (§4.2) |
| D4 | The APLIC is a **Platform device that replaces the PLIC**. It keeps the existing source numbers. It has one M-level root domain and one S-level child domain, and supports direct and MSI delivery. (§5) |
| D5 | One Hart-owned function computes the top interrupt for each privilege level. Trap acceptance, `*topi`, WFI wake, and fast-batch admission **all use it**. (§6) |
| D6 | Optional features are implemented only where the pinned software needs them or the AIA strongly recommends them. Every other optional field is read-only zero. (§7) |
| D7 | AIA state follows ADR-0007: captured, classified exhaustively, and stored in separate sections that exist only when AIA is on. (§8) |
| D8 | Unsupported compositions **fail closed** at construction. (§9) |

## 3. Selecting AIA (D1)

`MachineConfig` gains one interrupt-architecture selection. The CLI exposes it as `--aia`:

| `--aia` | External interrupt controller | `Smaia`/`Ssaia` CSRs | IMSIC |
| --- | --- | --- | --- |
| `none` (default) | PLIC 1.0.0, unchanged | Absent | Absent |
| `aplic` | APLIC, direct delivery | Present | Absent |
| `aplic-imsic` | APLIC, MSI delivery | Present | Present |

`--aia-guests <N>` sets `GEILEN`, the number of guest interrupt files per Hart (`0..=7`, default `0`). It requires `aplic-imsic` and the `H` extension.

- AIA is a Machine-level choice, not part of an ISA profile. `--isa rva23s64` does not enable it. `Smaia` and `Ssaia` are always enabled together, because every profile with an MMU here has both M and S modes.
- Under ADR-0005 AIA is a tier-3 core pipeline subsystem. It is not an `IsaExtension` module.
- The Hart capabilities and the Platform controller derive from the same selection, so a Machine with an IMSIC doorbell and no IMSIC CSRs cannot be constructed.
- CLINT is unchanged in every mode. `mtime` and `mtimecmp` are still needed, and the AIA permits MSIP alongside an IMSIC.

## 4. IMSIC (D2, D3)

### 4.1 Ownership

An interrupt file (`eidelivery`, `eithreshold`, `eip`, `eie`) is **Hart architectural state**. Each Hart has one M-level file, one S-level file, and `GEILEN` guest files. The reasons are:

- Software reads and claims through CSRs. `csrrw rd, stopei, x0` must read and clear one pending bit within one instruction.
- `mip.MEIP`, `mip.SEIP`, `hgeip`, and every `*topi` value depend on the files. Hart ownership lets the Hart compute them without calling the Platform, so `RiscvCore` stays bus-free ([ADR-0006](0006-multi-hart-smp-and-pluggable-soc-bus.md) §2.1).
- The alternative, a CSR-to-Platform port, would add a second synchronous path out of the Hart that ADR-0002 does not describe.

This amends ADR-0004 §6.1. That section keeps controller priority and claim/complete in the Platform. It still holds for the PLIC and the APLIC. For an IMSIC, minor-identity priority and claim belong to the Hart, because the AIA defines the IMSIC as part of the Hart's CSR interface.

The Platform owns the **doorbell apertures**: address decode, access checks, and conversion of a valid write into a deposit. It holds no `eip` or `eie` copy.

### 4.2 MSI path

A **deposit** is the triple (Hart, file, identity).

1. A 32-bit aligned write reaches a doorbell page. The writer is a Hart store, an APLIC forward, or a debugger SBA write.
2. The Platform checks the access and the identity, then records the deposit in a per-file pending-deposit bitset. The set is bounded by the number of identities, so it cannot overflow.
3. The Machine performs a **deposit transfer**: it ORs every deposit into the target Hart's `eip` and clears the bitsets. One Machine function does this, and nothing else moves deposits.

The transfer runs immediately after every Platform call that can create a deposit, before any Hart samples interrupts and before control returns to the caller:

| Path | Transfer point |
| --- | --- |
| Single step, SMP slice turn | After the turn's Platform effects commit, before the turn result is returned |
| Fast batch | None needed inside a batch. The MMIO instruction that ends it runs as a single step |
| Host UART, `set_external_irq`, and `fromhost` admission | Directly after the Platform call, **before** any fallible step such as writing the replay record |
| Replay admission | After all inputs due at that tick are admitted, before due device events |
| `on_time` device events, including those reached by a WFI idle jump | After the event pass, before the wake check |
| Debugger SBA write | After the access completes, before the DMI transaction returns |
| Program-buffer instruction | After each instruction, so a following `*topei` read in the same buffer sees it |
| Warm reset and `ndmreset` | None. Outstanding deposits are **discarded**, then files are reset |

A transfer cannot fail and does not advance time.

Required properties:

- **Visibility.** A deposit is visible to its target at the target's next sampling boundary, including when the writer and the target are the same Hart. No instruction runs between the write and the deposit becoming visible. The AIA permits a delay here; this ADR chooses none, so that behavior is deterministic.
- **Delivery to every Hart.** Files belonging to a `Parked`, waiting, or debug-halted Hart accept deposits. A deposit alone does not change a Hart's lifecycle.
- **Merging is architectural.** Two MSIs with one identity before a claim are one pending bit under the AIA. ADR-0004 §6.1's rule against collapsing edge tokens does not apply to MSI deposits.

### 4.3 Doorbell rules

- Page layout: `seteipnum_le` at offset `0x000`. `seteipnum_be` at `0x004` ignores writes, because the platform is little-endian only.
- Aligned 32-bit reads return `0`. Aligned 32-bit writes to reserved offsets, or of an unimplemented identity, are ignored.
- Any other width, misaligned access, fetch, or atomic is rejected as a target fault with no side effect ([ADR-0002](0002-physical-access-transaction-and-fault.md) §5).
- Each M-level and S-level file implements identities `1..=255`. Guest files implement the same number. Linux requires a count of the form `64k - 1`.

### 4.4 Address map

| Aperture | Base | Per-Hart stride |
| --- | --- | --- |
| M-level files | `0x2400_0000` | 4 KiB |
| S-level and guest files | `0x2800_0000` | 32 KiB: the S page, then 7 guest pages |

The S stride is fixed for every `GEILEN`, so one device tree (`riscv,guest-index-bits = <3>`) fits every `--aia-guests` value. That property describes the address stride, not the number of implemented files. `GEILEN`, which software discovers through writable `hgeie` bits, is the number of usable files. KVM takes the smaller of the two. Pages for unimplemented guest files are read-only zero and ignore writes, as the AIA recommends.

M-level pages lie in one naturally aligned region, so OpenSBI can protect them with one PMP entry.

## 5. APLIC (D4)

### 5.1 Structure

- The root domain is M-level at `0x0C00_0000`. Its only child is S-level at `0x0D00_0000`. Each control region is 32 KiB. Hart index equals `mhartid` in both domains.
- Sources are `1..=31` with the same numbers as the PLIC: VirtIO-blk is `8`, UART is `10`. `IrqBinding`, `set_external_irq`, the C ABI entry point, and the source-gateway aperture keep their meaning, with the number naming an input wire.
- `IPRIOLEN` is `8`. `domaincfg.BE` is read-only zero.
- `--aia aplic` makes `domaincfg.DM` read-only `0`. `--aia aplic-imsic` makes it read-only `1`, and the IDC structures are then absent (read-only zero). This removes a runtime delivery-mode change, which the AIA leaves partly UNSPECIFIED.

PLIC and APLIC are alternatives behind one Platform-internal interface: "source `n` now has level `x`" in, presented lines or deposits out. The PLIC implementation does not change.

### 5.2 Delegation, targets, and source semantics

**Delegation.** The hardware fixes no source-to-domain assignment. Firmware chooses it at run time through the root domain's `sourcecfg`:

- Reset sets every `sourcecfg`, `target`, enable, and pending bit in both domains to zero. No source is then active or delegated.
- In the root domain, `sourcecfg[i]` accepts `D = 1` with Child Index `0` for every implemented source. A write with `D = 1` and any other Child Index stores Child Index `0`, the only child. In the S-level domain, which is a leaf, a write with `D = 1` stores zero, as the AIA requires.
- While source `i` is delegated, its root pending, enable, and `target` fields are read-only zero. While it is not delegated, all its S-level fields are read-only zero. Every change of delegation clears the state of the domain that loses the source, and the new owner starts with `sourcecfg[i] = 0`.
- Activating a source sets its `target` to the smallest legal value: zero in MSI mode, and `IPRIO = 1` for Hart index `0` in direct mode.

**Targets.** `target` stores the full 14-bit Hart Index. In MSI mode it also stores an 11-bit EIID and, in the S-level domain only, a 6-bit Guest Index. In direct mode a Hart Index with no Hart signals nobody. In direct mode each domain has one IDC structure per configured Hart; other IDC slots are read-only zero.

**Device-tree contract.** The AIA device trees declare both domains with `riscv,num-sources = <31>`. The root node lists the S-level node in `riscv,children` and delegates sources `1..=31` to it in `riscv,delegation`. In MSI mode the domains name the M-level and S-level `riscv,imsics` nodes as `msi-parent`; in direct mode they use `interrupts-extended`. IMSIC nodes declare `riscv,num-ids = <255>`. Every CPU node adds `smaia` and `ssaia`. OpenSBI programs `sourcecfg` from these properties, so a simulator default would be both unnecessary and misleading.

**Source semantics.**

- All source modes are supported: Inactive, Detached, Edge1, Edge0, Level1, Level0.
- The previous rectified input value is stored per source. Edges, and the low-to-high rule for level sources in MSI mode, are detected from it. It is captured state (§8).
- Wires are sampled once after each committed Platform transaction or admitted input, at the points where the PLIC gateway is reconciled today. A pulse that begins and ends inside one transaction is not seen.
- Pending-bit rules follow AIA "Precise effects on interrupt-pending bits" exactly, separately for direct and MSI delivery. In particular, a level source that stays asserted after an MSI is **not** forwarded again until software writes `setipnum`. Linux depends on this.
- A `sourcecfg` write that activates a source whose rectified input is high sets its pending bit. The AIA allows either choice; this one cannot lose an interrupt that was already asserted at boot.

### 5.3 MSI forwarding

- In `aplic-imsic` mode `mmsiaddrcfg`, `mmsiaddrcfgh`, `smsiaddrcfg`, and `smsiaddrcfgh` exist in the root domain only, because OpenSBI programs them. Every field the AIA defines is writable at its full width: the 44-bit Base PPNs, `HHXS` (5 bits), both `LHXS` (3 bits), `HHXW` (3 bits), and `LHXW` (4 bits). Reserved bits read as zero. Reset clears all four registers, including `L`. Once `L` is set, all four ignore writes until reset, and their values stay readable. In `aplic` mode they are read-only zero.
- With `HI` the Hart Index from `target` or `genmsi`, the address is exactly the AIA formula:

  ```text
  g = (HI >> LHXW) & (2^HHXW - 1)
  h = HI & (2^LHXW - 1)
  M-level: (mmsi Base PPN | g << (HHXS + 12) | h << mmsi LHXS) << 12
  S-level: (smsi Base PPN | g << (HHXS + 12) | h << smsi LHXS | Guest Index) << 12
  ```

  `HHXW`, `LHXW`, and `HHXS` come from `mmsiaddrcfgh` for both levels. Bits of the result above the 56-bit physical address are discarded.
- For the §4.4 map, the values are `LHXS = 0` at M level and `3` at S level, `HHXW = 0`, and `LHXW` large enough for the Hart count. The device tree gives firmware the inputs to derive them.
- The result is decoded **only against the IMSIC doorbell apertures**. If it does not reach an implemented file, or the EIID is not an implemented identity, the MSI is dropped and reported through the existing `--warn-mmio` diagnostics. The source's pending bit is cleared exactly as for a delivered MSI. An APLIC can never write RAM or another device, so a misprogrammed base cannot bypass PMP to reach memory.
- This is a Platform-internal route, not a `DmaPort` transfer. The ADR-0006 §6.1 ban on peer-to-peer MMIO through `DmaPort` is unchanged.
- Forwarding is synchronous. When several sources become eligible together, they are forwarded in ascending source order. `genmsi.Busy` therefore always reads `0`.

## 6. Hart interrupt semantics (D5)

### 6.1 One source of truth

Today, trap acceptance walks a fixed priority list, while WFI and several Machine paths test `(mip & mie) != 0` separately. With AIA those tests are wrong. `mvien`, `hvien`, and `hvictl` create interrupts that never appear in `mip`, and `hvictl.VTI = 1` hides pending bits that do appear there.

The Hart therefore defines three pure functions. Each returns the major identity and priority of the highest-priority candidate at one level, or none. They ignore the current privilege mode and all global enables. Delegation is already part of the candidate sets, so an interrupt is never a candidate at a level it is not routed to:

| Function | Candidates |
| --- | --- |
| `top(M)` | Bits set in `mip & mie & ~mideleg` |
| `top(S)` | Bits set in `sip & sie`, or in `hip & hie`, and clear in `hideleg`. `sip` and `sie` include the `mvien`/`mvip` rules, so a bit with `mideleg = 0` and `mvien = 1` is a candidate here through `mvip` |
| `top(VS)` | The AIA `vstopi` candidate list, built from `vsip`, `vsie`, `vstopei`, and `hvictl`. Identities use VS numbering (`1`, `5`, `9`, `13`) |

**Trap acceptance** tests the levels in the order M, HS, VS and takes the first one that is both open and non-empty:

| Target level | Open when |
| --- | --- |
| M | The current mode is less privileged than M, or it is M and `mstatus.MIE = 1` |
| HS (or S without `H`) | `V = 1`; or the mode is U; or the mode is HS and `mstatus.SIE = 1`. Never in M |
| VS | `V = 1` and either the mode is VU, or it is VS and `vsstatus.SIE = 1`. Never when `V = 0` |

This is the routing rule ADR-0004's Milestone 6 amendment already states. Only the candidate sets change.

All of the following must use the three functions:

- `mtopi`, `stopi`, and `vstopi` reads;
- trap acceptance, as above;
- WFI wake: any of the three is not empty. This replaces the `mip & mie` rule in ADR-0004's Milestone 6 amendment, and equals it when AIA is off;
- fast-batch admission and the Machine wait checks.

These are all the current sites:

| Site | Current test |
| --- | --- |
| `RiscvCore` turn entry while waiting, and WFI execution ([`src/core/exec.rs`](../../../src/core/exec.rs)) | `mip & mie` |
| `accepted_interrupt` ([`src/core/exec.rs`](../../../src/core/exec.rs)) and its three fast-path callers ([`src/core/fast.rs`](../../../src/core/fast.rs)) | Fixed priority list |
| `wfi_wake_pending` and the post-jump check in `settle_wait` ([`src/machine/turn.rs`](../../../src/machine/turn.rs)); the native executor calls the first | `mip & mie` |
| `hart_wfi_can_wake` ([`src/machine/smp.rs`](../../../src/machine/smp.rs)), called by the SMP scheduler and [`src/machine/mod.rs`](../../../src/machine/mod.rs) | `mip & mie` |

After the refactor, no interrupt decision outside the three functions may combine `mip` with `mie`. CSR views and the timer-lookahead tests of individual `mie` bits are not interrupt decisions.

With AIA off, the three functions must return exactly what the current code computes, with `H` and `Sscofpmf` each on and off. The existing tests must pass unmodified.

### 6.2 Changes to interrupt state

- **`mip.MEIP` and `mip.SEIP`** come from the Hart's own files when an IMSIC is present, and from the APLIC lines in direct mode. The software-writable `SEIP` bit keeps its current behavior while `mvien[9] = 0`.
- **Guest external interrupts.** These follow the `H` chapter of the Privileged specification, which defines `SGEIP` and `SGEIE` as bit 12 of `mip`/`hip` and `mie`/`hie`:

  | State | `GEILEN > 0` | `GEILEN = 0` (as today) |
  | --- | --- | --- |
  | `hgeip` | Bit `i` is guest file `i`'s interrupt signal, for `1..=GEILEN`. Read-only | Zero |
  | `hgeie` | Bits `GEILEN:1` writable | Zero |
  | `hstatus.VGEIN` | Holds `0..=GEILEN`. A larger value written is stored as `0` | Zero |
  | `mip.SGEIP`, `hip.SGEIP` | One when `hgeip & hgeie` is not zero. Read-only | Zero |
  | `mie.SGEIE`, `hie.SGEIE` | One writable bit, aliased | Zero |
  | `mideleg[12]` | Read-only one | Zero |
  | `hideleg[12]` | Zero, so SGEI is only ever a `top(S)` candidate | Zero |

- **`VSEIP`** becomes `hvip.VSEIP OR hgeip[VGEIN]`, where the second term is zero when `VGEIN = 0`. It does not depend on `hgeie`. ADR-0004's Milestone 6 amendment derives it from `hvip` alone, which remains true for `GEILEN = 0`.
- **`mvien`/`mvip` transitions:**

  | Bit | `mvien` bit = 0 | `mvien` bit = 1 | On a change of the `mvien` bit |
  | --- | --- | --- | --- |
  | 1 (SSI) | `mvip[1]` aliases `mip.SSIP` | `mvip[1]` is separate storage | The separate storage and the separate `sie` bit keep their last stored values |
  | 9 (SEI) | `mvip[9]` is the software-writable `SEIP` bit and is ORed into `mip.SEIP` | `mvip[9]` is the same storage, no longer part of `mip.SEIP`, which becomes read-only and shows only the controller signal | `mvip[9]` does not change |
  | 13 (LCOFI) | `mvip[13]` is stored but not visible in `sip` | Visible in `sip` when `mideleg[13] = 0` | `mvip[13]` does not change |

  `mvip[5]` aliases `mip.STIP` while that bit is writable, and is read-only zero while `menvcfg.STCE = 1`. `hvien[13]` and `hvip[13]` behave like the bit-13 row, one level down.
- **Default priority** inserts `SGEI (12)` between `STI (5)` and `VSEI (10)`.
- **`hvictl`** affects only `vstopi`, VS trap selection, and the instructions the AIA says must trap when `VTI = 1`.
- **Timer lookahead.** WFI idle jumps and batch caps may stop at a timer compare that turns out not to wake the Hart, for example `vstimecmp` while `VTI = 1`. They must not loop there.
- **`stateen`.** `mstateen0` and `hstateen0` gain bits 58 (IMSIC), 59 (AIA), and 60 (CSRIND) when both `Smstateen` and AIA are enabled. Bit 58 exists only with an IMSIC.
- **Exception precedence** for an AIA CSR access, first match wins: (1) the CSR does not exist or the privilege is too low, by the existing rules; (2) an `mstateen0` bit denies it: illegal instruction; (3) an `hstateen0` bit denies it at `V = 1`: virtual instruction; (4) `mvien[9] = 1` denies S-mode access to the S-level file: illegal instruction; (5) an absent or invalid file, or an inaccessible select value, per the §7 table; (6) `hvictl.VTI = 1` denies it: virtual instruction. For `stimecmp` from VS-mode, the existing counter-enable and `STCE` checks come before (6). A faulting access has no side effect, including on a claim.
  **CSRIND exception to steps (2) and (3):** when `mstateen0.CSRIND = 1`, `hstateen0.CSRIND = 0` makes every VS/VU access to `siselect`/`sireg` a virtual instruction exception regardless of `vsiselect` or any other `mstateen0` bit, VU access to `sireg` and direct VS/VU access to `vsireg` are always virtual instruction exceptions regardless of the AIA and IMSIC bits, and VS access to `sireg` with `vsiselect` in `0x30..=0x3F` is inaccessible and does not depend on `mstateen0.AIA`.

### 6.3 Fast path

The Milestone 6 argument for `V = 1` batches relies on masking and pending inputs not changing within a batch, except for timers that the batch length is capped against. AIA preserves this. The new CSRs are changed only by CSR instructions, which are excluded from fast blocks, and deposits cannot arise inside a batch (§4.2). Batches may therefore run with AIA on, with the same parity obligation against single-step execution.

## 7. Optional features (D6)

| Feature | Decision | Reason |
| --- | --- | --- |
| Major-interrupt priority arrays (`iprio`, `hviprio1`, `hviprio2`) | Read-only zero | Legal, and the AIA notes Linux does not use them. `mtopi` and `stopi` then report `IPRIO = 1`. KVM saves and restores the `hviprio` CSRs, which works with zeros |
| `mvien`/`mvip` bits 1 and 9 | Writable | Strongly recommended by the AIA |
| `mvien`/`mvip` bit 13 and `hvien`/`hvip` bit 13 | Writable when `Sscofpmf` is on | KVM 6.12 sets `hvien[13]` to give guests counter-overflow interrupts |
| `hideleg[13]` | Stays read-only zero | Legal, and it keeps the current contract |
| `hvictl` | Full, with a 6-bit `IID` | KVM 6.12 writes it for every guest entry (`IID = 9`) |
| `eidelivery = 0x40000000` | Not supported | Only needed for software unaware of IMSICs; `--aia aplic` covers that case |
| Local interrupts 16–23 and 32–47, including RAS (35, 43) | Not implemented | Nothing in the model raises them |
| `Smcsrind`/`Sscsrind` | Not implemented | Independent extension |
| `*iselect` range | `0..=0x1FF`; other bits read as zero | Required for `vsiselect`, recommended for `siselect` |

**UNSPECIFIED values.** AIA state that is UNSPECIFIED after reset resets to zero. Fields that become UNSPECIFIED after a configuration change keep the value last stored in them.

**`*ireg` access by `*iselect` value**, after the `stateen`, `mvien[9]`, and VU-mode checks in the AIA have passed:

| `*iselect` | `mireg`, `sireg` | `vsireg` from M or HS; `sireg` from VS |
| --- | --- | --- |
| `0x30..=0x3F`, even | Reads zero, ignores writes (`iprio`, above) | Inaccessible |
| `0x30..=0x3F`, odd | Illegal instruction | Inaccessible |
| `0x70`, `0x72`, even `0x80..=0xFF` | The interrupt-file register | The guest-file register, if `VGEIN` selects an implemented file; otherwise inaccessible |
| `0x71`, `0x73..=0x7F` | Reads zero, ignores writes | The same, if `VGEIN` selects an implemented file; otherwise inaccessible |
| Odd `0x81..=0xFF` | Illegal instruction | Inaccessible |
| `0x70..=0xFF` without an IMSIC | Illegal instruction | Inaccessible |
| Any other value | Illegal instruction | Inaccessible |

"Inaccessible" means an illegal-instruction exception from M or HS, and a virtual-instruction exception from VS. The last row is outside every AIA range and the AIA does not define it. This ADR chooses a trap so that a hypervisor can emulate registers added later.

**Reset.** A Hart reset clears its files. A warm reset of the Platform also clears the APLIC and any deposits. `ndmreset` does both.

## 8. Checkpoint, replay, and observability (D7)

- **Classification.** The new CSRs, every interrupt file, and all APLIC state, including the previous rectified inputs, are captured. The deposit bitsets are transient. They must be empty at an eligible boundary, and the checkpoint asserts this next to the ADR-0007 §4 conditions. The exhaustive destructuring rule of ADR-0007 §3.1 applies to every new struct.
- **Format.** AIA state goes in new sections: one per Hart, plus one for the APLIC, which takes the place of the PLIC section. The configuration record gains one optional AIA entry, last in field order. It is **omitted** from the JSON when AIA is off, not written as `null`, and a missing entry reads as AIA off. Existing fields keep their names and order. The container version and the schema versions of existing sections do not change. A checkpoint taken without AIA is therefore byte-identical to a Milestone 9 checkpoint, and existing files still restore. An older build rejects an AIA checkpoint through its existing unknown-field check.
- **Replay.** The replay header gains the same omitted-when-off entry. No new host input kind is needed.
- **Trace.** With `--trace-mmio`, each APLIC-forwarded MSI emits one record with no initiating Hart. The real-OS checks in §10 use these records and the doorbell-write records to prove which file received an interrupt.
- **Debugger.** Reading a `*topei` CSR through an abstract command does not claim. Writing it does, as for any CSR write.

## 9. Fail-closed rules (D8)

Construction returns an error, before allocating guest RAM, when AIA is selected together with:

- `Transport::Tlm`, or `PlatformKind::Flat`;
- any board other than the built-in `ruscv-virt`, including `ruscv-ref-soc` and custom descriptors;
- `GEILEN > 0` without `aplic-imsic` or without the `H` extension, or `GEILEN > 7`.

A restore whose recorded AIA selection conflicts with a caller-supplied value fails, as ADR-0007 §6.1 requires.

## 10. Verification when implemented

**What can be claimed.** With no ACT4 or Sail coverage, Milestone 10 must not claim AIA conformance at the ACT4 level. Its evidence is component tests, bare-metal ELFs, and unmodified third-party software. If a later ACT4 or Sail pin adds AIA coverage, it should be run then.

To reduce the risk of tests repeating the implementer's misreading, each directed test cites the AIA section it checks. The reviewer checks expected values against the specification text, not against the code.

| Level | Required proof |
| --- | --- |
| Component | <ul><li>CSR existence, WARL masks, and exception type for every new CSR and `*iselect` range, across M, HS, U, VS, and VU, `VGEIN` valid and invalid, and `stateen` on and off. This includes every row of the §7 `*ireg` table, with read-zero and ignored-write checks for `0x71` and `0x73..=0x7F`.</li><li>`top(level)` compared with a separately written brute-force model of the AIA rules, over randomized state.</li><li>With AIA off, `top`-based acceptance and WFI wake equal the previous logic over randomized state.</li><li>The APLIC pending-bit table for every source mode and delivery mode.</li><li>Source delegation and its removal, seen from both domains, and leaf-domain `D = 1` writes.</li><li>MSI address computation with nonzero values in every field, lock behavior, and dropped MSIs.</li><li>A committed checkpoint fixture and replay header produced by the Milestone 9 build (`58c2def`): the AIA-off build must reproduce both byte for byte, and restore the fixture.</li><li>Every §9 rule.</li></ul> |
| Public ELF path | <ul><li>IMSIC claim, threshold, and `eidelivery` at M, S, and VS level.</li><li>Self-IPI and cross-Hart IPI with `N = 4`, including a target in WFI.</li><li>UART and VirtIO interrupts through the APLIC in both delivery modes, including a level source that stays asserted.</li><li>A guest file interrupting a running VS guest directly, and raising SGEI for a guest that is not running.</li><li>`mvien`, `hvien`, and `hvictl` injection.</li><li>Fast-batch and single-step parity for all of the above.</li><li>Checkpoint and restore with pending identities in every file and a level source awaiting `setipnum`, per ADR-0007 §8.</li></ul> |
| Real OS | <ul><li>4-Hart Linux 6.12 in `aplic` and `aplic-imsic` modes: IRQ chips named in `/proc/interrupts`, disk and console working, IRQ affinity migration.</li><li>In `aplic-imsic` mode, IPIs arrive through the IMSIC, and there are no CLINT `msip` writes from S-mode IPI requests after boot.</li><li>A KVM guest under `kvmtool` with `--aia-guests 1` or more. The trace must show writes to a **guest** file page, so a silent fallback to KVM's software emulation fails the check.</li><li>Record/replay, and checkpoint/restore, of the 4-Hart `aplic-imsic` boot.</li></ul> |
| ACT4 | 1,228/1,228 non-regression with AIA off, and again with `--aia aplic-imsic` for the selections whose tests do not require AIA CSRs to be absent. |

**Performance.** With AIA off, the paired benchmark against `4bb1b8f` stays `>= 0.97x` with `0` cycle delta on the three standard workloads (`scripts/bench_m6_baseline.py`). Results with AIA on are recorded but not gated in Milestone 10.

## 11. Phased delivery

| Phase | Scope | Level reached |
| --- | --- | --- |
| **M10-A** | `top(level)` refactor with AIA off (no observable change). Then the `Smaia`/`Ssaia` CSRs, interrupt files, doorbells, deposits, guest external interrupts, `stateen` bits, and their checkpoint sections. | Component and public ELF |
| **M10-B** | APLIC in both modes, board composition, CLI, device trees, replay header, trace records, and 4-Hart Linux in both modes. | Real OS |
| **M10-C** | KVM guest on hardware guest files, real-OS checkpoint and replay, ACT4 non-regression, benchmark, and exit evidence. | Real OS and ACT4 non-regression |

The `top(level)` refactor is a separate first commit in M10-A. It changes the most sensitive existing code, so it must be reviewable and bisectable on its own.

## 12. Non-goals for Milestone 10

- PCIe, RISC-V IOMMU, memory-resident interrupt files (MRIF), and MSI-capable built-in devices.
- AIA on `ruscv-ref-soc`, custom boards, the TLM transport, or `PlatformKind::Flat`.
- Making AIA a default for any board or profile.
- Multi-vCPU KVM guests. The current KVM kernel configuration is uniprocessor. Cross-Hart guest-file IPIs are covered by bare-metal ELFs.
- Configurable major-interrupt priorities, additional local interrupts, `Smcsrind`/`Sscsrind`, and big-endian MSI ports.

## 13. Alternatives considered

1. **IMSIC files owned by the Platform, with a CSR port into the bus.** *Rejected.* It keeps ADR-0004 §6.1 literal, but every `*topei` and `*topi` access and every interrupt sample would leave the Hart. It also creates a non-memory path that ADR-0002 does not govern.
2. **APLIC only, without an IMSIC.** *Rejected as the milestone; kept as a mode.* It is smaller, but it provides none of the guest delivery, S-mode IPI, or MSI-target benefits in §1.
3. **IMSIC only, keeping the PLIC for wired devices.** *Rejected.* A Hart takes S-level external interrupts from its IMSIC, so PLIC interrupts would need `eidelivery = 0x40000000`, which excludes the IMSIC at that level.
4. **Replacing the PLIC by default.** *Rejected.* It would invalidate every existing baseline, device tree, and checkpoint for no benefit to current users.
5. **The smallest legal AIA (all optional state read-only zero).** *Rejected.* KVM 6.12 relies on `hvictl` and `hvien[13]`.
6. **Delivering deposits at the target Hart's next turn instead of at the end of the writer's turn.** *Rejected.* It is equivalent for software, but deposits could then be outstanding at an inter-turn boundary, so checkpoints would have to capture them.
7. **QEMU as a differential oracle.** *Not required.* It would add a new pinned tool, and its optional-feature choices differ from §7. It remains an option if review finds the directed tests insufficient.

## 14. Codebase touchpoint map

- Interrupt acceptance and WFI: [`src/core/exec.rs`](../../../src/core/exec.rs) (`accepted_interrupt`), [`src/machine/turn.rs`](../../../src/machine/turn.rs) (`wfi_wake_pending`, `settle_wait`), [`src/machine/smp.rs`](../../../src/machine/smp.rs) (`hart_wfi_can_wake`)
- CSR storage, views, and `mip` composition: [`src/csr/storage.rs`](../../../src/csr/storage.rs), [`src/csr/view.rs`](../../../src/csr/view.rs), [`src/csr/access.rs`](../../../src/csr/access.rs), [`src/csr/config.rs`](../../../src/csr/config.rs), [`src/csr/addrs.rs`](../../../src/csr/addrs.rs)
- Presented lines and source gateways: [`src/platform/bus.rs`](../../../src/platform/bus.rs) (`interrupt_lines_for_hart`, `reconcile_plic_source`), [`src/platform/bus/config.rs`](../../../src/platform/bus/config.rs), [`src/peripherals/plic.rs`](../../../src/peripherals/plic.rs)
- Configuration and board composition: [`src/machine/config.rs`](../../../src/machine/config.rs), [`src/platform/board.rs`](../../../src/platform/board.rs), [`src/main.rs`](../../../src/main.rs)
- Checkpoint and replay: [`src/machine/checkpoint/mod.rs`](../../../src/machine/checkpoint/mod.rs), [`src/machine/checkpoint/header.rs`](../../../src/machine/checkpoint/header.rs), [`src/csr/snapshot.rs`](../../../src/csr/snapshot.rs), [`src/machine/replay.rs`](../../../src/machine/replay.rs)
- Device trees: [`docs/platforms/ruscv-virt-4cpu.dts`](../../platforms/ruscv-virt-4cpu.dts) and its siblings
