# ruscv-sim

[![CI](https://github.com/mimiqdev/ruscv-sim/actions/workflows/ci.yml/badge.svg)](https://github.com/mimiqdev/ruscv-sim/actions)
[![Codecov](https://codecov.io/gh/mimiqdev/ruscv-sim/branch/main/graph/badge.svg)](https://codecov.io/gh/mimiqdev/ruscv-sim)

[English](README.md) | 简体中文

Rust 实现的 RV64 RISC-V 指令集模拟器与虚拟原型平台，提供公开 ELF64 / 原始二进制 CLI、Rust 库 API、RISC-V Debug Spec 1.0 调试服务、SystemC/TLM-2.0 协同仿真传输以及追加式 C ABI。

## 核心能力

- **ISA Profile**：默认 `rv64imafdc`（RV64GC，`IALIGN=16`，`misa = 0x800000000014112D`）；可选 `rv64ima`、`rv64imac`、`rv64imafd`、opt-in 的 `rva23-scalar`（`Zba`、`Zbb`、`Zbs`、`Zicond`、`Zcb`、`Zfa`、`Zfhmin`、`Zicbom`、`Zicboz`、`Zicbop`/`Zic64b`、`Zimop`、`Zcmop`、`Zawrs`、`Zihintpause`、`Zihintntl`、`Zicclsm`）、`rva23u64`（`rva23-scalar` + `RVV 1.0 VLEN=128` + `Zvbb` + `Zvfhmin` + `Supm` 指针掩码 + `Sv57`）以及 `rva23s64` 预设（`rva23u64` + `Sv57` + `PMP(16)` + `Svinval` + `Svnapot` + `Smstateen`/`Ssstateen` + `Sscofpmf` + `H` 1.0 + `Sha` + `Svade`；`Svadu` 可选，默认关闭）。
- **特权架构与虚拟内存**：M/S/U 三级特权、可写 `medeleg`/`mideleg`、S 模式异常与中断委派、`Zicntr` 计数器门控、`Sstc`（`menvcfg.STCE`、`stimecmp`），以及带未观察软件 TLB 的 Sv39 分页。其他 ISA 预设默认保留硬件 A/D 原子更新。
- **执行引擎**：精确单步核心 + 面向未观察原生 RAM 路径的 4096 槽 PA 标记基本块缓存（覆盖 RV64I/M/F/D/Zca/Zcd 与 RVA23 标量）；异常、MMIO、CSR、调试模式与 commit log 自动回落精确单步。
- **原生平台与 OS 启动**：CLINT（`0x0200_0000`）、PLIC 1.0.0（`0x0C00_0000`，源 `1..=31`）或可选的 APLIC 根/子域（`0x0C00_0000`/`0x0D00_0000`，源 `1..=31`），支持直接投递或 IMSIC MSI 投递（`--aia`）、NS16550A UART（`0x1000_0000`，PLIC/APLIC 10，`--console`）、VirtIO-MMIO v2 `virtio-blk`（`0x1000_1000`，PLIC/APLIC 8，`--disk`/`--disk-ro`）、SiFive Test Finisher syscon（`0x0010_0000`）、HTIF（`0x4000_8000` + `fromhost`），以及原始二进制与 DTB/内核/initrd 装载和 `a0`/`a1` 启动交接。
- **调试与协同仿真**：RISC-V Debug Spec 1.0（`--rbb-port` OpenOCD `remote_bitbang`、program buffer、SBA）、CLI 可选 TLM RAM 传输（`--transport tlm`、`--dmi`、`--quantum`）、独立 Accellera SystemC 3.0.2 宿主（`integration/systemc/`，支持 `--nb` 非阻塞 AT 与 `--device-delay-fs` 设备延迟）以及追加式 C ABI（`include/ruscv_sim.h`）。

当前里程碑合同见 [`docs/dev-plan.md`](docs/dev-plan.md)，已接受的架构决策见 [`docs/architecture/decisions/`](docs/architecture/decisions/)。

## 快速开始

需要 Stable Rust（含 `rustfmt` / `clippy`）。编译裸机 ELF 测试套件还需要 `riscv64-unknown-elf` 工具链。

```bash
git config core.hooksPath .githooks   # 启用提交前/推送前检查钩子
cargo build --release
cargo test --all-features
./scripts/check.sh                    # 与 CI 一致的完整本地检查
```

测试构建会保留回溯所需的文件名和行号。如需在调试器中查看局部变量，请运行 `CARGO_PROFILE_TEST_DEBUG=2 cargo test --all-features`。

仓库提供预构建开发容器镜像（支持 `linux/amd64` 与 `linux/arm64`，内置 Rust、`riscv64-unknown-elf`、OpenOCD 0.12.0、`gdb-multiarch`、Spike 与 SystemC 3.0.2，见 [`Dockerfile`](Dockerfile)）：

```bash
docker pull ghcr.io/mimiqdev/ruscv-sim-dev:main
docker run --rm -it --init -v "$PWD:/workspace" ghcr.io/mimiqdev/ruscv-sim-dev:main
```

### 运行示例

```bash
# 运行裸机 ELF64
cargo run --release -- run path/to/program.elf --max-cycles 100000

# 启用 RVA23 标量扩展并输出 Spike 风格 commit log
cargo run --release -- run program.elf --isa rva23-scalar --log-commits commits.log

# 使用完整的 RVA23U64 预设（rva23-scalar + RVV 1.0 VLEN=128 + Zvbb + Zvfhmin + Supm + Sv57）
cargo run --release -- run rva23_program.elf --isa rva23u64

# 使用完整的 RVA23S64 预设（rva23u64 + PMP(16) + Svinval + Svnapot + Smstateen/Ssstateen + Sscofpmf + H + Sha）
cargo run --release -- run rva23s64_guest.elf --isa rva23s64

# 启动 OpenSBI + Linux，连接交互式串口与 VirtIO 块设备磁盘
cargo run --release -- run fw_jump.bin --raw --ram-size 128M \
  --kernel Image --dtb virt.dtb --disk rootfs.img --console

# 启动 4 核 SMP OpenSBI v1.9 + Linux 6.12 并录制确定性宿主输入
cargo run --release -- run fw_jump.bin --raw --cpus 4 --smp-slice 64 --isa rva23s64 \
  --ram-size 128M --kernel Image --dtb docs/platforms/ruscv-virt-4cpu.dts \
  --disk rootfs.img --console --record-inputs smp_inputs.jsonl

# 使用 AIA 设备树启动 4 核 SMP（APLIC 直接投递或 APLIC MSI + IMSIC）
cargo run --release -- run fw_jump.bin --raw --cpus 4 --isa rva23s64 \
  --aia aplic --ram-size 128M --kernel Image \
  --dtb docs/platforms/ruscv-virt-4cpu-aplic.dts --console
cargo run --release -- run fw_jump.bin --raw --cpus 4 --isa rva23s64 \
  --aia aplic-imsic --ram-size 128M --kernel Image \
  --dtb docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts --console

# 启动 OpenSBI fw_dynamic.bin 并自动生成 48 字节 fw_dynamic_info（通过 `a2` 传入）
cargo run --release -- run fw_dynamic.bin --raw --cpus 4 --isa rva23s64 \
  --ram-size 128M --kernel Image --fw-dynamic-info --dtb virt.dtb --console

# 复位暂停并启动 OpenOCD remote_bitbang 调试端口
cargo run --release -- run program.elf --rbb-port 9824 --halted

# 在已提交 UART TX 标记处生成检查点并停止；随后在独立进程中恢复继续
cargo run --release -- run program.elf --checkpoint-out guest.ckpt --checkpoint-on-uart 'BOOT-OK'
cargo run --release -- run --restore guest.ckpt --console

# 在调度虚拟时间达到 1,000,000 ticks 时生成检查点
cargo run --release -- run program.elf --checkpoint-out guest.ckpt --checkpoint-at-vtime 1000000
```

## CLI 选项（`ruscv-sim run`）

| 选项 | 说明 |
| --- | --- |
| `--board <BOARD>` | 选择内置板级拓扑：`ruscv-virt`（默认）或 `ruscv-ref-soc`（纯 Rust 参考 SoC，包含 `BootRom`、`CrgSyscon`、`RefDmaAccel`、`BootFlash` 以及固定在 `0x8000_0000` 的 DRAM；寄存器映射见 [ruscv-ref-soc-registers.md](docs/platforms/ruscv-ref-soc-registers.md)）。传入 `--board ruscv-ref-soc --bootrom <FILE>` 时 `ELF_FILE` 可省略。 |
| `--bootrom <FILE>` | 可执行只读 `BootRom` 镜像（`<= 64 KiB`，映射于 `0x0001_0000`；`--board ruscv-ref-soc` 必填，`ruscv-virt` 禁用）。 |
| `--boot-flash <FILE>` | 只读 `BootFlash` 载荷镜像（`<= 32 MiB`，映射于 `0x2000_0000`；仅限 `--board ruscv-ref-soc`）。 |
| `--boot-straps <U64>` | `CrgSyscon` 暴露的只读 64 位启动模式 strap 值（十进制或 `0x` 十六进制；仅限 `--board ruscv-ref-soc`）。 |
| `-m, --max-cycles <N>` | 最大执行周期/指令预算 |
| `-t, --tohost <ADDR>` | 覆盖 HTIF `tohost` 退出探测地址（如 `0x40008000`） |
| `-v, --verbose` | 启用详细日志 |
| `--log-commits <FILE>` | 输出 Spike 兼容 commit log（FP profile 下包含 FPR/`fflags`/`frm`） |
| `--isa <PROFILE>` | 选择 ISA profile：`rv64imafdc`（默认）、`rv64ima`、`rv64imac`、`rv64imafd`、`rva23-scalar`、`rva23u64` 或 `rva23s64` |
| `--pointer-masking[=<BOOL>]` | 启用或禁用指针掩码（`Smnpm`/`Ssnpm`/`Supm`：`true`/`false`、`on`/`off`；`rva23u64` 与 `rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--svinval[=<BOOL>]` | 启用或禁用 `Svinval` 1.0 细粒度 TLB 失效指令（`sinval.vma`、`sfence.w.inval`、`sfence.inval.ir`；`rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--svnapot[=<BOOL>]` | 启用或禁用 `Svnapot` 1.0 64 KiB 连续 NAPOT 页表叶子项（`N = 1`、level 0 `ppn[3:0] = 0b1000`；`rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--svade[=<BOOL>]` | 启用或禁用 `rva23s64` 的 `Svade`（默认开启）。A 位为零，或写入时 D 位为零，会触发页故障；G-stage 则触发客户机页故障。两项扩展均关闭时由硬件更新 A/D。 |
| `--svadu[=<BOOL>]` | 启用或禁用 `rva23s64` 的 `Svadu`（默认关闭）。ADUE 复位为零，此时触发页故障；置位 `menvcfg.ADUE` 后，S-stage 和 G-stage 由硬件更新 A/D，且可置位 `henvcfg.ADUE` 为 VS-stage 启用硬件更新。 |
| `--ssstateen[=<BOOL>]` | 启用或禁用 `Smstateen`/`Ssstateen` 1.0 状态使能 CSR（`mstateen0..3`、`sstateen0..3`、`SE0`/`ENVCFG` 访问控制；`rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--sscofpmf[=<BOOL>]` | 启用或禁用 `Sscofpmf` 1.0 计数器溢出与特权级事件过滤（`scountovf`、`mhpmevent3..31`、本地溢出中断 `LCOFI`；`rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--hypervisor[=<BOOL>]` | 启用或禁用 `H` 1.0 虚拟化扩展状态（`V`）、`h*`/`vs*` CSR、两阶段 G-stage 地址翻译（`hgatp` `Sv39x4`/`Sv48x4`/`Sv57x4`）、`hfence.*`/`hlv.*`/`hlvx.*`/`hsv.*`（`hinval.*` 需同时启用 `Svinval`；完整 `Sha` 另需 `--ssstateen`，`--isa rva23s64` 已默认一并开启）、陷入与委托以及 `V` 模式 `xRET`（`rva23s64` 默认为 `true`，其余默认为 `false`） |
| `--aia <MODE>` | 高级中断架构选择：`none`（默认，PLIC 1.0.0 保持不变）、`aplic`（APLIC 根 M 域与子 S 域，直接投递、无 IMSIC）或 `aplic-imsic`（APLIC MSI 投递到每 Hart IMSIC 文件，并启用 `Smaia`/`Ssaia`）。AIA 需要 `--transport native` 与内置 `ruscv-virt` 板；不支持的组合会在分配 RAM 之前 fail closed。 |
| `--aia-guests <COUNT>` | 每 Hart 客户机中断文件数（`GEILEN`，`0..=7`，默认 `0`）。非零值需要 `--aia aplic-imsic` 与 `H` 扩展（`--hypervisor=true` 或 `--isa rva23s64`）。 |
| `--fast-path-stats <FILE>` | 将可选的 fast-path 诊断计数以 JSON 写入 `<FILE>`（省略时默认 release 热路径不带插桩，已验证默认开销 `<= 1%`）。JSON 分别报告已完成 turn 数与宿主机侧 retired 指令数（独立于客户机 `minstret`）；非原生传输（`--transport tlm`，无论是否启用 `--dmi`）不会进入原生 RAM fast batch 路径。 |
| `--trace-mmio <FILE>` | 将可选的结构化 JSONL MMIO 访问跟踪记录（包含 `Fetch`、`Read`、`Write`、`Atomic` 及被拒绝访问的 `virtual_time`、`mtime`、`hart_id`、`pc`、`device`、`paddr`、`offset`、`width`、`value`/`old_value` 和 `status`）写入 `<FILE>`。严格在原生 RAM fast path 之外拦截（省略时零开销）。 |
| `--trace-mmio-filter <FILTER>` | 将 `--trace-mmio` 记录限制为 `all`（默认；空字符串 `""` 同样选择 `all`）、设备名（如 `crg-syscon`）或物理地址区间（`<start>..<end>`）。需搭配 `--trace-mmio`。 |
| `--warn-mmio` | 当发生未映射或异常的 MMIO 访问时，向 stderr 输出结构化警告（`[WARN][mmio] ...`），包含 `hart`、`pc`、`priv`、`access`、`paddr`、`width`、`reason` 与最近的已映射区域。 |
| `--transport <KIND>` | Guest RAM 传输：`native`（默认）或 `tlm`（内置零延迟 blocking TLM target） |
| `--dmi` | 启用 TLM Direct Memory Interface（需搭配 `--transport tlm`） |
| `--quantum <TICKS>` | 启用以 Platform tick 为单位的时间解耦 quantum（需搭配 `--transport tlm`） |
| `--rbb-port <PORT>` | 在 TCP `<PORT>` 提供 OpenOCD `remote_bitbang` 调试服务 |
| `--halted` | 复位后在第一条指令前进入 Debug Mode（需搭配 `--rbb-port`） |
| `--raw` / `--load-addr <ADDR>` | 按平坦原始二进制装载到 `<ADDR>`（默认 `0x80000000`） |
| `--ram-size <SIZE>` | 覆盖 Guest RAM 大小（如 `128M`、`64MiB`、`0x8000000`） |
| `--dtb <FILE>` / `--dtb-addr <ADDR>` | 装载设备树 DTB（默认靠近 RAM 顶端 4 KiB 对齐）并设置 `a0=0`、`a1=dtb_addr` |
| `--kernel <FILE>` / `--kernel-addr <ADDR>` | 装载原始内核镜像（默认 `ram_base + 0x200000`） |
| `--initrd <FILE>` / `--initrd-addr <ADDR>` | 装载 initrd/initramfs 镜像（默认位于 DTB 之下 4 KiB 对齐） |
| `--console` | 将宿主 `stdin`/`stdout` 桥接到 UART 16550A（输入可唤醒 `WFI`） |
| `--disk <FILE>` / `--disk-ro` | 将 512 字节整数倍原始磁盘镜像挂载为 VirtIO-MMIO `virtio-blk`（`--disk-ro` 为只读） |
| `--cpus <COUNT>` | 架构 hart 数量（`1..=32`，默认 `1`；需搭配 `--transport native`） |
| `--smp-slice <TURNS>` | `--cpus > 1` 时的轮转 SMP 时间片长度（单位为已完成 turn，默认 `64`，须 `>= 1`） |
| `--boot-a2 <ADDR>` | 设置初始 `a2`（`x12`）启动交接寄存器（如 OpenSBI `fw_dynamic_info` 地址） |
| `--fw-dynamic-info` | 在 Guest RAM 中生成 48 字节 OpenSBI v1.9 `struct fw_dynamic_info`（`next_addr = --kernel-addr` 或 `ram_base + 0x200000`，`next_mode = S`，`boot_hart = 0`）并通过 `a2` 传入地址 |
| `--record-inputs <FILE>` | 将边界准入的异步宿主输入（`UartRx`、`ExternalIrqLevel`、`FromhostWrite`）与完整启动/机器配置头摘要记录到 `<FILE>`（仅限原生传输；排斥 `--transport tlm`、`--rbb-port`、`--halted`） |
| `--replay-inputs <FILE>` | 从 `<FILE>` 回放已记录输入，严格校验完整配置头并在任意不匹配时 fail closed（仅限原生传输；排斥 `--transport tlm`、`--rbb-port`、`--halted`） |
| `--checkpoint-out <FILE>` | 当 `--checkpoint-at-vtime` 或 `--checkpoint-on-uart` 恰好一个触发时，写出规范架构检查点（[ADR-0007](docs/architecture/decisions/0007-architectural-checkpoint-and-restore.md)）。默认写出后停止运行并输出 `Checkpoint written:` 报告，包含 `virtual_time`、每 hart `completed_turns`、`deferral_steps`、字节大小与 trailer SHA-256。排斥 `--record-inputs`、`--replay-inputs`、`--rbb-port`、`--halted`、`--transport tlm`/`--dmi`/`--quantum`、`--restore`，以及与输入或其他输出别名冲突的路径。 |
| `--checkpoint-at-vtime <TICKS>` | 在第一个调度 `virtual_time >= TICKS`（十进制或 `0x` 十六进制）的 turn 间边界触发检查点请求。需搭配 `--checkpoint-out`。 |
| `--checkpoint-on-uart <PATTERN>` | 当已提交的客户机 UART TX 字节包含 `PATTERN` 时触发检查点请求（支持 `\n`、`\r`、`\t`、`\\`、`\0` 与 `\xNN` 转义）。需搭配 `--checkpoint-out`。 |
| `--restore <FILE>` | 从架构检查点 `<FILE>` 恢复运行，替代镜像输入与全部已记录的架构配置。仅接受宿主绑定/报告类选项：`--console`、`--trace-mmio`、`--trace-mmio-filter`、`--warn-mmio`、`--log-commits`、`--signature`、`--signature-granularity`、`--fast-path-stats`、`--max-cycles`、`--verbose`。排斥位置 ELF/原始/启动镜像、磁盘、板级/ISA/hart/RAM/RVV/能力选项、`--aia`/`--aia-guests`、检查点选项、`--record-inputs`、`--replay-inputs`、`--rbb-port`、`--halted` 与 `--transport tlm`。输出 `Restore start:` 与 `Restore final:` 边界事实；恢复后的磁盘在内存中物化，不会写回原宿主磁盘。 |

进程退出码为 `0` 当且仅当执行结果为 `Status:     SUCCESS`。

## 库接口、C ABI 与 SystemC 集成

Rust [`Machine`](src/machine/mod.rs) 统一管理单个 Hart 与 Native/Flat 平台的装载、步进、静止排空、复位与销毁：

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

Milestone 10 为 Rust API 与 CLI 增加 AIA 选择：`MachineConfig::with_aia(AiaMode::AplicImsic)` / `--aia aplic-imsic` 与 `MachineConfig::with_geilen(n)` / `--aia-guests <n>`（0..=7；非零要求 `aplic-imsic` 与 `H` 扩展）。AIA 要求 Native 传输、Native 平台与内置 `ruscv-virt` 板。APLIC 在相同中断源编号（`1..=31`）上替代 PLIC：UART 为源 10，VirtIO-blk 为源 8，源网关地址窗口与 `set_external_irq` 语义保持不变。`aplic-imsic` 模式下 APLIC 转发的 MSI 在 `--trace-mmio` 中不带发起 Hart，被丢弃的 MSI 通过 `--warn-mmio` 报告。4 核 AIA 设备树为 [`docs/platforms/ruscv-virt-4cpu-aplic.dts`](docs/platforms/ruscv-virt-4cpu-aplic.dts)（APLIC 直接投递）与 [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts)（APLIC MSI 到 IMSIC）。[`scripts/verify_linux_smp.sh`](scripts/verify_linux_smp.sh) 通过 `--aia aplic` / `--aia aplic-imsic` 选择它们，并严格校验 Linux 6.12 的真实 IRQ 芯片名、亲和性迁移、压测/RVV/热插拔检查，以及 MSI 模式下的 IMSIC IPI 投递和 MMIO 跟踪中启动后无 S 模式 CLINT `msip` 写入的证明（详见 [`docs/verification/m10b-aia-linux.md`](docs/verification/m10b-aia-linux.md)）。关闭 AIA 时既有 PLIC、检查点与回放行为保持不变；相对 `4bb1b8f` 的成对吞吐结果记录在 [`docs/verification/m10-aia.md`](docs/verification/m10-aia.md)。

- **C ABI（`--features capi`）**：手写头文件 [`include/ruscv_sim.h`](include/ruscv_sim.h)，涵盖 blocking TLM RAM/设备回调、DMI grant 与失效、时间解耦（`quantum_ticks`）、可挂起非阻塞 target（`suspends_host_time`）、设备延迟标注及宿主 IRQ/UART/HTIF 注入，由 [`scripts/test_capi_smoke.sh`](scripts/test_capi_smoke.sh) 与 [`tests/capi/smoke.c`](tests/capi/smoke.c) 验证。
- **SystemC 3.0.2 宿主**：[`integration/systemc/`](integration/systemc/) 提供参考 C++17 initiator 与 RAM/UART/HTIF target，支持 `--dmi`、`--quantum`、`--nb`（TLM-2.0 AT 非阻塞）、`--uart-target`、`--htif-target` 与 `--device-delay-fs`。规范边界见 [`docs/integration/systemc-tlm.md`](docs/integration/systemc-tlm.md)，由 [`scripts/test_systemc_smoke.sh`](scripts/test_systemc_smoke.sh) 验证（Linux x86-64）。
- **OpenOCD / GDB 调试接入**：通过 [`scripts/debug_attach.sh`](scripts/debug_attach.sh) 与 Spike 端到端对拍验证。

## 测试与合规验证

- **本地与 CI 门禁**：[`scripts/check.sh`](scripts/check.sh) 执行 `cargo fmt --check`、`cargo clippy -- -D warnings`、全部单元/集成/策略/文档测试与 `cargo doc`。
- **Reference SoC（`ruscv-ref-soc`）端到端 Bring-Up**：[`scripts/verify_ref_soc.sh`](scripts/verify_ref_soc.sh) 构建裸机 RV64 `BootROM`（[`scripts/ref_soc/bootrom.S`](scripts/ref_soc/bootrom.S)）、打包 `BootFlash` 镜像（[`scripts/ref_soc/pack_bootflash.py`](scripts/ref_soc/pack_bootflash.py)）、交叉编译与 Alpine `vermagic` 严格一致的 Linux `6.12.120` 树外内核驱动 [`ruscv_ref_dma.ko`](scripts/ref_soc/kmod/ruscv_ref_dma.c)，并基于 [`docs/platforms/ruscv-ref-soc-4cpu.dts`](docs/platforms/ruscv-ref-soc-4cpu.dts) 端到端验证 `BootROM -> OpenSBI v1.9 fw_dynamic -> 4 核 Alpine linux-lts-6.12.120-r0` SMP、`COPY`/`XOR_KEY`/`CRC32_COPY` DMA 传输与 `/proc/interrupts` 中 PLIC IRQ `16` 计数、连续 `POR -> SW_RESET -> WDT_RESET -> poweroff` 复位生命周期以及逐字节一致的交互式 record/replay。详见 [`docs/verification/ref-soc-bringup.md`](docs/verification/ref-soc-bringup.md)。
- **真实 OpenSBI + Linux 端到端启动**：[`scripts/verify_linux_boot.sh`](scripts/verify_linux_boot.sh) 基于 [`docs/platforms/`](docs/platforms/) 设备树与 SHA-256 固定的上游 OpenSBI v1.9 + Linux 6.12 LTS（`riscv64`）+ BusyBox，验证 RV64GC、`--isa rva23-scalar`、`--isa rva23u64`、`--isa rva23s64`、`--transport tlm --dmi`、交互式串口 stdin、ext4 VirtIO-blk 冷重启持久化与 RVV 1.0 用户态上下文切换/信号恢复，详见 [`docs/verification/linux-boot.md`](docs/verification/linux-boot.md)。4 核 SMP OpenSBI v1.9（`fw_jump.bin` 与 `fw_dynamic.bin`）+ Alpine `linux-lts-6.12.120-r0` 验证（PLIC 中断亲和性迁移、并行 RVV/ext4 压测、CPU 热插拔与确定性输入回放）见 [`scripts/verify_linux_smp.sh`](scripts/verify_linux_smp.sh) 及设备树 [`docs/platforms/ruscv-virt-2cpu.dts`](docs/platforms/ruscv-virt-2cpu.dts) / [`docs/platforms/ruscv-virt-4cpu.dts`](docs/platforms/ruscv-virt-4cpu.dts)；同一脚本还通过 `--aia aplic`（`APLIC-DIRECT`）与 `--aia aplic-imsic`（`APLIC-MSI`、IMSIC IPI 及 MMIO 跟踪的 CLINT `msip` 证明）验证 4 核 AIA 模式，使用 [`docs/platforms/ruscv-virt-4cpu-aplic.dts`](docs/platforms/ruscv-virt-4cpu-aplic.dts) 与 [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts)。Milestone 5-D（`--isa rva23s64` 下 Linux 6.12 KVM 宿主机与单 vCPU `kvmtool` 客户机验证）见 [`scripts/verify_kvm_guest.sh`](scripts/verify_kvm_guest.sh) 与 [`scripts/kvm/build_kvm_artifacts.sh`](scripts/kvm/build_kvm_artifacts.sh)。其可选 `--aia aplic-imsic --aia-guests N` 模式从 [`docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts`](docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts) 派生单 Hart AIA 宿主机设备树，并严格校验 KVM 硬件 guest 文件：宿主机 KVM AIA guest 数量日志、客户机内核 IMSIC/APLIC 驱动，以及客户机运行期间写入已实现 guest 中断文件页的 MMIO 跟踪 MSI；`--aia-guests 0` 是会被同一校验器拒绝的真实负向运行。详见 [`docs/verification/m10c-aia-kvm-checkpoint.md`](docs/verification/m10c-aia-kvm-checkpoint.md)。
- **真实 OS 检查点/恢复（Milestone 9-B）**：[`scripts/verify_checkpoint.sh`](scripts/verify_checkpoint.sh) 对 `ruscv-virt` 与 `ruscv-ref-soc` 上的 4 核 Linux 6.12 以及 `V = 1` 激活状态下的 KVM 客户机执行不间断运行、检查点、恢复，并比对逐字节一致的 UART 续写、退出码、最终 turn 数与虚拟时间。新增 AIA 用例还检查 4 核 `aplic-imsic` 启动（恢复后执行设备与 IPI 工作）以及运行在硬件 guest 文件上且 `V = 1` 的 AIA KVM 客户机的检查点/恢复，并验证恢复后的 APLIC/IMSIC/guest 文件跟踪活动。详见 [`docs/verification/m9-checkpoint.md`](docs/verification/m9-checkpoint.md) 与 [`docs/verification/m10c-aia-kvm-checkpoint.md`](docs/verification/m10c-aia-kvm-checkpoint.md)。
- **裸机 ELF 套件**：[`scripts/run_elf_tests.sh`](scripts/run_elf_tests.sh) 现场编译并运行 107 个 RISC-V 裸机 ELF 用例（覆盖 RV64I/M/A/F/D/C、陷阱、特权与 Sv39），每例验证 5 遍（`native`、`tlm`、`tlm --dmi`、`tlm --quantum 1`、`tlm --quantum 1024`）并逐字节校验 commit log 一致性，详见 [`tests/bare-metal-riscv-test/README.md`](tests/bare-metal-riscv-test/README.md)。
- **ACT4 `0c9b3c9` + Sail `0.17.1` 合规验证**：手动触发的 [ACT4 工作流](.github/workflows/act4-compliance.yml) 和[声明式测试工具](scripts/act4/)覆盖全部 24 个[选择集](scripts/act4/selections.json)，**1,228/1,228 个用例通过**，无排除项。其中 M5-A 的 `svade` 通过 6/6、非 H `svadu` 通过 9/9，M5-B 的 5 个 `rva23s64` Hypervisor 1.0 选择集通过 253/253（`h-sv` 196/196、`h-svinval` 6/6、`h-svnapot` 15/15、`h-svpbmt` 18/18、`h-svadu` 18/18，覆盖 `docs/dev-plan.md` 所列全部 78 个 RV64 `H` 用例及 `Sv_HSm`/`Sv_HZicbo`，这五个套件共含 92 个依赖 RV64 `H` 的用例）。
- **ACT4 4.0.0（固定基线 `a7c9930`）**：手动触发的 [`.github/workflows/a5-feasibility.yml`](.github/workflows/a5-feasibility.yml) 与 [`scripts/a5/`](scripts/a5/) 在 fail-closed 记账下覆盖 7 个冻结选择集（`proposal`、`m`、`a`、`zca`、`fd`、`zcd`、`priv`）。
- **变异控制回归**：[`scripts/debug/stage6-mutations/`](scripts/debug/stage6-mutations/) 下共 183 个回归补丁在 CI 分片作业中运行。

## 仓库结构

```text
ruscv-sim/
├── src/
│   ├── main.rs          # CLI 入口（`ruscv-sim run`）
│   ├── machine/         # Machine 生命周期、Platform 组装、HostView 与调度边界
│   ├── executor/        # 系统总线、Native/TLM Runner、调试接入与交互终端
│   ├── elf.rs           # ELF64 与原始二进制装载
│   ├── core/            # Hart 架构状态、精确步进、Sv39 翻译、fast-path 块缓存与 RVA23 访存
│   ├── decode/          # 32 位与 RVA23 译码
│   ├── execute/         # 组件指令执行分发
│   ├── isa/             # RV64I/M/A/F/D/C 与 RVA23 标量指令实现
│   ├── csr/             # 特权 CSR（委派、计数器、Sstc、CBO 门控）
│   ├── fpu/             # 位精确 IEEE-754 单/双精度算术、binary16 转换（Zfhmin）、NaN boxing 与 FCSR
│   ├── dm/ & jtag/      # RISC-V Debug Module 1.0、Program Buffer、SBA 与 remote_bitbang
│   ├── memory/ & ram.rs # 平坦内存与 Native/TLM RAM 抽象
│   ├── mmu/             # Sv39 页表项、SATP 与虚拟地址类型
│   ├── physical/        # 统一物理访问与原子 envelope 协议
│   ├── blocking/        # blocking TLM 适配器、DMI、quantum 与设备目标
│   ├── capi/            # C ABI facade（`capi` feature）
│   └── peripherals/     # CLINT、PLIC、UART 16550A、SiFive Syscon、VirtIO-MMIO blk
├── include/             # 手写 C 头文件（`ruscv_sim.h`）
├── integration/systemc/ # pinned SystemC 3.0.2 宿主与 RAM/UART/HTIF target
├── tests/               # Rust 集成测试、C ABI smoke 与自建裸机 RISC-V 程序
├── benches/             # Criterion 基准测试
├── docs/                # 开发计划、ADR、验证记录与 SystemC/TLM 规范
└── scripts/             # 门禁、ELF 套件、C ABI/SystemC smoke、ACT4 与变异控制脚本
```

## 参考

- [RISC-V ISA 手册](https://github.com/riscv/riscv-isa-manual)
- [RVA23 Profile](https://github.com/riscv/riscv-profiles)
- [Spike](https://github.com/riscv-software-src/riscv-isa-sim)

## 许可证

[MIT License](LICENSE)
