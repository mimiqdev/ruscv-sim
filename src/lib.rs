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
pub mod snapshot;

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
    load_and_run_image_with_checkpoint, load_and_run_image_with_config_and_rx,
    load_and_run_image_with_config_and_stats, load_and_run_restored_checkpoint,
    load_and_run_with_debug, load_and_run_with_debug_isa, load_and_run_with_isa,
    CheckpointRunOutcome, ExecutionResult, ExecutorError, RiscVSimulator,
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
pub use isa::{InvalidPmpEntriesError, IsaProfile, MaxPagingMode, PmpEntries};
pub use jtag::{BitbangReply, DmiBus, DmiFault, JtagDtm, RemoteBitbangConfig, TapState};
pub use machine::{
    check_output_path_no_alias, check_record_path_no_alias, open_output_file_no_alias, AiaMode,
    BootBlob, BootRegs, CheckpointProgress, CheckpointRequest, CheckpointRequestState,
    CheckpointSummary, CheckpointTrigger, DebugPort, FwDynamicInfo, HartCounters, Machine,
    MachineConfig, MachineError, ReplayAiaRecord, ReplayEvent, ReplayHeader, ReplayPayload,
    RestoreHosts, SecondaryHartResetPolicy, VirtioBlkBackend, VirtioBlkConfig,
    OPENSBI_FW_DYNAMIC_INFO_MAGIC, OPENSBI_FW_DYNAMIC_INFO_VERSION, REPLAY_FORMAT_VERSION,
    REPLAY_SOURCE_EXTERNAL_IRQ, REPLAY_SOURCE_FROMHOST, REPLAY_SOURCE_UART_RX,
};
pub use memory::{MemoryError, MemoryInterface, SimpleMemory};
pub use mmu::{AccessType, MmuError, Satp, TranslationMode};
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
    crg_reg, ieee_crc32, ref_dma_reg, reset_cause, AddressMap, AddressMapError, AddressRegion,
    BoardDescriptor, BoardDeviceRegistration, BootFlash, BootFlashHeader, BootRom,
    BusAccessContext, CrgSyscon, DmaPolicy, DmaPort, FileMmioTraceSink, HartControlAction,
    IrqBinding, MmioAperture, MmioDevice, MmioDeviceFactory, MmioTraceAccess, MmioTraceFilter,
    MmioTraceRecord, MmioTraceResult, MmioTraceSink, MmioWarning, PlatformEvent,
    PresentedInterruptLines, QuantumLedger, RefDmaAccel, RegionKind, RegionRange, ResetKind,
    SysconAction, SystemBus, SystemBusConfig, MAX_DMA_CHUNK_BYTES, REF_SOC_BOOT_FLASH_BASE,
    REF_SOC_BOOT_FLASH_HEADER_MAGIC, REF_SOC_BOOT_FLASH_HEADER_SIZE,
    REF_SOC_BOOT_FLASH_HEADER_VERSION, REF_SOC_BOOT_FLASH_SIZE, REF_SOC_BOOT_ROM_BASE,
    REF_SOC_BOOT_ROM_SIZE, REF_SOC_CLINT_BASE, REF_SOC_CLINT_SIZE, REF_SOC_CRG_SYSCON_BASE,
    REF_SOC_CRG_SYSCON_SIZE, REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET, REF_SOC_DMA_BASE,
    REF_SOC_DMA_SIZE, REF_SOC_PLIC_BASE, REF_SOC_PLIC_DMA_SOURCE, REF_SOC_PLIC_NUM_SOURCES,
    REF_SOC_PLIC_SIZE, REF_SOC_PLIC_UART_SOURCE, REF_SOC_PLIC_VIRTIO_BLK_SOURCE, REF_SOC_RAM_BASE,
    REF_SOC_UART_BASE, REF_SOC_UART_SIZE, REF_SOC_VIRTIO_BLK_BASE, REF_SOC_VIRTIO_BLK_SIZE,
    RUSCV_REF_SOC_BOARD_ID, RUSCV_VIRT_BOARD_ID, SYSCON_FINISHER_FAIL, SYSCON_FINISHER_PASS,
    SYSCON_FINISHER_RESET, SYSTEM_BUS_CLINT_BASE, SYSTEM_BUS_CLINT_SIZE, SYSTEM_BUS_HTIF_BASE,
    SYSTEM_BUS_HTIF_SIZE, SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_GATEWAY,
    SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_PLIC_SIZE, SYSTEM_BUS_PLIC_UART_SOURCE,
    SYSTEM_BUS_PLIC_VIRTIO_BLK_SOURCE, SYSTEM_BUS_SYSCON_BASE, SYSTEM_BUS_SYSCON_SIZE,
    SYSTEM_BUS_UART_BASE, SYSTEM_BUS_UART_WINDOW, SYSTEM_BUS_VIRTIO_BLK_BASE,
    SYSTEM_BUS_VIRTIO_BLK_SIZE,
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
pub use snapshot::{
    decode_zero_elided_pages, encode_zero_elided_pages, SnapshotError, SnapshotReader,
    SnapshotSection, SnapshotWriter,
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
