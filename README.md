# ruscv-sim

[![CI](https://github.com/mimiqdev/ruscv-sim/actions/workflows/ci.yml/badge.svg)](https://github.com/mimiqdev/ruscv-sim/actions)
[![Codecov](https://codecov.io/gh/mimiqdev/ruscv-sim/branch/main/graph/badge.svg)](https://codecov.io/gh/mimiqdev/ruscv-sim)

English | [简体中文](README-zh.md)

A Rust RV64 RISC-V instruction-set simulator and virtual prototype platform providing an ELF64 / raw-binary CLI, Rust library API, RISC-V Debug Spec 1.0 server, SystemC/TLM-2.0 co-simulation transport, and append-only C ABI.

## Capabilities

- **ISA profiles**: Default `rv64imafdc` (RV64GC, `IALIGN=16`, `misa = 0x800000000014112D`), plus `rv64ima`, `rv64imac`, `rv64imafd`, opt-in `rva23-scalar` (`Zba`, `Zbb`, `Zbs`, `Zicond`, `Zcb`, `Zfa`, `Zfhmin`, `Zicbom`, `Zicboz`, `Zicbop`/`Zic64b`, `Zimop`, `Zcmop`, `Zawrs`, `Zihintpause`, `Zihintntl`, `Zicclsm`), `rva23u64` (`rva23-scalar` + `RVV 1.0 VLEN=128` + `Zvbb` + `Zvfhmin` + `Supm` pointer masking + `Sv57`), and `rva23s64` (`rva23u64` + `Sv57` + `PMP(16)` + `Svinval` + `Svnapot` + `Smstateen`/`Ssstateen` + `Sscofpmf` + `H` 1.0 + `Sha` + `Svade`; `Svadu` is opt-in).
- **Privileged & virtual memory**: M/S/U modes, writable `medeleg`/`mideleg`, S-mode trap/interrupt delegation, `Zicntr` counter gating, `Sstc` (`menvcfg.STCE`, `stimecmp`), and Sv39 paging with an unobserved software TLB. Other ISA presets retain atomic hardware A/D updates by default.
- **Execution engine**: Cycle-accurate single-step core plus a 4096-slot PA-tagged basic-block fast-path cache for unobserved native RAM execution (RV64I/M/F/D/Zca/Zcd and RVA23 scalar); traps, MMIO, CSRs, debug mode, and commit logging fall back cleanly to exact single-step.
- **Native platform & OS boot**: CLINT (`0x0200_0000`), PLIC 1.0.0 (`0x0C00_0000`, sources `1..=31`) or opt-in APLIC root/S domains (`0x0C00_0000`/`0x0D00_0000`, sources `1..=31`) with direct or IMSIC MSI delivery (`--aia`), NS16550A UART (`0x1000_0000`, PLIC/APLIC 10, `--console`), VirtIO-MMIO v2 `virtio-blk` (`0x1000_1000`, PLIC/APLIC 8, `--disk`/`--disk-ro`), SiFive Test Finisher syscon (`0x0010_0000`), HTIF (`0x4000_8000` + `fromhost`), and raw binary + DTB/kernel/initrd loading with `a0`/`a1` boot handoff.
- **Debug & co-simulation**: RISC-V Debug Spec 1.0 (`--rbb-port` OpenOCD `remote_bitbang`, program buffer, SBA), CLI TLM RAM transport (`--transport tlm`, `--dmi`, `--quantum`), pinned Accellera SystemC 3.0.2 host (`integration/systemc/` with `--nb` AT non-blocking transport and `--device-delay-fs`), and C ABI (`include/ruscv_sim.h`).

Current milestone contract: [`docs/dev-plan.md`](docs/dev-plan.md). Accepted architecture decisions: [`docs/architecture/decisions/`](docs/architecture/decisions/).

## Quick Start

Requires stable Rust (`rustfmt`, `clippy`). Building the bare-metal ELF test suite also requires `riscv64-unknown-elf`.

```bash
git config core.hooksPath .githooks   # enable pre-commit/pre-push checks
cargo build --release
cargo test --all-features
./scripts/check.sh                    # full local gate matching CI
```

Test builds keep file names and line numbers for backtraces. For local variables in a debugger, run `CARGO_PROFILE_TEST_DEBUG=2 cargo test --all-features`.

A pre-built development container (`linux/amd64` and `linux/arm64`) includes Rust, `riscv64-unknown-elf`, OpenOCD 0.12.0, `gdb-multiarch`, Spike, and SystemC 3.0.2 (see [`Dockerfile`](Dockerfile)):

```bash
docker pull ghcr.io/mimiqdev/ruscv-sim-dev:main
docker run --rm -it --init -v "$PWD:/workspace" ghcr.io/mimiqdev/ruscv-sim-dev:main
```

### Running Guests

```bash
# Run a bare-metal ELF64
cargo run --release -- run path/to/program.elf --max-cycles 100000

# Run with RVA23 scalar extensions and Spike-compatible commit log
cargo run --release -- run program.elf --isa rva23-scalar --log-commits commits.log

# Run with the complete RVA23U64 preset (rva23-scalar + RVV 1.0 VLEN=128 + Zvbb + Zvfhmin + Supm + Sv57)
cargo run --release -- run rva23_program.elf --isa rva23u64

# Run with the complete RVA23S64 supervisor/hypervisor preset (rva23u64 + PMP(16) + Svinval + Svnapot + Smstateen/Ssstateen + Sscofpmf + H + Sha)
cargo run --release -- run rva23s64_guest.elf --isa rva23s64

# Run with the ratified RISC-V Vector 1.0 (RVV) extension (default VLEN=128)
cargo run --release -- run rvv_program.elf --rvv
cargo run --release -- run rvv_program.elf --rvv --vlen 256 --zvbb --zvfhmin --transport tlm

# Boot OpenSBI + Linux with interactive console and a VirtIO block disk
cargo run --release -- run fw_jump.bin --raw --ram-size 128M \
  --kernel Image --dtb virt.dtb --disk rootfs.img --console

# Boot 4-hart SMP OpenSBI v1.9 + Linux 6.12 with deterministic input recording
cargo run --release -- run fw_jump.bin --raw --cpus 4 --smp-slice 64 --isa rva23s64 \
  --ram-size 128M --kernel Image --dtb docs/platforms/ruscv-virt-4cpu.dts \
  --disk rootfs.img --console --record-inputs smp_inputs.jsonl

# Boot 4-hart SMP with the AIA device trees (APLIC direct or APLIC MSI + IMSIC)
cargo run --release -- run fw_jump.bin --raw --cpus 4 --isa rva23s64 \
  --aia aplic --ram-size 128M --kernel Image \
  --dtb docs/platforms/ruscv-virt-4cpu-aplic.dts --console
cargo run --release -- run fw_jump.bin --raw --cpus 4 --isa rva23s64 \
  --aia aplic-imsic --ram-size 128M --kernel Image \
  --dtb docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts --console

# Boot OpenSBI fw_dynamic.bin with auto-generated 48-byte fw_dynamic_info (`a2`)
cargo run --release -- run fw_dynamic.bin --raw --cpus 4 --isa rva23s64 \
  --ram-size 128M --kernel Image --fw-dynamic-info --dtb virt.dtb --console

# Start with OpenOCD remote_bitbang halted at reset
cargo run --release -- run program.elf --rbb-port 9824 --halted

# Checkpoint at a committed UART TX marker and stop; then restore in a separate process
cargo run --release -- run program.elf --checkpoint-out guest.ckpt --checkpoint-on-uart 'BOOT-OK'
cargo run --release -- run --restore guest.ckpt --console

# Checkpoint when scheduling virtual time reaches 1,000,000 ticks
cargo run --release -- run program.elf --checkpoint-out guest.ckpt --checkpoint-at-vtime 1000000
```

## CLI Options (`ruscv-sim run`)

| Option | Description |
| --- | --- |
| `--board <BOARD>` | Select built-in board topology: `ruscv-virt` (default) or `ruscv-ref-soc` (pure-Rust Reference SoC with `BootRom`, `CrgSyscon`, `RefDmaAccel`, `BootFlash`, and fixed DRAM at `0x8000_0000`; see [ruscv-ref-soc-registers.md](docs/platforms/ruscv-ref-soc-registers.md)). `ELF_FILE` is optional when `--board ruscv-ref-soc --bootrom <FILE>` is supplied. |
| `--bootrom <FILE>` | Executable read-only `BootRom` image (`<= 64 KiB`, mapped at `0x0001_0000`; required for `--board ruscv-ref-soc`, disallowed on `ruscv-virt`). |
| `--boot-flash <FILE>` | Read-only `BootFlash` payload image (`<= 32 MiB`, mapped at `0x2000_0000`; only valid with `--board ruscv-ref-soc`). |
| `--boot-straps <U64>` | Read-only 64-bit boot-mode straps exposed by `CrgSyscon` (decimal or `0x` hex; only valid with `--board ruscv-ref-soc`). |
| `-m, --max-cycles <N>` | Instruction/cycle budget before timeout |
| `-t, --tohost <ADDR>` | Override HTIF `tohost` exit probe address (e.g. `0x40008000`) |
| `-v, --verbose` | Enable verbose logging |
| `--log-commits <FILE>` | Write Spike-compatible commit log (includes FPR/`fflags`/`frm` on FP profiles) |
| `--isa <PROFILE>` | Select ISA profile: `rv64imafdc` (default), `rv64ima`, `rv64imac`, `rv64imafd`, `rva23-scalar`, `rva23u64`, or `rva23s64` |
| `--max-paging <MODE>` | Override maximum `satp.MODE`: `sv39`, `sv48`, or `sv57` (defaults to `sv57` for `rva23-scalar`, `rva23u64`, and `rva23s64`; `sv39` otherwise) |
| `--pmp-entries <COUNT>` | Number of hardware PMP entries: `0` or `16` (granularity `G = 0`; defaults to `16` for `rva23s64`, `0` otherwise) |
| `--pointer-masking[=<BOOL>]` | Enable/disable Pointer Masking (`Smnpm`/`Ssnpm`/`Supm`: `true`/`false`, `on`/`off`; defaults to `true` for `rva23u64` and `rva23s64`, `false` otherwise) |
| `--svinval[=<BOOL>]` | Enable/disable `Svinval` 1.0 fine-grained TLB invalidation (`sinval.vma`, `sfence.w.inval`, `sfence.inval.ir`; defaults to `true` for `rva23s64`, `false` otherwise) |
| `--svnapot[=<BOOL>]` | Enable/disable `Svnapot` 1.0 64 KiB contiguous NAPOT leaf PTEs (`N = 1`, `ppn[3:0] = 0b1000` at level 0; defaults to `true` for `rva23s64`, `false` otherwise) |
| `--svade[=<BOOL>]` | Enable/disable `Svade` on `rva23s64` (default on). Missing A, or missing D on a store, raises a page fault or G-stage guest-page fault. With both `Svade` and `Svadu` off, hardware updates A/D. |
| `--svadu[=<BOOL>]` | Enable/disable `Svadu` on `rva23s64` (default off). ADUE resets to zero and selects faults; setting `menvcfg.ADUE` enables hardware A/D updates for S-stage and G-stage, and allows `henvcfg.ADUE` to enable them for VS-stage. |
| `--ssstateen[=<BOOL>]` | Enable/disable `Smstateen`/`Ssstateen` 1.0 state enable CSRs (`mstateen0..3`, `sstateen0..3`, `SE0`/`ENVCFG` gating; defaults to `true` for `rva23s64`, `false` otherwise) |
| `--sscofpmf[=<BOOL>]` | Enable/disable `Sscofpmf` 1.0 count overflow & privilege-mode filtering (`scountovf`, `mhpmevent3..31`, `LCOFI` interrupt 13; defaults to `true` for `rva23s64`, `false` otherwise) |
| `--hypervisor[=<BOOL>]` | Enable/disable `H` Hypervisor 1.0 virtualization state, `h*`/`vs*` CSRs, two-stage G-stage translation (`hgatp` `Sv39x4`/`Sv48x4`/`Sv57x4`), `hfence.*`/`hlv.*`/`hlvx.*`/`hsv.*` (`hinval.*` additionally requires `Svinval`; full `Sha` additionally requires `--ssstateen`, which `--isa rva23s64` enables by default), traps & delegation, and `V`-mode `xRET` (defaults to `true` for `rva23s64`, `false` otherwise) |
| `--aia <MODE>` | Advanced Interrupt Architecture selection: `none` (default; PLIC 1.0.0 unchanged), `aplic` (APLIC root M and child S domains with direct delivery and no IMSIC), or `aplic-imsic` (APLIC MSI delivery to per-Hart IMSIC files with `Smaia`/`Ssaia`). AIA requires `--transport native` and the built-in `ruscv-virt` board; unsupported combinations fail closed before RAM allocation. |
| `--aia-guests <COUNT>` | Number of guest interrupt files per Hart (`GEILEN`, `0..=7`, default `0`). A non-zero value requires `--aia aplic-imsic` and the `H` extension (`--hypervisor=true` or `--isa rva23s64`). |
| `--fast-path-stats <FILE>` | Write opt-in fast-path diagnostic counters as JSON to `<FILE>` (default release hot loop runs uninstrumented when omitted; verified `<= 1%` default overhead). Reports completed turns separately from host-side retired instructions (independent of guest `minstret`); non-native transports (`--transport tlm`, with or without `--dmi`) do not admit the native RAM fast batch loop. |
| `--trace-mmio <FILE>` | Write opt-in structured JSONL MMIO access trace records (`Fetch`, `Read`, `Write`, `Atomic`, and rejections with `virtual_time`, `mtime`, `hart_id`, `pc`, `device`, `paddr`, `offset`, `width`, `value`/`old_value`, and `status`) to `<FILE>`. Intercepted strictly off the native RAM fast path (zero overhead when omitted). |
| `--trace-mmio-filter <FILTER>` | Limit `--trace-mmio` records to `all` (default; an empty string `""` also selects `all`), a device name (e.g. `crg-syscon`), or a physical address range (`<start>..<end>`). Requires `--trace-mmio`. |
| `--warn-mmio` | Emit structured stderr warnings (`[WARN][mmio] ...`) for unmapped or faulted MMIO accesses, naming `hart`, `pc`, `priv`, `access`, `paddr`, `width`, `reason`, and nearest mapped region. |
| `--rvv` | Enable the ratified RISC-V Vector 1.0 (`V`) extension (default `VLEN = 128`) |
| `--vlen <BITS>` | Set RVV `VLEN` in bits (power of two in `128..=65536`, default `128`; requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64`) |
| `--zvbb` | Enable the ratified `Zvbb` 1.0 (Vector Basic Bit-Manipulation) sub-extension (requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64`) |
| `--zvfhmin` | Enable the ratified `Zvfhmin` 1.0 (Vector Minimal Half-Precision FP) sub-extension (requires `--rvv`, `--isa rva23u64`, or `--isa rva23s64`) |
| `--signature <FILE>` | Write Sail-compatible memory signature hex dump to `<FILE>` |
| `--signature-granularity <BYTES>` | Signature word granularity in bytes (`1`, `2`, `4`, `8`, or `16`; default `8`; requires `--signature`) |
| `--transport <KIND>` | Guest RAM transport: `native` (default) or `tlm` (in-tree zero-delay blocking TLM target) |
| `--dmi` | Enable TLM Direct Memory Interface (requires `--transport tlm`) |
| `--quantum <TICKS>` | Enable temporal decoupling in Platform ticks (requires `--transport tlm`) |
| `--rbb-port <PORT>` | Serve OpenOCD `remote_bitbang` on TCP `<PORT>` |
| `--halted` | Enter Debug Mode before the first instruction (requires `--rbb-port`) |
| `--raw` / `--load-addr <ADDR>` | Load input as a flat binary at `<ADDR>` (default `0x80000000`) |
| `--ram-size <SIZE>` | Override guest RAM size (e.g. `128M`, `64MiB`, `0x8000000`) |
| `--dtb <FILE>` / `--dtb-addr <ADDR>` | Load device tree blob (default 4 KiB-aligned near top of RAM) and set `a0=0`, `a1=dtb_addr` |
| `--kernel <FILE>` / `--kernel-addr <ADDR>` | Load raw kernel payload (default `ram_base + 0x200000`) |
| `--initrd <FILE>` / `--initrd-addr <ADDR>` | Load initrd/initramfs image (default 4 KiB-aligned below DTB) |
| `--console` | Bridge host `stdin`/`stdout` to UART 16550A (wakes `WFI` on input) |
| `--disk <FILE>` / `--disk-ro` | Attach a raw 512-byte-multiple disk image to VirtIO-MMIO `virtio-blk` (`--disk-ro` sets read-only) |
| `--cpus <COUNT>` | Number of architectural harts (`1..=32`, default `1`; requires `--transport native`) |
| `--smp-slice <TURNS>` | Round-robin SMP slice grant in completed guest turns when `--cpus > 1` (default `64`, must be `>= 1`) |
| `--boot-a2 <ADDR>` | Set initial `a2` (`x12`) boot handoff register (e.g. OpenSBI `fw_dynamic_info` address) |
| `--fw-dynamic-info` | Emit a 48-byte OpenSBI v1.9 `struct fw_dynamic_info` blob in guest RAM (`next_addr = --kernel-addr` or `ram_base + 0x200000`, `next_mode = S`, `boot_hart = 0`) and pass its address in `a2` |
| `--record-inputs <FILE>` | Record boundary-admitted host inputs (`UartRx`, `ExternalIrqLevel`, `FromhostWrite`) and full boot/machine config header digest to `<FILE>` (native-only; excludes `--transport tlm`, `--rbb-port`, `--halted`) |
| `--replay-inputs <FILE>` | Replay recorded inputs from `<FILE>`, validating the full header and failing closed on any mismatch (native-only; excludes `--transport tlm`, `--rbb-port`, `--halted`) |
| `--checkpoint-out <FILE>` | Write a canonical architectural checkpoint ([ADR-0007](docs/architecture/decisions/0007-architectural-checkpoint-and-restore.md)) when exactly one of `--checkpoint-at-vtime` or `--checkpoint-on-uart` fires. By default the run stops after writing and reports `Checkpoint written:` with `virtual_time`, per-hart `completed_turns`, `deferral_steps`, byte size, and trailer SHA-256. Excludes `--record-inputs`, `--replay-inputs`, `--rbb-port`, `--halted`, `--transport tlm`/`--dmi`/`--quantum`, `--restore`, and output paths that alias inputs or other outputs. |
| `--checkpoint-at-vtime <TICKS>` | Fire the checkpoint request at the first inter-turn boundary whose scheduling `virtual_time >= TICKS` (decimal or `0x` hex). Requires `--checkpoint-out`. |
| `--checkpoint-on-uart <PATTERN>` | Fire the checkpoint request when committed guest UART TX bytes contain `PATTERN` (escapes `\n`, `\r`, `\t`, `\\`, `\0`, and `\xNN`). Requires `--checkpoint-out`. |
| `--restore <FILE>` | Restore a run from architectural checkpoint `<FILE>`, replacing the image input and all recorded architectural configuration. Accepts only host-binding/reporting flags: `--console`, `--trace-mmio`, `--trace-mmio-filter`, `--warn-mmio`, `--log-commits`, `--signature`, `--signature-granularity`, `--fast-path-stats`, `--max-cycles`, and `--verbose`. Rejects positional ELF/raw/boot images, disk, board/ISA/hart/RAM/RVV/capability flags, `--aia`/`--aia-guests`, checkpoint flags, `--record-inputs`, `--replay-inputs`, `--rbb-port`, `--halted`, and `--transport tlm`. Prints `Restore start:` and `Restore final:` boundary facts; the restored disk is materialized in memory and does not write back to the original host disk. |

Process exit status is `0` if and only if execution completes with `Status:     SUCCESS`.

## Library, C ABI & SystemC Integration

The Rust [`Machine`](src/machine/mod.rs) API owns one Hart and a Native or Flat Platform with coordinated install, step, quiesce/drain, fresh reset, and teardown:

```rust,ignore
use ruscv_sim::elf::LoadImage;
use ruscv_sim::machine::{Machine, MachineConfig, PlatformKind};
use std::sync::Arc;

let image = Arc::new(LoadImage::parse(&elf_bytes)?);
let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
machine.install(image)?;
machine.resume()?;
let turn = machine.step(false)?;
drop(turn);
machine.request_quiesce()?;
machine.try_drain()?;
machine.teardown()?;
```

Milestone 10 adds AIA selection to the Rust API and CLI: `MachineConfig::with_aia(AiaMode::AplicImsic)` / `--aia aplic-imsic` and `MachineConfig::with_geilen(n)` / `--aia-guests <n>` (0..=7; nonzero requires `aplic-imsic` and the `H` extension). AIA requires the Native transport, Native platform, and built-in `ruscv-virt` board. The APLIC replaces the PLIC on the same source numbers (`1..=31`): UART is source 10, VirtIO-blk is source 8, and the source-gateway aperture and `set_external_irq` keep their meaning. In `aplic-imsic` mode APLIC-forwarded MSIs appear in `--trace-mmio` with no initiating Hart, and dropped MSIs are reported through `--warn-mmio`. The 4-Hart AIA device trees are [`docs/platforms/ruscv-virt-4cpu-aplic.dts`](docs/platforms/ruscv-virt-4cpu-aplic.dts) (APLIC direct delivery) and [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts) (APLIC MSI to IMSIC). [`scripts/verify_linux_smp.sh`](scripts/verify_linux_smp.sh) selects them with `--aia aplic` / `--aia aplic-imsic` and strictly validates the Linux 6.12 IRQ chip names, affinity migration, stress/RVV/hotplug checks, and in MSI mode IMSIC IPI delivery plus the MMIO-trace proof of no post-boot S-mode CLINT `msip` writes (see [`docs/verification/m10b-aia-linux.md`](docs/verification/m10b-aia-linux.md)). With AIA off the existing PLIC, checkpoint, and replay behavior is unchanged; paired throughput against `4bb1b8f` is recorded in [`docs/verification/m10-aia.md`](docs/verification/m10-aia.md).

- **C ABI (`--features capi`)**: Hand-written header in [`include/ruscv_sim.h`](include/ruscv_sim.h), covering blocking TLM RAM/device callbacks, DMI grants and invalidation, temporal decoupling (`quantum_ticks`), suspending non-blocking targets (`suspends_host_time`), device delay annotations, and host IRQ/UART/HTIF injection. Verified by [`scripts/test_capi_smoke.sh`](scripts/test_capi_smoke.sh) and [`tests/capi/smoke.c`](tests/capi/smoke.c).
- **SystemC 3.0.2 host**: Reference C++17 initiator and RAM/UART/HTIF targets in [`integration/systemc/`](integration/systemc/), supporting `--dmi`, `--quantum`, `--nb` (TLM-2.0 AT non-blocking), `--uart-target`, `--htif-target`, and `--device-delay-fs`. Normative boundary contract in [`docs/integration/systemc-tlm.md`](docs/integration/systemc-tlm.md); verified by [`scripts/test_systemc_smoke.sh`](scripts/test_systemc_smoke.sh) (Linux x86-64).
- **OpenOCD / GDB attach**: Verified end-to-end against Spike via [`scripts/debug_attach.sh`](scripts/debug_attach.sh).

## Testing & Compliance

- **Local & CI gate**: [`scripts/check.sh`](scripts/check.sh) runs `cargo fmt --check`, `cargo clippy -- -D warnings`, all unit/integration/policy/doc tests, and `cargo doc`.
- **Reference SoC (`ruscv-ref-soc`) end-to-end bring-up**: [`scripts/verify_ref_soc.sh`](scripts/verify_ref_soc.sh) builds the bare-metal RV64 `BootROM` ([`scripts/ref_soc/bootrom.S`](scripts/ref_soc/bootrom.S)), packs the `BootFlash` image ([`scripts/ref_soc/pack_bootflash.py`](scripts/ref_soc/pack_bootflash.py)), cross-compiles the out-of-tree Linux `6.12.120` driver [`ruscv_ref_dma.ko`](scripts/ref_soc/kmod/ruscv_ref_dma.c) matching Alpine's exact `vermagic`, and verifies `BootROM -> OpenSBI v1.9 fw_dynamic -> 4-hart Alpine linux-lts-6.12.120-r0` SMP ([`docs/platforms/ruscv-ref-soc-4cpu.dts`](docs/platforms/ruscv-ref-soc-4cpu.dts)), `COPY`/`XOR_KEY`/`CRC32_COPY` DMA transfers with PLIC IRQ `16` in `/proc/interrupts`, continuous `POR -> SW_RESET -> WDT_RESET -> poweroff` resets, and byte-identical interactive record/replay. See [`docs/verification/ref-soc-bringup.md`](docs/verification/ref-soc-bringup.md).
- **Real OpenSBI + Linux boot**: [`scripts/verify_linux_boot.sh`](scripts/verify_linux_boot.sh) boots pinned upstream OpenSBI v1.9 + Linux 6.12 LTS (`riscv64`) + BusyBox across RV64GC, `--isa rva23-scalar`, `--isa rva23u64`, `--isa rva23s64`, `--transport tlm --dmi`, interactive TTY stdin, ext4 VirtIO-blk persistence, and RVV 1.0 userspace verification using [`docs/platforms/`](docs/platforms/). See [`docs/verification/linux-boot.md`](docs/verification/linux-boot.md). For 4-hart SMP OpenSBI v1.9 (`fw_jump.bin` and `fw_dynamic.bin`) + Alpine `linux-lts-6.12.120-r0` verification (PLIC affinity migration, parallel RVV/ext4 stress, CPU hotplug, and deterministic input replay), see [`scripts/verify_linux_smp.sh`](scripts/verify_linux_smp.sh) with [`docs/platforms/ruscv-virt-2cpu.dts`](docs/platforms/ruscv-virt-2cpu.dts) and [`docs/platforms/ruscv-virt-4cpu.dts`](docs/platforms/ruscv-virt-4cpu.dts); the same script also verifies the 4-hart AIA modes (`--aia aplic` with `APLIC-DIRECT`, `--aia aplic-imsic` with `APLIC-MSI` and IMSIC IPIs plus MMIO-trace CLINT `msip` proof) using [`docs/platforms/ruscv-virt-4cpu-aplic.dts`](docs/platforms/ruscv-virt-4cpu-aplic.dts) and [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts). For Milestone 5-D (Linux 6.12 KVM host + single-vCPU `kvmtool` guest under `--isa rva23s64`), see [`scripts/verify_kvm_guest.sh`](scripts/verify_kvm_guest.sh) and [`scripts/kvm/build_kvm_artifacts.sh`](scripts/kvm/build_kvm_artifacts.sh). Its opt-in `--aia aplic-imsic --aia-guests N` mode derives a single-Hart AIA host tree from [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts) and strictly requires KVM hardware guest files: the host KVM AIA guest-count line, guest in-kernel IMSIC/APLIC drivers, and MMIO-trace MSI writes to an implemented guest interrupt-file page while the guest runs; `--aia-guests 0` is a real negative run that fails the validator. See [`docs/verification/m10c-aia-kvm-checkpoint.md`](docs/verification/m10c-aia-kvm-checkpoint.md).
- **Real-OS checkpoint/restore (Milestone 9-B)**: [`scripts/verify_checkpoint.sh`](scripts/verify_checkpoint.sh) runs uninterrupted, checkpoints, restores, and compares byte-identical UART continuation, exit code, final turn counts, and virtual time for 4-hart Linux 6.12 on `ruscv-virt` and `ruscv-ref-soc`, plus a KVM guest checkpointed with `V = 1` active. The added AIA cases checkpoint/restore the 4-Hart `aplic-imsic` boot (with device and IPI work after restore) and an AIA KVM guest on hardware guest files while `V = 1`, and verify the restored APLIC/IMSIC/guest-file trace work. See [`docs/verification/m9-checkpoint.md`](docs/verification/m9-checkpoint.md) and [`docs/verification/m10c-aia-kvm-checkpoint.md`](docs/verification/m10c-aia-kvm-checkpoint.md).
- **Bare-metal ELF suite**: [`scripts/run_elf_tests.sh`](scripts/run_elf_tests.sh) builds and runs 107 fresh RISC-V ELF cases (RV64I/M/A/F/D/C, traps, privilege, Sv39) across five passes (`native`, `tlm`, `tlm --dmi`, `tlm --quantum 1`, `tlm --quantum 1024`) with byte-identical commit-log parity checks. See [`tests/bare-metal-riscv-test/README.md`](tests/bare-metal-riscv-test/README.md).
- **ACT4 `0c9b3c9` + Sail `0.17.1` compliance**: Manual workflow [`.github/workflows/act4-compliance.yml`](.github/workflows/act4-compliance.yml) and pure-Python declarative harness [`scripts/act4/`](scripts/act4/) implement fail-closed accounting for **1,228/1,228 tests across all 24 selections** in [`scripts/act4/selections.json`](scripts/act4/selections.json), with zero exclusions: base RV64GC (`rv64i` 51/51, `rv64m` 13/13, `rv64a` 22/22, `rv64zca` 32/32, `rv64fd` 200/200, `rv64zcd` 4/4), RVA23 scalar (`rva23-bitmanip` 40/40, `rva23-cmop-cond` 62/62, `rva23-fp` 40/40, `rva23-sys-misalign` 42/42), privileged (`rv64priv` 44/44, `rva23-priv` 51/51, `sv48` 88/88, `sv57` 128/128, `pmp` 128/128, `svinval` 3/3, `svnapot` 12/12, `svade` 6/6, non-H `svadu` 9/9), and `rva23s64` Hypervisor 1.0 (`h-sv` 196/196, `h-svinval` 6/6, `h-svnapot` 15/15, `h-svpbmt` 18/18, `h-svadu` 18/18 — covering all 78 RV64 `H` tests listed in `docs/dev-plan.md` plus `Sv_HSm`/`Sv_HZicbo`, 92 RV64 `H`-dependent tests across these five suites). Historical ACT4 4.0.0 (`a7c9930`) feasibility evidence remains preserved in [`.github/workflows/a5-feasibility.yml`](.github/workflows/a5-feasibility.yml) and [`scripts/a5/`](scripts/a5/).
- **RVV 1.0 + `Zvbb` + `Zvfhmin` Sail `0.17.1` golden differential verification**: [`scripts/act4/run_rvv_sail_diff.py`](scripts/act4/run_rvv_sail_diff.py) compiles and compares standalone RVV 1.0 + `Zvbb` + `Zvfhmin` bare-metal guests ([`scripts/act4/rvv_diff_tests/`](scripts/act4/rvv_diff_tests/)) byte-for-byte against `sail_riscv_sim` (`0.17.1`) across both `VLEN=128` (`rvv-sail-128`) and `VLEN=256` (`rvv-sail-256`) — **5/5** guests (`30,720` signature bytes per `VLEN`: `rvv_v1_config_csr.S` 1,024 B, `rvv_v2_mem.S` 2,048 B, `rvv_v3_int_fixed_mask_perm.S` 5,120 B, `rvv_v4_fp.S` 6,144 B, `rvv_v5_zvbb_zvfhmin.S` 16,384 B) matched byte-for-byte with 1-bit signature negative controls (local run). Signature extraction (`--signature`, `--signature-granularity`, and `Signature:` summary output) discovers the `.signature` section or falls back to `begin_signature`/`end_signature` symbols.
- **Mutation controls**: 183 regression patches in [`scripts/debug/stage6-mutations/`](scripts/debug/stage6-mutations/) run across sharded CI jobs.

## Repository Layout

```text
ruscv-sim/
├── src/
│   ├── main.rs          # CLI entrypoint (`ruscv-sim run`)
│   ├── machine/         # Machine lifecycle, Platform assembly, HostView, scheduling
│   ├── executor/        # System bus, Native/TLM runners, debug attach, console
│   ├── elf.rs           # ELF64 & raw binary image loader
│   ├── core/            # Hart state, exact step, Sv39/Sv48/Sv57 translation, fast-path cache, RVA23 mem
│   ├── decode/          # 32-bit & RVA23 decoder
│   ├── execute/         # Component instruction dispatcher
│   ├── isa/             # RV64I/M/A/F/D/C and RVA23 scalar instruction implementations
│   ├── csr/             # Privileged CSRs (delegation, counters, Sstc, CBO gating)
│   ├── fpu/             # Bit-exact IEEE-754 single/double math, binary16 conversions, NaN-boxing
│   ├── dm/ & jtag/      # RISC-V Debug Module 1.0, program buffer, SBA, remote_bitbang
│   ├── memory/ & ram.rs # Flat memory and Native/TLM RAM abstraction
│   ├── mmu/             # Page-table PTE (`Sv39`/`Sv48`/`Sv57`), SATP, and virtual-address types
│   ├── physical/        # Unified physical-access & atomic envelope protocol
│   ├── blocking/        # Blocking TLM adapter, DMI, quantum, and device targets
│   ├── capi/            # C ABI facade (`capi` feature)
│   └── peripherals/     # CLINT, PLIC, UART 16550A, SiFive syscon, VirtIO-MMIO blk
├── include/             # Hand-written C header (`ruscv_sim.h`)
├── integration/systemc/ # Pinned SystemC 3.0.2 host and RAM/UART/HTIF targets
├── tests/               # Rust integration tests, C ABI smoke, bare-metal RISC-V guests
├── benches/             # Criterion benchmarks
├── docs/                # Dev plan, ADRs, verification records, SystemC/TLM contract
└── scripts/             # Gate, ELF suite, C ABI/SystemC smoke, ACT4, and mutation scripts
```

## References

- [RISC-V ISA Manuals](https://github.com/riscv/riscv-isa-manual)
- [RISC-V Profiles (RVA23)](https://github.com/riscv/riscv-profiles)
- [Spike RISC-V ISA Simulator](https://github.com/riscv-software-src/riscv-isa-sim)

## License

[MIT License](LICENSE)
