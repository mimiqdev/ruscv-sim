//! RISC-V simulator main module
//!
//! This crate provides a RISC-V instruction set simulator with SystemC TLM2.0 interface support.

pub mod blocking;
#[cfg(feature = "capi")]
pub mod capi;
pub mod core;
pub mod csr;
pub mod decode;
pub mod dm;
pub mod elf;
pub mod execute;
pub mod executor;
pub mod ext;
pub mod fpu;
pub mod hart_amods;
mod image;
pub mod isa;
pub mod jtag;
pub mod machine;
pub mod memory;
pub mod mmu;
pub mod peripherals;
pub mod physical;
pub mod platform;
mod ram;
pub mod tlm;

pub use blocking::{
    BlockingAtomicExtension, BlockingAtomicOperation, BlockingAtomicOutcome, BlockingCommand,
    BlockingDebug, BlockingDeviceEvent, BlockingDeviceTarget, BlockingDirectMemAccess,
    BlockingDirectMemGrant, BlockingDirectMemInvalidator, BlockingDirectMemQuery,
    BlockingDirectMemRegistry, BlockingDirectMemResponse, BlockingExtension, BlockingInitiator,
    BlockingResponseStatus, BlockingTarget, BlockingTransaction, DeviceTargets, Femtoseconds,
    Transport, ZeroDelayRam,
};
pub use core::{
    CoreState, CoreStepOutcome, DebugMemFault, HartStepOutcome, InstructionInProgress,
    InstructionRetired, LegacyTypedMemoryAdapter, MemoryAdapter, PhysicalAtomicAdapter,
    PhysicalMemoryAdapter, PrivilegeMode, RiscvCore, SharedDataAccess, SharedPhysicalAccess,
    SimulatorFailure, SimulatorFailureKind, StepOutcome, TrapContinuationPolicy, TrapEntered,
    TrapEntryError,
};
pub use csr::{CsrAccess, CsrError, CsrFile};
pub use decode::{DecodeError, DecodedInstruction, InstructionDecoder, InstructionFormat};
pub use dm::DebugModule;
pub use dm::{SbaAccessSize, SbaFault, SbaRequest};
pub use execute::{ExecuteError, Executor};
pub use executor::{
    load_and_run, load_and_run_file, load_and_run_file_with_config,
    load_and_run_file_with_config_and_rx, load_and_run_file_with_debug,
    load_and_run_file_with_debug_isa, load_and_run_file_with_isa,
    load_and_run_image_with_config_and_rx, load_and_run_with_debug, load_and_run_with_debug_isa,
    load_and_run_with_isa, ExecutionResult, ExecutorError, RiscVSimulator,
};
pub use ext::{
    CompositionRoute, CsrAccessContext, CsrRange, CsrSideEffects, CsrWriteOutcome,
    EmptyExtensionState, EncodingClaim, ExtensionClass, ExtensionConfigError, ExtensionDescriptor,
    ExtensionExecError, ExtensionExecOutcome, ExtensionHost, ExtensionId, ExtensionInstruction,
    ExtensionRegistry, ExtensionState, ExtensionStatus, ExtensionStoreChunk, InstructionKind,
    InstructionLength, IsaExtension, TransactionBudget,
};
pub use fpu::{Fcsr, Fpr, FpuRegisterFile};
pub use hart_amods::{AmoArithmeticError, AmoOperation};
pub use isa::IsaProfile;
pub use jtag::{BitbangReply, DmiBus, DmiFault, JtagDtm, RemoteBitbangConfig, TapState};
pub use machine::{BootBlob, BootRegs, DebugPort, VirtioBlkBackend, VirtioBlkConfig};
pub use memory::{MemoryError, MemoryInterface, SimpleMemory};
pub use mmu::{
    AccessType, Mmu, MmuConfig, MmuError, Satp, Tlb, TlbEntry, TlbStats, TranslationMode,
};
pub use physical::{
    AccessCategory, AccessWidth, AmoKind, AmoTransform, AmoWidth, AtomicAccess, AtomicAccessError,
    AtomicAccessKind, AtomicAccessResult, AtomicBackend, AtomicBackendFailure, AtomicBackendResult,
    AtomicOrdering, AtomicProtocolError, AtomicRequest, AtomicRequestDescriptor,
    AtomicReservationContext, AtomicResponse, AtomicResponseCompletion, AtomicTargetRejection,
    AtomicUnknownCompletion, CommittedWriteSnapshot, ConditionalStatus, NativeAtomicTarget,
    NativePhysicalTarget, NativeRamBackend, NativeSystemBusBackend, PhysicalAccess,
    PhysicalAccessError, PhysicalAccessKind, PhysicalAccessPort, PhysicalAccessResult,
    PhysicalBackend, PhysicalBackendError, PhysicalBackendFailure, PhysicalBackendResult,
    PhysicalCompletion, PhysicalCompletionKind, PhysicalDataAccess, PhysicalProtocolError,
    PhysicalRequest, PhysicalRequestDescriptor, PhysicalRequestKind, PhysicalResponse,
    PhysicalResponseBytes, PhysicalResponseCompletion, PhysicalSpan, PhysicalTargetRejection,
    PhysicalTargetRejectionReason, PhysicalUnknownCompletion, PhysicalWidth, PureAmoTransform,
    RawPhysicalBytes, SharedNativeBackend, SystemBusPhysicalBackend, ValidatedAtomicAccess,
    ValidatedPhysicalAccess, MAX_COMMITTED_WRITE_SNAPSHOT_BYTES, MAX_PHYSICAL_ACCESS_BYTES,
};
pub use platform::{
    AddressRegion, PresentedInterruptLines, QuantumLedger, RegionKind, RegionRange, SysconAction,
    SystemBus, SystemBusConfig, SYSCON_FINISHER_FAIL, SYSCON_FINISHER_PASS, SYSCON_FINISHER_RESET,
    SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_CLINT_SIZE, SYSTEM_BUS_HTIF_BASE, SYSTEM_BUS_HTIF_SIZE,
    SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_GATEWAY, SYSTEM_BUS_PLIC_NUM_SOURCES,
    SYSTEM_BUS_PLIC_SIZE, SYSTEM_BUS_PLIC_UART_SOURCE, SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE,
    SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_SYSCON_SIZE, SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW,
    SYSTEM_BUS_VIRTIO_BLK_BASE, SYSTEM_BUS_VIRTIO_BLK_SIZE,
};

// TLM2.0 导出
pub use tlm::{
    // 地址和 DMI
    AddressRange,
    ArbitrationPolicy,
    BusRoute,
    DataExtensionMode,
    DmiAccessRights,
    DmiData,
    // 时间管理
    ScTime,
    ScTimeUnit,
    // 总线和路由
    TlmBus,
    TlmBusBridge,
    // 基础类型
    TlmCommand,
    // 错误和同步
    TlmError,
    // 核心结构
    TlmGenericPayload,
    // 接口 trait
    TlmInitiator,
    TlmInterface,
    TlmPayloadBuilder,
    TlmPhase,
    TlmResponseStatus,
    // 简单内存
    TlmSimpleMemory,
    TlmSyncEnum,
    TlmTarget,
    TlmTime,
};

// 外设导出
pub use peripherals::{
    // CLINT
    Clint,
    // 错误类型
    PeripheralError,
    // 配置
    PlatformConfig,
    // PLIC
    Plic,
    // UART
    Uart16550,
    CLINT_SIZE,
    FIFO_DEPTH,
    MAX_INTERRUPT_SOURCES,
    MAX_PRIORITY,
    PLIC_SIZE,
    UART_SIZE,
};

// 子模块特定导出
/// CLINT 寄存器偏移
pub use peripherals::clint::reg_offset as clint_reg;
/// PLIC 寄存器偏移
pub use peripherals::plic::reg_offset as plic_reg;
/// UART 寄存器偏移和位定义
pub use peripherals::uart16550::{
    fcr_bits as uart_fcr, ier_bits as uart_ier, iir_bits as uart_iir, lcr_bits as uart_lcr,
    lsr_bits as uart_lsr, mcr_bits as uart_mcr, reg_offset as uart_reg,
};
