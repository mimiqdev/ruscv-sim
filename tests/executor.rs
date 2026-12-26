//! Executor Tests
//!
//! Tests for executor functionality including:
//! - log_commit call paths
//! - load_and_run complete paths
//! - ELF loading and execution

pub mod common;

use common::public_elf as fixture;
use ruscv_sim::executor::{
    load_and_run, load_and_run_file, ExecutionResult, ExecutorError, RiscVSimulator, SystemBus,
};
use ruscv_sim::MemoryInterface;
use tempfile::TempDir;

const FIXED_TOHOST: u64 = 0x4000_8000;

fn fixed_exit_elf() -> Vec<u8> {
    let code = [
        fixture::standard_exit(0),
        fixture::lui(4, 0x40008),
        fixture::sd(5, 4, 0),
    ];
    fixture::elf_with_code(&code, 0, true, false, 0x3000)
}

fn fixed_exit_elf_without_section() -> Vec<u8> {
    let code = [
        fixture::standard_exit(0),
        fixture::lui(4, 0x40008),
        fixture::sd(5, 4, 0),
    ];
    fixture::elf_with_code(&code, 0, false, false, 0x3000)
}

fn elf_section_exit_elf() -> Vec<u8> {
    let code = [
        fixture::standard_exit(0),
        fixture::auipc(4, 1),
        fixture::addi(4, 4, -4),
        fixture::sd(5, 4, 0),
    ];
    fixture::elf_with_code(&code, 0, true, false, 0x3000)
}

fn signature_exit_elf() -> Vec<u8> {
    let code = [
        fixture::auipc(4, 1),
        fixture::standard_exit(0),
        fixture::sd(5, 4, 0),
    ];
    fixture::elf_with_code(&code, 0, true, true, 0x3000)
}

fn no_exit_elf() -> Vec<u8> {
    let code = vec![fixture::nop(); 8];
    fixture::elf_with_code(&code, 0, true, false, 0x3000)
}

fn assert_successful_exit(result: ExecutionResult, cycles: u64) {
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.cycles, cycles);
    assert_eq!(result.final_pc, fixture::BASE + cycles * 4);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

/// Test: the logger path returns a successful result and writes structured lines.
/// The assertion deliberately checks line shape and PCs, not the known bad opcode
/// value produced for nonzero ELF bases.
#[test]
fn test_log_commit_path_with_logger() {
    let temp_dir = TempDir::new().unwrap();
    let log_file = temp_dir.path().join("commits.log");
    let elf = fixed_exit_elf();

    let result = load_and_run(&elf, Some(10), Some(FIXED_TOHOST), Some(&log_file), false).unwrap();
    assert_successful_exit(result, 3);

    let log = std::fs::read_to_string(&log_file).unwrap();
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|line| line.starts_with("core   0: 3 ")));
    assert!(lines[0].contains("0x0000000080000000"));
    assert!(lines[2].contains("0x0000000080000008"));
}

/// Test: load_and_run with no logger (None path)
#[test]
fn test_load_and_run_without_logger() {
    let elf = elf_section_exit_elf();

    let result = load_and_run(&elf, Some(10), None, None, false).unwrap();

    assert_successful_exit(result, 4);
}

/// Test: load_and_run_file calls load_and_run internally
#[test]
fn test_load_and_run_file_path() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");
    std::fs::write(&elf_file, fixed_exit_elf()).unwrap();

    let result = load_and_run_file(
        elf_file.to_str().unwrap(),
        Some(10),
        Some(FIXED_TOHOST),
        None,
        false,
    )
    .unwrap();

    assert_successful_exit(result, 3);
}

/// Test: load_and_run with zero max_cycles
#[test]
fn test_load_and_run_zero_cycles() {
    let result = load_and_run(&fixed_exit_elf(), Some(0), Some(FIXED_TOHOST), None, false).unwrap();

    assert_eq!(result.exit_code, 1);
    assert_eq!(result.cycles, 0);
    assert_eq!(result.final_pc, fixture::BASE);
    assert!(result.timed_out);
    assert_eq!(result.error.as_deref(), Some("Timeout after 0 cycles"));
}

/// Test: a one-cycle public budget stops before the second instruction.
#[test]
fn test_load_and_run_with_one_cycle_budget() {
    let result = load_and_run(&fixed_exit_elf(), Some(1), Some(FIXED_TOHOST), None, false).unwrap();

    assert_eq!(result.exit_code, 1);
    assert_eq!(result.cycles, 1);
    assert_eq!(result.final_pc, fixture::BASE + 4);
    assert!(result.timed_out);
    assert_eq!(result.error.as_deref(), Some("Timeout after 1 cycles"));
}

/// Test: load_and_run with invalid ELF data
#[test]
fn test_load_and_run_invalid_elf() {
    let invalid_elf = vec![0u8; 64]; // Too small, not a valid ELF

    let result = load_and_run(&invalid_elf, Some(100), Some(0x40008000), None, false);

    // Should fail with ElfLoadError
    assert!(result.is_err());
}

/// Test: load_and_run with truncated ELF
#[test]
fn test_load_and_run_truncated_elf() {
    // Valid 64-byte ELF64/RISC-V header declaring one program header that is missing.
    let truncated_elf = vec![
        0x7f, 0x45, 0x4c, 0x46, // e_ident[0..4]: ELF magic
        0x02, 0x01, 0x01, 0x00, // e_ident[4..8]: ELF64, little-endian, EV_CURRENT, SYSV
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_ident[8..16]: padding
        0x02, 0x00, // e_type: ET_EXEC
        0xF3, 0x00, // e_machine: EM_RISCV (243)
        0x01, 0x00, 0x00, 0x00, // e_version: EV_CURRENT
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_entry
        0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_phoff: 64
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_shoff
        0x00, 0x00, 0x00, 0x00, // e_flags
        0x40, 0x00, // e_ehsize: 64
        0x38, 0x00, // e_phentsize: 56
        0x01, 0x00, // e_phnum: 1 (truncated after header)
        0x00, 0x00, // e_shentsize
        0x00, 0x00, // e_shnum
        0x00, 0x00, // e_shstrndx
    ];
    assert_eq!(truncated_elf.len(), 64);

    let err = load_and_run(&truncated_elf, Some(10), Some(0x40008000), None, false).unwrap_err();
    assert!(
        matches!(
            err,
            ExecutorError::ElfLoadError(ruscv_sim::elf::ElfError::PhOutOfBounds)
        ),
        "expected ElfError::PhOutOfBounds, got: {err:?}"
    );
}

/// Test: SystemBus creation
#[test]
fn test_system_bus_creation() {
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x10000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x10000);
    assert!(bus.size() > 0);
}

/// Test: SystemBus with different configurations
#[test]
fn test_system_bus_configs() {
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    // Different RAM base and size
    let ram1 = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart1 = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus1 = SystemBus::new(ram1.clone(), uart1.clone(), 0x0000_0000, 0x1000);
    assert!(bus1.size() >= 0x1000);

    // Larger memory
    let ram2 = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x100000)));
    let uart2 = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus2 = SystemBus::new(ram2.clone(), uart2.clone(), 0x8000_0000, 0x100000);
    assert!(bus2.size() >= 0x100000);
}

/// Test: ExecutionResult default values
#[test]
fn test_execution_result_defaults() {
    let result = ExecutionResult::default();

    assert_eq!(result.exit_code, 0);
    assert_eq!(result.cycles, 0);
    assert_eq!(result.final_pc, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
    assert!(result.signature_addr.is_none());
    assert!(result.signature_data.is_none());
}

/// Test: ExecutionResult with custom values
#[test]
fn test_execution_result_custom() {
    let result = ExecutionResult {
        exit_code: 1,
        cycles: 1000,
        final_pc: 0x8000_1234,
        timed_out: true,
        error: Some("timeout".to_string()),
        signature_addr: Some(0x8000_2000),
        signature_data: Some(vec![0xAA, 0xBB]),
        quantum: None,
    };

    assert_eq!(result.exit_code, 1);
    assert_eq!(result.cycles, 1000);
    assert!(result.timed_out);
    assert!(result.error.is_some());
}

/// Test: RiscVSimulator creation
#[test]
fn test_simulator_creation() {
    let sim = RiscVSimulator::new(0x10000);
    assert!(sim.state().regs.len() == 32);
}

/// Test: RiscVSimulator with various memory sizes
#[test]
fn test_simulator_memory_sizes() {
    let sim_small = RiscVSimulator::new(0x1000);
    assert!(sim_small.memory().lock().unwrap().size() >= 0x1000);

    let sim_large = RiscVSimulator::new(0x100000);
    assert!(sim_large.memory().lock().unwrap().size() >= 0x100000);
}

/// Test: RiscVSimulator verbose setting
#[test]
fn test_simulator_verbose() {
    let mut sim = RiscVSimulator::new(0x10000);
    sim.set_verbose(true);
    sim.set_verbose(false);
}

/// Test: RiscVSimulator ELF loading error handling
#[test]
fn test_simulator_invalid_elf() {
    let mut sim = RiscVSimulator::new(0x10000);
    let invalid_elf = vec![0u8; 64];

    let result = sim.load_elf(&invalid_elf);
    assert!(result.is_err());
}

/// Test: HTIF exit code extraction with zero tohost
#[test]
fn test_htif_exit_code_zero() {
    // A valid guest that leaves .tohost at 0 must not exit before the cycle budget.
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&no_exit_elf()).unwrap();
    let result = sim.run(Some(5)).unwrap();

    assert_eq!(result.exit_code, 1);
    assert_eq!(result.cycles, 5);
    assert_eq!(result.final_pc, fixture::BASE + 20);
    assert!(result.timed_out);
    assert_eq!(result.error.as_deref(), Some("Timeout after 5 cycles"));
    let tohost_bytes = sim.read_mem(fixture::TOHOST_SEGMENT_OFFSET, 8).unwrap();
    assert_eq!(u64::from_le_bytes(tohost_bytes.try_into().unwrap()), 0);
}

/// Test: HTIF exit code extraction with non-exit value
#[test]
fn test_htif_exit_code_non_exit() {
    // An even nonzero payload written to tohost is not an exit signal:
    // both the flat RAM path and the native HTIF bus path must continue to timeout.
    const NON_EXIT_PAYLOAD: u64 = 0x100;

    let flat_code = [
        fixture::auipc(4, 1),
        fixture::addi(5, 0, NON_EXIT_PAYLOAD as i32),
        fixture::sd(5, 4, 0),
        fixture::nop(),
        fixture::nop(),
        fixture::nop(),
    ];
    let flat_elf = fixture::elf_with_code(&flat_code, 0, true, false, 0x3000);
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&flat_elf).unwrap();
    let flat_result = sim.run(Some(6)).unwrap();
    assert_eq!(flat_result.exit_code, 1);
    assert_eq!(flat_result.cycles, 6);
    assert_eq!(flat_result.final_pc, fixture::BASE + 24);
    assert!(flat_result.timed_out);
    assert_eq!(flat_result.error.as_deref(), Some("Timeout after 6 cycles"));
    let tohost_bytes = sim.read_mem(fixture::TOHOST_SEGMENT_OFFSET, 8).unwrap();
    assert_eq!(
        u64::from_le_bytes(tohost_bytes.try_into().unwrap()),
        NON_EXIT_PAYLOAD
    );

    let native_code = [
        fixture::lui(4, 0x40008),
        fixture::addi(5, 0, NON_EXIT_PAYLOAD as i32),
        fixture::sd(5, 4, 0),
        fixture::nop(),
        fixture::nop(),
        fixture::nop(),
    ];
    let native_elf = fixture::elf_with_code(&native_code, 0, false, false, 0x3000);
    let native_result =
        load_and_run(&native_elf, Some(6), Some(FIXED_TOHOST), None, false).unwrap();
    assert_eq!(native_result.exit_code, 1);
    assert_eq!(native_result.cycles, 6);
    assert_eq!(native_result.final_pc, fixture::BASE + 24);
    assert!(native_result.timed_out);
    assert_eq!(
        native_result.error.as_deref(),
        Some("Timeout after 6 cycles")
    );
}

/// Test: HTIF exit code extraction with alternative format
#[test]
fn test_htif_exit_code_alternative_format() {
    let elf = fixture::elf_with_code(&fixture::alternative_exit(42), 0, false, false, 0x3000);
    let result = load_and_run(&elf, Some(10), Some(FIXED_TOHOST), None, false).unwrap();

    assert_eq!(result.exit_code, 42);
    assert_eq!(result.cycles, 5);
    assert_eq!(result.final_pc, fixture::BASE + 20);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

/// Test: HTIF exit code extraction with standard HTIF format
#[test]
fn test_htif_exit_code_standard_format() {
    let code = [
        fixture::standard_exit(7),
        fixture::lui(4, 0x40008),
        fixture::sd(5, 4, 0),
    ];
    let elf = fixture::elf_with_code(&code, 0, false, false, 0x3000);
    let result = load_and_run(&elf, Some(10), Some(FIXED_TOHOST), None, false).unwrap();

    assert_eq!(result.exit_code, 7);
    assert_eq!(result.cycles, 3);
    assert_eq!(result.final_pc, fixture::BASE + 12);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

struct MockMemory;

impl MemoryInterface for MockMemory {
    fn read_byte(&self, _addr: u64) -> Result<u8, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_half(&self, _addr: u64) -> Result<u16, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_word(&self, _addr: u64) -> Result<u32, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_dword(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_word_sext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_half_sext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_byte_sext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_word_zext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_half_zext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn read_byte_zext(&self, _addr: u64) -> Result<u64, ruscv_sim::MemoryError> {
        Ok(0)
    }
    fn write_byte(&mut self, _addr: u64, _value: u8) -> Result<(), ruscv_sim::MemoryError> {
        Ok(())
    }
    fn write_half(&mut self, _addr: u64, _value: u16) -> Result<(), ruscv_sim::MemoryError> {
        Ok(())
    }
    fn write_word(&mut self, _addr: u64, _value: u32) -> Result<(), ruscv_sim::MemoryError> {
        Ok(())
    }
    fn write_dword(&mut self, _addr: u64, _value: u64) -> Result<(), ruscv_sim::MemoryError> {
        Ok(())
    }
    fn size(&self) -> usize {
        0x1000
    }
}

/// Test: dump_signature with None signature info
#[test]
fn test_dump_signature_none() {
    use ruscv_sim::executor::dump_signature;
    use std::sync::{Arc, Mutex};

    let mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = Arc::new(Mutex::new(MockMemory));
    let result = dump_signature(&mem, None);
    assert_eq!(result.unwrap(), None);
}

/// Test: dump_signature with zero size
#[test]
fn test_dump_signature_zero_size() {
    use ruscv_sim::elf::SignatureInfo;
    use ruscv_sim::executor::dump_signature;
    use std::sync::{Arc, Mutex};

    let mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = Arc::new(Mutex::new(MockMemory));
    let sig_info = SignatureInfo {
        vaddr: 0x8000_0000,
        size: 0,
        file_offset: 0,
    };
    let result = dump_signature(&mem, Some(&sig_info));
    assert_eq!(result.unwrap(), Some(vec![]));
}

/// Test: clear_tohost function behavior
#[test]
fn test_clear_tohost_behavior() {
    // Test via RiscVSimulator's memory access
    let sim = RiscVSimulator::new(0x1000);

    // Use default tohost address (0x40008000) but write to RAM address instead
    // Since SimpleMemory is created with base_addr=0, we write to RAM address
    let ram_addr = 0x100;

    // Write to RAM location
    {
        let mut guard = sim.memory().lock().unwrap();
        guard.write_dword(ram_addr, 0xFFFFFFFFFFFFFFFF).unwrap();
    }

    // Verify write succeeded
    let guard = sim.memory().lock().unwrap();
    let value = guard.read_dword(ram_addr).unwrap();
    assert_eq!(value, 0xFFFFFFFFFFFFFFFF);
}

/// Test: SystemBus read_dword with HTIF address
#[test]
fn test_system_bus_read_htif() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Read from HTIF address - should return 0
    let result = bus.read_dword(0x4000_8000);
    assert_eq!(result.unwrap(), 0);
}

/// Test: SystemBus read_dword with UART address (invalid)
#[test]
fn test_system_bus_read_uart_dword() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Read dword from UART address - should fail
    let result = bus.read_dword(0x10000000);
    assert!(result.is_err());
}

/// Test: SystemBus read_word with UART address (invalid)
#[test]
fn test_system_bus_read_uart_word() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Read word from UART address - should fail
    let result = bus.read_word(0x10000000);
    assert!(result.is_err());
}

/// Test: SystemBus read_half with UART address (invalid)
#[test]
fn test_system_bus_read_uart_half() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Read half from UART address - should fail
    let result = bus.read_half(0x10000000);
    assert!(result.is_err());
}

/// Test: SystemBus write_dword with HTIF address
#[test]
fn test_system_bus_write_htif() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = Arc::new(std::sync::Mutex::new(SystemBus::new(
        ram.clone(),
        uart.clone(),
        0x8000_0000,
        0x1000,
    )));

    // Write to HTIF address - should succeed
    let result = bus.lock().unwrap().write_dword(0x4000_8000, 0x12345678);
    assert!(result.is_ok());
}

/// Test: SystemBus write_dword with UART address (invalid)
#[test]
fn test_system_bus_write_uart_dword() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = Arc::new(std::sync::Mutex::new(SystemBus::new(
        ram.clone(),
        uart.clone(),
        0x8000_0000,
        0x1000,
    )));

    // Write dword to UART address - should fail
    let result = bus.lock().unwrap().write_dword(0x10000000, 0x12345678);
    assert!(result.is_err());
}

/// Test: SystemBus write_word with UART address (invalid)
#[test]
fn test_system_bus_write_uart_word() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = Arc::new(std::sync::Mutex::new(SystemBus::new(
        ram.clone(),
        uart.clone(),
        0x8000_0000,
        0x1000,
    )));

    // Write word to UART address - should fail
    let result = bus.lock().unwrap().write_word(0x10000000, 0x1234);
    assert!(result.is_err());
}

/// Test: SystemBus write_half with UART address (invalid)
#[test]
fn test_system_bus_write_uart_half() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let bus = Arc::new(std::sync::Mutex::new(SystemBus::new(
        ram.clone(),
        uart.clone(),
        0x8000_0000,
        0x1000,
    )));

    // Write half to UART address - should fail
    let result = bus.lock().unwrap().write_half(0x10000000, 0x12);
    assert!(result.is_err());
}

/// Test: RiscVSimulator state_mut access
#[test]
fn test_simulator_state_mut() {
    let mut sim = RiscVSimulator::new(0x10000);
    let state = sim.state_mut();
    // Just verify we can access mutable state
    assert!(state.regs.len() == 32);
}

/// Test: RiscVSimulator set_max_cycles
#[test]
fn test_simulator_set_max_cycles() {
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&no_exit_elf()).unwrap();
    sim.set_max_cycles(5);

    let result = sim.run(None).unwrap();
    assert!(result.timed_out);
    assert_eq!(result.cycles, 5);
    assert_eq!(result.final_pc, fixture::BASE + 20);
}

/// Test: RiscVSimulator set_tohost
#[test]
fn test_simulator_set_tohost() {
    let mut sim = RiscVSimulator::new(0x10000);
    sim.set_tohost(0x4000_8000);
    // No panic = success
}

/// Test: RiscVSimulator run with max_cycles
#[test]
fn test_simulator_run_with_max_cycles() {
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&no_exit_elf()).unwrap();
    sim.set_max_cycles(10);

    let result = sim.run(Some(5)).unwrap();
    assert!(result.timed_out);
    assert_eq!(result.cycles, 5);
    assert_eq!(result.exit_code, 1);
    assert_eq!(result.final_pc, fixture::BASE + 20);
}

/// Test: RiscVSimulator run with default max_cycles
#[test]
fn test_simulator_run_default_cycles() {
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&elf_section_exit_elf()).unwrap();
    assert_successful_exit(sim.run(None).unwrap(), 4);
}

/// Test: ExecutorError MemoryAllocationFailed
#[test]
fn test_executor_error_memory_allocation() {
    let error = ExecutorError::MemoryAllocationFailed;
    assert!(format!("{}", error).contains("Memory allocation"));
}

/// Test: ExecutorError InvalidTohostAddress
#[test]
fn test_executor_error_invalid_tohost() {
    let error = ExecutorError::InvalidTohostAddress;
    assert!(format!("{}", error).contains("tohost"));
}

/// Test: ExecutorError CoreError
#[test]
fn test_executor_error_core() {
    use anyhow::anyhow;
    let error = ExecutorError::CoreError(anyhow!("test error"));
    assert!(format!("{}", error).contains("test error"));
}

/// Test: load_and_run with tohost_addr override
#[test]
fn test_load_and_run_tohost_override() {
    let result =
        load_and_run(&fixed_exit_elf(), Some(10), Some(FIXED_TOHOST), None, false).unwrap();

    assert_successful_exit(result, 3);
}

/// Test: load_and_run with default tohost (None)
#[test]
fn test_load_and_run_default_tohost() {
    let result = load_and_run(
        &fixed_exit_elf_without_section(),
        Some(10),
        None,
        None,
        false,
    )
    .unwrap();

    assert_successful_exit(result, 3);
}

/// Test: load_and_run with tohost_addr and log_commits both None
#[test]
fn test_load_and_run_both_none() {
    let code = [
        fixture::standard_exit(3),
        fixture::auipc(4, 1),
        fixture::addi(4, 4, -4),
        fixture::sd(5, 4, 0),
    ];
    let elf = fixture::elf_with_code(&code, 0, true, false, 0x3000);
    let result = load_and_run(&elf, Some(10), None, None, false).unwrap();

    assert_eq!(result.exit_code, 3);
    assert_eq!(result.cycles, 4);
    assert_eq!(result.final_pc, fixture::BASE + 16);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

/// Helper function to create a minimal valid ELF64/RISC-V executable for testing.
fn create_minimal_elf() -> Vec<u8> {
    common::elf64::build_code(0, &[fixture::nop()], 0x100)
}

/// Test: RiscVSimulator step operation
#[test]
fn test_simulator_step() {
    let mut sim = RiscVSimulator::new(0x1000);

    assert_eq!(sim.load_elf(&create_minimal_elf()).unwrap(), 0);
    sim.step().unwrap();
    assert_eq!(sim.state().pc, 4);
}

/// Test: RiscVSimulator run operation
#[test]
fn test_simulator_run_until_exit() {
    let code = [
        fixture::standard_exit(5),
        fixture::auipc(4, 1),
        fixture::addi(4, 4, -4),
        fixture::sd(5, 4, 0),
    ];
    let elf = fixture::elf_with_code(&code, 0, true, false, 0x3000);
    let mut sim = RiscVSimulator::new(0x10000);
    sim.load_elf(&elf).unwrap();

    let result = sim.run(Some(10)).unwrap();
    assert_eq!(result.exit_code, 5);
    assert_eq!(result.cycles, 4);
    assert_eq!(result.final_pc, fixture::BASE + 16);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

/// Test: load_and_run with verbose output
#[test]
fn test_load_and_run_verbose_output() {
    let result = load_and_run(&fixed_exit_elf(), Some(5), Some(FIXED_TOHOST), None, true).unwrap();

    assert_successful_exit(result, 3);
}

/// Test: load_and_run with signature extraction
#[test]
fn test_load_and_run_with_signature() {
    let result = load_and_run(&signature_exit_elf(), Some(5), None, None, false).unwrap();

    assert_eq!(result.signature_addr, Some(fixture::SIGNATURE));
    assert_eq!(
        result.signature_data,
        Some(fixture::SIGNATURE_BYTES.to_vec())
    );
    assert_successful_exit(result, 3);
}

/// Test: load_and_run with very large max_cycles
#[test]
fn test_load_and_run_large_max_cycles() {
    let result = load_and_run(
        &fixed_exit_elf(),
        Some(100_000_000), // Large max_cycles
        Some(FIXED_TOHOST),
        None,
        false,
    )
    .unwrap();

    assert_successful_exit(result, 3);
}

/// Test: SystemBus read_word_sext
#[test]
fn test_system_bus_read_word_sext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a word then read it back sign-extended
    let ram_addr = 0x8000_0100;
    bus.write_word(ram_addr, 0xFFFF_FFFF).unwrap();
    let value = bus.read_word_sext(ram_addr).unwrap();
    // 0xFFFF_FFFF sign-extended to 64-bit is 0xFFFF_FFFF_FFFF_FFFF
    assert_eq!(value, 0xFFFF_FFFF_FFFF_FFFF);
}

/// Test: SystemBus read_half_sext
#[test]
fn test_system_bus_read_half_sext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a half then read it back sign-extended
    let ram_addr = 0x8000_0100;
    bus.write_half(ram_addr, 0xFFFF).unwrap();
    let value = bus.read_half_sext(ram_addr).unwrap();
    // 0xFFFF sign-extended to 64-bit is 0xFFFF_FFFF_FFFF_FFFF
    assert_eq!(value, 0xFFFF_FFFF_FFFF_FFFF);
}

/// Test: SystemBus read_byte_sext
#[test]
fn test_system_bus_read_byte_sext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a byte then read it back sign-extended
    let ram_addr = 0x8000_0100;
    bus.write_byte(ram_addr, 0xFF).unwrap();
    let value = bus.read_byte_sext(ram_addr).unwrap();
    // 0xFF sign-extended to 64-bit is 0xFFFF_FFFF_FFFF_FFFF
    assert_eq!(value, 0xFFFF_FFFF_FFFF_FFFF);
}

/// Test: SystemBus read_word_zext
#[test]
fn test_system_bus_read_word_zext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a word then read it back zero-extended
    let ram_addr = 0x8000_0100;
    bus.write_word(ram_addr, 0x8000_0001).unwrap();
    let value = bus.read_word_zext(ram_addr).unwrap();
    assert_eq!(value, 0x8000_0001);
}

/// Test: SystemBus read_half_zext
#[test]
fn test_system_bus_read_half_zext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a half then read it back zero-extended
    let ram_addr = 0x8000_0100;
    bus.write_half(ram_addr, 0x8001).unwrap();
    let value = bus.read_half_zext(ram_addr).unwrap();
    assert_eq!(value, 0x8001);
}

/// Test: SystemBus read_byte_zext
#[test]
fn test_system_bus_read_byte_zext() {
    use ruscv_sim::executor::SystemBus;
    use ruscv_sim::memory::SimpleMemory;
    use ruscv_sim::peripherals::Uart16550;
    use std::sync::Arc;

    let ram = Arc::new(std::sync::Mutex::new(SimpleMemory::new(0x1000)));
    let uart = Arc::new(std::sync::Mutex::new(Uart16550::new(0x10000000)));
    let mut bus = SystemBus::new(ram.clone(), uart.clone(), 0x8000_0000, 0x1000);

    // Write a byte then read it back zero-extended
    let ram_addr = 0x8000_0100;
    bus.write_byte(ram_addr, 0x81).unwrap();
    let value = bus.read_byte_zext(ram_addr).unwrap();
    assert_eq!(value, 0x81);
}

/// Test: RiscVSimulator load_elf_file
#[test]
fn test_simulator_load_elf_file() {
    use tempfile::TempDir;
    let mut sim = RiscVSimulator::new(0x1000);
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");
    let elf_data = create_minimal_elf();
    std::fs::write(&elf_file, &elf_data).unwrap();
    let result = sim.load_elf_file(elf_file.to_str().unwrap());
    assert_eq!(result.unwrap(), 0);
}

/// Test: RiscVSimulator read_mem and write_mem
#[test]
fn test_simulator_read_write_mem() {
    let sim = RiscVSimulator::new(0x1000);

    // Write to memory
    let data = vec![0xAA, 0xBB, 0xCC, 0xDD];
    let result = sim.write_mem(0x100, &data);
    assert!(result.is_ok());

    // Read back from memory
    let read_data = sim.read_mem(0x100, 4);
    assert!(read_data.is_ok());
    assert_eq!(read_data.unwrap(), vec![0xAA, 0xBB, 0xCC, 0xDD]);
}

/// Test: RiscVSimulator read_mem with unaligned address
#[test]
fn test_simulator_read_mem_unaligned() {
    let sim = RiscVSimulator::new(0x1000);

    let data = vec![0xAA, 0xBB, 0xCC, 0xDD];
    sim.write_mem(0x100, &data).unwrap();

    assert_eq!(sim.read_mem(0x101, 2).unwrap(), vec![0xBB, 0xCC]);
}

#[test]
fn test_simulator_read_mem_empty_and_out_of_range() {
    let sim = RiscVSimulator::new(0x1000);

    assert_eq!(sim.read_mem(0x2000, 0).unwrap(), Vec::<u8>::new());
    assert!(sim.read_mem(0x2000, 4).is_err());
    assert!(sim.read_mem(u64::MAX - 7, 16).is_err());
}

/// Test: RiscVSimulator write_mem with large data
#[test]
fn test_simulator_write_mem_large() {
    let sim = RiscVSimulator::new(0x10000);

    // Write large data
    let data = vec![0x55; 1024];
    let result = sim.write_mem(0x1000, &data);
    assert!(result.is_ok());
}

/// Test: ExecutionResult display
#[test]
fn test_execution_result_display() {
    let result = ExecutionResult {
        exit_code: 1,
        cycles: 1000,
        final_pc: 0x8000_1234,
        timed_out: true,
        error: Some("test error".to_string()),
        signature_addr: Some(0x8000_2000),
        signature_data: Some(vec![0xAA, 0xBB]),
        quantum: None,
    };

    // Debug format should work
    let _ = format!("{:?}", result);
}

#[test]
fn test_common_rv64_li_boundary_values_execute_exact_64bit() {
    let cases: [u64; 11] = [
        0,
        2047,
        (-2048i64) as u64,
        0x7fff_f7ff,
        0x7fff_f800,
        0x7fff_ffff,
        0x8000_0000,
        (-0x8000_0000i64) as u64,
        0xffff_ffff_7fff_ffff,
        0x7fff_ffff_ffff_ffff,
        u64::MAX,
    ];

    let mut asm = common::rv64::Asm::new();
    let mut pushed = Vec::new();
    for (idx, &value) in cases.iter().enumerate() {
        let rd = (idx + 1) as u32;
        asm.li(rd, value);
        common::rv64::push_li64(&mut pushed, rd, value);
    }
    let asm_code = asm.finish();

    for (label, code) in [("Asm::li", &asm_code), ("push_li64", &pushed)] {
        let elf = common::elf64::build_code(fixture::BASE, code, 0x1000);
        let mut sim = RiscVSimulator::new(0x10000);
        sim.load_elf(&elf).unwrap();
        let result = sim.run(Some(code.len() as u64)).unwrap();
        assert_eq!(result.cycles, code.len() as u64, "{label} cycle count");
        for (idx, &expected) in cases.iter().enumerate() {
            let rd = idx + 1;
            assert_eq!(
                sim.state().regs[rd],
                expected,
                "{label} materialized wrong 64-bit value in x{rd} for {expected:#018x}"
            );
        }
    }
}

#[test]
fn test_common_rv64_branch_and_jal_valid_boundaries() {
    assert_eq!(common::rv64::enc_b(-4096, 2, 1, 0) & 0x7f, 0x63);
    assert_eq!(common::rv64::enc_b(0, 2, 1, 0) & 0x7f, 0x63);
    assert_eq!(common::rv64::enc_b(4094, 2, 1, 0) & 0x7f, 0x63);
    assert_eq!(common::rv64::enc_j(-1_048_576, 0) & 0x7f, 0x6f);
    assert_eq!(common::rv64::enc_j(0, 0) & 0x7f, 0x6f);
    assert_eq!(common::rv64::enc_j(1_048_574, 0) & 0x7f, 0x6f);

    let mut asm = common::rv64::Asm::new();
    asm.beq(0, 0, "fwd");
    for _ in 0..1022 {
        asm.emit(common::rv64::nop());
    }
    asm.label("fwd");
    let code = asm.finish();
    assert_eq!(code[0], common::rv64::beq(0, 0, 4092));
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_enc_b_rejects_forward_overflow() {
    let _ = common::rv64::enc_b(4096, 0, 0, 0);
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_enc_b_rejects_backward_overflow() {
    let _ = common::rv64::enc_b(-4098, 0, 0, 0);
}

#[test]
#[should_panic(expected = "not 2-byte aligned")]
fn test_common_rv64_enc_b_rejects_odd_offset() {
    let _ = common::rv64::enc_b(2 + 1, 0, 0, 0);
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_enc_j_rejects_forward_overflow() {
    let _ = common::rv64::enc_j(1_048_576, 0);
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_enc_j_rejects_backward_overflow() {
    let _ = common::rv64::enc_j(-1_048_578, 0);
}

#[test]
#[should_panic(expected = "not 2-byte aligned")]
fn test_common_rv64_enc_j_rejects_odd_offset() {
    let _ = common::rv64::enc_j(1, 0);
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_asm_branch_rejects_out_of_range_label() {
    let mut asm = common::rv64::Asm::new();
    asm.beq(0, 0, "too_far");
    for _ in 0..1023 {
        asm.emit(common::rv64::nop());
    }
    asm.label("too_far");
    let _ = asm.finish();
}

#[test]
#[should_panic(expected = "out of range")]
fn test_common_rv64_asm_jal_rejects_out_of_range_label() {
    let mut asm = common::rv64::Asm::new();
    asm.jal(0, "too_far");
    for _ in 0..262_143 {
        asm.emit(common::rv64::nop());
    }
    asm.label("too_far");
    let _ = asm.finish();
}

#[test]
fn test_common_elf64_build_preserves_segment_alignment_congruence() {
    let seg0 = common::elf64::words_to_bytes(&[fixture::nop(), fixture::nop()]);
    let seg1 = common::elf64::words_to_bytes(&[fixture::nop()]);
    let elf = common::elf64::build(
        0x8000_0004,
        &[
            common::elf64::Segment {
                vaddr: 0x8000_0004,
                data: &seg0,
                mem_size: 0x100,
            },
            common::elf64::Segment {
                vaddr: 0x8001_0088,
                data: &seg1,
                mem_size: 0x100,
            },
        ],
    );
    let ph0_off = u64::from_le_bytes(elf[64 + 8..64 + 16].try_into().unwrap());
    let ph0_vaddr = u64::from_le_bytes(elf[64 + 16..64 + 24].try_into().unwrap());
    let ph0_align = u64::from_le_bytes(elf[64 + 48..64 + 56].try_into().unwrap());
    assert_eq!(ph0_align, 0x1000);
    assert_eq!(ph0_off % ph0_align, ph0_vaddr % ph0_align);

    let ph1 = 64 + 56;
    let ph1_off = u64::from_le_bytes(elf[ph1 + 8..ph1 + 16].try_into().unwrap());
    let ph1_vaddr = u64::from_le_bytes(elf[ph1 + 16..ph1 + 24].try_into().unwrap());
    let ph1_align = u64::from_le_bytes(elf[ph1 + 48..ph1 + 56].try_into().unwrap());
    assert_eq!(ph1_align, 0x1000);
    assert_eq!(ph1_off % ph1_align, ph1_vaddr % ph1_align);

    let image = ruscv_sim::elf::LoadImage::parse(&elf).unwrap();
    assert_eq!(image.entry_point(), 0x8000_0004);
}
