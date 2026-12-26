//! RISC-V ELF Loader Integration Tests
//!
//! Tests the ELF loader and executor with real RISC-V programs.
//! These tests validate the core ELF loading functionality.

use ruscv_sim::executor::{load_and_run, ExecutionResult, RiscVSimulator};

/// Test basic ELF loading with empty data
#[test]
fn test_elf_loading() {
    // Test loading a minimal ELF
    let result = load_and_run(&[], Some(100), None, None, false);
    assert!(result.is_err(), "Empty ELF should fail to load");
}

/// Test simulator creation
#[test]
fn test_simulator_creation() {
    let sim = RiscVSimulator::new(0x10000);
    assert_eq!(sim.state().pc, 0);
    assert_eq!(sim.state().regs[0], 0);
}

/// Test load_and_run with no ELF
#[test]
fn test_load_and_run_empty() {
    let result = load_and_run(&[], Some(100), None, None, false);
    assert!(result.is_err());
}

/// Test simulator load with invalid ELF
#[test]
fn test_simulator_with_invalid_elf() {
    let invalid_elf = vec![0u8; 64]; // Too small, no ELF header
    let mut sim = RiscVSimulator::new(0x20000);

    let result = sim.load_elf(&invalid_elf);
    assert!(result.is_err());
}

/// Test execution result defaults
#[test]
fn test_execution_result_defaults() {
    let result = ExecutionResult::default();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.cycles, 0);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
}

/// Test simulator set methods
#[test]
fn test_simulator_setters() {
    let mut sim = RiscVSimulator::new(0x10000);

    sim.set_max_cycles(1000);
    sim.set_tohost(0x9000_0000);
}

/// Test memory read/write via simulator
#[test]
fn test_simulator_memory_access() {
    let sim = RiscVSimulator::new(0x10000);

    // Write and read back
    sim.write_mem(0x100, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap();

    let data = sim.read_mem(0x100, 4).unwrap();
    assert_eq!(data, vec![0xDE, 0xAD, 0xBE, 0xEF]);
}

/// Test step functionality
#[test]
fn test_simulator_step() {
    let mut sim = RiscVSimulator::new(0x10000);

    // Step should not panic
    let result = sim.step();
    // May fail due to no program loaded, but shouldn't panic
    assert!(result.is_ok() || result.is_err());
}

/// Test simulator state access
#[test]
fn test_simulator_state_access() {
    let sim = RiscVSimulator::new(0x10000);

    let state = sim.state();
    assert_eq!(state.pc, 0);
    assert_eq!(state.regs[0], 0);
    assert_eq!(state.regs[1], 0);
}

/// Test load_and_run with timeout (no valid ELF)
#[test]
fn test_load_and_run_no_elf() {
    let result = load_and_run(&[0x7f, 0x45, 0x4c, 0x46], Some(100), None, None, false);
    // Should fail because ELF is incomplete
    assert!(result.is_err());
}

/// Test simulator memory size limits
#[test]
fn test_simulator_memory_limits() {
    // Very small memory
    let sim = RiscVSimulator::new(0x100);
    assert_eq!(sim.memory().lock().unwrap().size(), 0x100);

    // Larger memory
    let sim = RiscVSimulator::new(0x10000);
    assert_eq!(sim.memory().lock().unwrap().size(), 0x10000);
}

/// Test that simulator can handle large memory
#[test]
fn test_simulator_large_memory() {
    let sim = RiscVSimulator::new(0x100000); // 1MB

    // Should not crash with large memory
    assert!(sim.memory().lock().unwrap().size() >= 0x100000);
}

/// Test execution result with error
#[test]
fn test_execution_result_error() {
    let result = ExecutionResult {
        exit_code: 1,
        cycles: 100,
        final_pc: 0x8000_0000,
        timed_out: false,
        error: Some("Test error".to_string()),
        signature_addr: None,
        signature_data: None,
        quantum: None,
    };

    assert_eq!(result.exit_code, 1);
    assert_eq!(result.cycles, 100);
    assert!(result.error.is_some());
    assert_eq!(result.error.unwrap(), "Test error");
}

/// Test execution result with timeout
#[test]
fn test_execution_result_timeout() {
    let result = ExecutionResult {
        exit_code: 1,
        cycles: 1000000,
        final_pc: 0x8000_1234,
        timed_out: true,
        error: Some("Timeout".to_string()),
        signature_addr: None,
        signature_data: None,
        quantum: None,
    };

    assert!(result.timed_out);
    assert!(result.error.is_some());
}

/// Test signature info in execution result
#[test]
fn test_execution_result_signature() {
    let sig_data = vec![0xAA, 0xBB, 0xCC];

    let result = ExecutionResult {
        exit_code: 0,
        cycles: 50,
        final_pc: 0x8000_0000,
        timed_out: false,
        error: None,
        signature_addr: Some(0x8000_2000),
        signature_data: Some(sig_data.clone()),
        quantum: None,
    };

    assert!(result.signature_addr.is_some());
    assert_eq!(result.signature_addr.unwrap(), 0x8000_2000);
    assert!(result.signature_data.is_some());
    assert_eq!(result.signature_data.unwrap(), sig_data);
}

fn minimal_rv64_elf(
    e_phoff: u64,
    e_phentsize: u16,
    e_phnum: u16,
    e_shoff: u64,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
) -> Vec<u8> {
    let mut elf = vec![0u8; 64];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    elf[24..32].copy_from_slice(&0x8000_0000u64.to_le_bytes()); // e_entry
    elf[32..40].copy_from_slice(&e_phoff.to_le_bytes());
    elf[40..48].copy_from_slice(&e_shoff.to_le_bytes());
    elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    elf[54..56].copy_from_slice(&e_phentsize.to_le_bytes());
    elf[56..58].copy_from_slice(&e_phnum.to_le_bytes());
    elf[58..60].copy_from_slice(&e_shentsize.to_le_bytes());
    elf[60..62].copy_from_slice(&e_shnum.to_le_bytes());
    elf[62..64].copy_from_slice(&e_shstrndx.to_le_bytes());
    elf
}

fn push_pt_load(elf: &mut Vec<u8>, p_offset: u64, p_vaddr: u64, p_filesz: u64, p_memsz: u64) {
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    elf.extend_from_slice(&p_offset.to_le_bytes());
    elf.extend_from_slice(&p_vaddr.to_le_bytes());
    elf.extend_from_slice(&p_vaddr.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&p_filesz.to_le_bytes());
    elf.extend_from_slice(&p_memsz.to_le_bytes());
    elf.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align
}

#[test]
fn test_crafted_short_shentsize_with_shstrndx_returns_err() {
    use ruscv_sim::elf::{load_elf_file, ElfError, ElfLoader, LoadImage};
    use std::io::Cursor;

    let mut elf = minimal_rv64_elf(0, 0, 0, 64, 16, 2, 1);
    elf.resize(64 + 2 * 16, 0);

    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&elf)),
        Err(ElfError::InvalidShEntrySize)
    ));
    assert!(matches!(
        LoadImage::parse(&elf),
        Err(ElfError::InvalidShEntrySize)
    ));
    assert!(matches!(
        load_elf_file(&elf),
        Err(ElfError::InvalidShEntrySize)
    ));
}

#[test]
fn test_crafted_shoff_and_phoff_overflow_return_err() {
    use ruscv_sim::elf::{ElfError, ElfLoader};
    use std::io::Cursor;

    // e_shoff overflow with e_shstrndx != 0 (hits read_string_table)
    let shoff_with_strtab = minimal_rv64_elf(0, 0, 0, u64::MAX, 64, 1, 1);
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&shoff_with_strtab)),
        Err(ElfError::InvalidShOffset)
    ));

    // e_shoff overflow with e_shstrndx == 0 (hits find_special_sections)
    let shoff_no_strtab = minimal_rv64_elf(0, 0, 0, u64::MAX, 64, 1, 0);
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&shoff_no_strtab)),
        Err(ElfError::InvalidShOffset)
    ));

    // e_phoff overflow
    let phoff_overflow = minimal_rv64_elf(u64::MAX, 56, 1, 0, 0, 0, 0);
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&phoff_overflow)),
        Err(ElfError::InvalidPhOffset)
    ));

    // e_phentsize smaller than ELF64 Phdr (56 bytes)
    let mut short_phent = minimal_rv64_elf(64, 16, 1, 0, 0, 0, 0);
    short_phent.resize(64 + 16, 0);
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&short_phent)),
        Err(ElfError::InvalidPhEntrySize)
    ));
}

#[test]
fn test_crafted_shstrtab_and_symtab_offset_overflow_return_err() {
    use ruscv_sim::elf::{ElfError, ElfLoader};
    use std::io::Cursor;

    let mut shstrtab_overflow = minimal_rv64_elf(0, 0, 0, 64, 64, 2, 1);
    shstrtab_overflow.resize(64 + 2 * 64, 0);
    let sh1 = 64 + 64;
    shstrtab_overflow[sh1 + 24..sh1 + 32].copy_from_slice(&(u64::MAX - 4).to_le_bytes());
    shstrtab_overflow[sh1 + 32..sh1 + 40].copy_from_slice(&16u64.to_le_bytes());
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&shstrtab_overflow)),
        Err(ElfError::InvalidShOffset)
    ));

    // .symtab with overflowing sh_offset + sh_size
    let shstrtab = b"\0.symtab\0.strtab\0.shstrtab\0";
    let strtab_off = 64u64;
    let shoff = ((strtab_off + shstrtab.len() as u64 + 7) & !7) as usize;
    let mut sym_overflow = minimal_rv64_elf(0, 0, 0, shoff as u64, 64, 4, 3);
    sym_overflow.resize(shoff + 4 * 64, 0);
    sym_overflow[strtab_off as usize..strtab_off as usize + shstrtab.len()]
        .copy_from_slice(shstrtab);
    let write_sh = |buf: &mut [u8], idx: usize, name: u32, sh_type: u32, off: u64, size: u64| {
        let o = shoff + idx * 64;
        buf[o..o + 4].copy_from_slice(&name.to_le_bytes());
        buf[o + 4..o + 8].copy_from_slice(&sh_type.to_le_bytes());
        buf[o + 24..o + 32].copy_from_slice(&off.to_le_bytes());
        buf[o + 32..o + 40].copy_from_slice(&size.to_le_bytes());
    };
    write_sh(&mut sym_overflow, 1, 1, 2, u64::MAX - 8, 24); // .symtab overflows
    write_sh(
        &mut sym_overflow,
        2,
        9,
        3,
        strtab_off,
        shstrtab.len() as u64,
    ); // .strtab
    write_sh(
        &mut sym_overflow,
        3,
        17,
        3,
        strtab_off,
        shstrtab.len() as u64,
    ); // .shstrtab
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&sym_overflow)),
        Err(ElfError::InvalidShOffset)
    ));
}

#[test]
fn test_crafted_huge_segment_and_filesz_bounds_return_err() {
    use ruscv_sim::elf::{load_elf_file, ElfError, ElfLoader, LoadImage};
    use std::io::Cursor;

    // span = (1 << 63) + 1 overflows next_power_of_two()
    let mut span_overflow = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut span_overflow, 0x100, 0x1000, 0, (1u64 << 63) + 1);
    span_overflow.resize(0x100, 0);
    assert!(matches!(
        load_elf_file(&span_overflow),
        Err(ElfError::SegmentOutOfBounds)
    ));
    assert!(matches!(
        LoadImage::parse(&span_overflow),
        Err(ElfError::SegmentOutOfBounds)
    ));

    // span = (1 << 63) cannot be allocated
    let mut unallocatable = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut unallocatable, 0x100, 0x1000, 0, 1u64 << 63);
    unallocatable.resize(0x100, 0);
    assert!(matches!(
        load_elf_file(&unallocatable),
        Err(ElfError::MemoryAllocationFailed)
    ));

    // p_filesz > p_memsz
    let mut filesz_gt_memsz = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut filesz_gt_memsz, 0x100, 0x8000_0000, 0x20, 0x10);
    filesz_gt_memsz.resize(0x120, 0);
    assert!(matches!(
        load_elf_file(&filesz_gt_memsz),
        Err(ElfError::InvalidSegmentFileSize)
    ));
    assert!(matches!(
        LoadImage::parse(&filesz_gt_memsz),
        Err(ElfError::InvalidSegmentFileSize)
    ));

    // p_offset + p_filesz exceeds file_size
    let mut truncated = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut truncated, 0x100, 0x8000_0000, 0x100, 0x100);
    truncated.resize(0x120, 0);
    let loader = ElfLoader::load(&mut Cursor::new(&truncated)).unwrap();
    let mut mem = vec![0u8; 0x1000];
    assert!(matches!(
        loader.load_into_memory(&mut Cursor::new(&truncated), &mut mem),
        Err(ElfError::SegmentOutOfBounds)
    ));
}

#[test]
fn test_vaddr_to_offset_rejects_overflow_and_bss_tail() {
    use ruscv_sim::elf::{load_elf_file, vaddr_to_offset, ElfError, ElfLoader, LoadImage};
    use std::io::Cursor;

    // p_vaddr + p_memsz wraps u64
    let mut overflow_elf = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut overflow_elf, 0x100, u64::MAX - 0x10, 0x10, 0x20);
    overflow_elf.resize(0x110, 0);

    let loader = ElfLoader::load(&mut Cursor::new(&overflow_elf)).unwrap();
    assert_eq!(vaddr_to_offset(&loader, u64::MAX - 0x08), None);
    assert_eq!(vaddr_to_offset(&loader, u64::MAX), None);
    assert!(matches!(
        LoadImage::parse(&overflow_elf),
        Err(ElfError::SegmentOutOfBounds)
    ));
    assert!(matches!(
        load_elf_file(&overflow_elf),
        Err(ElfError::SegmentOutOfBounds)
    ));

    // File-backed region maps to offset; BSS tail (p_filesz..p_memsz) returns None.
    let mut bss_elf = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut bss_elf, 0x100, 0x8000_0000, 0x100, 0x200);
    bss_elf.resize(0x200, 0);

    let bss_loader = ElfLoader::load(&mut Cursor::new(&bss_elf)).unwrap();
    assert_eq!(vaddr_to_offset(&bss_loader, 0x8000_0000), Some(0x100));
    assert_eq!(vaddr_to_offset(&bss_loader, 0x8000_00ff), Some(0x1ff));
    assert_eq!(vaddr_to_offset(&bss_loader, 0x8000_0100), None);
    assert_eq!(vaddr_to_offset(&bss_loader, 0x8000_01ff), None);
}
