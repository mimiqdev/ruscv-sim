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

    // Overcommit-sized 4 GiB span fails deterministically before allocation.
    let mut four_gib = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(&mut four_gib, 0x100, 0x1000, 0, 4 * 1024 * 1024 * 1024);
    four_gib.resize(0x100, 0);
    assert!(matches!(
        load_elf_file(&four_gib),
        Err(ElfError::MemoryAllocationFailed)
    ));

    // Truncated ELF with large p_memsz fails file-backing check before allocating RAM.
    let mut truncated_large = minimal_rv64_elf(64, 56, 1, 0, 0, 0, 0);
    push_pt_load(
        &mut truncated_large,
        0x100,
        0x8000_0000,
        0x100,
        4 * 1024 * 1024 * 1024,
    );
    truncated_large.resize(0x120, 0);
    assert!(matches!(
        load_elf_file(&truncated_large),
        Err(ElfError::SegmentOutOfBounds)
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
fn test_inconsistent_header_descriptors_and_stripped_elf() {
    use ruscv_sim::elf::{ElfError, ElfLoader};
    use std::io::Cursor;

    for bad_ph in [
        minimal_rv64_elf(0, 56, 1, 0, 0, 0, 0),
        minimal_rv64_elf(64, 56, 0, 0, 0, 0, 0),
        minimal_rv64_elf(64, 56, 0xFFFF, 0, 0, 0, 0),
    ] {
        assert!(matches!(
            ElfLoader::load(&mut Cursor::new(&bad_ph)),
            Err(ElfError::InvalidPhOffset)
        ));
    }

    for bad_sh in [
        minimal_rv64_elf(0, 0, 0, 0, 0, 1, 0),
        minimal_rv64_elf(0, 0, 0, 0, 0, 0, 1),
        minimal_rv64_elf(0, 0, 0, 64, 64, 0, 0),
        minimal_rv64_elf(0, 0, 0, 64, 64, 0xFF00, 0),
        minimal_rv64_elf(0, 0, 0, 64, 64, 2, 0xFFFF),
    ] {
        assert!(matches!(
            ElfLoader::load(&mut Cursor::new(&bad_sh)),
            Err(ElfError::InvalidShOffset)
        ));
    }

    let bad_stripped_shent = minimal_rv64_elf(0, 0, 0, 0, 16, 0, 0);
    assert!(matches!(
        ElfLoader::load(&mut Cursor::new(&bad_stripped_shent)),
        Err(ElfError::InvalidShEntrySize)
    ));

    // Valid stripped ELF (all section-header fields zero) still loads.
    let stripped = minimal_rv64_elf(0, 0, 0, 0, 0, 0, 0);
    let loader = ElfLoader::load(&mut Cursor::new(&stripped)).unwrap();
    assert!(loader.load_segments().is_empty());
    assert!(loader.tohost_addr().is_none());
}

#[test]
fn test_overlapping_pt_load_headers_share_single_backing() {
    use ruscv_sim::elf::LoadImage;

    let mut elf = minimal_rv64_elf(64, 56, 3, 0, 0, 0, 0);
    // Three PT_LOAD segments sharing [0x100..0x200] sum to 0x300 > data.len() (0x200).
    push_pt_load(&mut elf, 0x100, 0x8000_0000, 0x100, 0x100);
    push_pt_load(&mut elf, 0x100, 0x8000_1000, 0x100, 0x100);
    push_pt_load(&mut elf, 0x100, 0x8000_2000, 0x100, 0x100);
    elf.resize(0x200, 0xAB);

    let image = LoadImage::parse(&elf).expect("overlapping PT_LOAD segments should load");
    let segs = image.segments();
    assert_eq!(segs.len(), 3);
    let expected = vec![0xABu8; 0x100];
    for seg in segs {
        assert_eq!(&*seg.file_bytes, expected.as_slice());
    }
    assert_eq!(segs[0].file_bytes.as_ptr(), segs[1].file_bytes.as_ptr());
    assert_eq!(segs[0].file_bytes.as_ptr(), segs[2].file_bytes.as_ptr());
}

#[cfg(unix)]
#[test]
fn test_disjoint_pt_load_headers_with_large_gap_pack_only_coalesced_bytes() {
    use ruscv_sim::elf::LoadImage;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::io::AsRawFd;

    struct SparseMmap {
        ptr: *mut libc::c_void,
        len: usize,
    }
    impl SparseMmap {
        fn new(file: &std::fs::File, len: usize) -> Self {
            // SAFETY: `file` is open for reading and `len` is the file size.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED, "mmap failed");
            Self { ptr, len }
        }
        fn as_slice(&self) -> &[u8] {
            // SAFETY: `ptr` is valid and immutable for `len` bytes until `Drop`.
            unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
        }
    }
    impl Drop for SparseMmap {
        fn drop(&mut self) {
            // SAFETY: `ptr` and `len` came from a successful `libc::mmap` call.
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }

    const OFF0: u64 = 0x1000;
    const OFF1: u64 = 0x1020; // overlaps OFF0..OFF0+0x40
    const OFF2: u64 = 0x1000_0000; // 256 MiB sparse file gap
    const SEG_LEN: usize = 0x40;
    const FILE_LEN: u64 = OFF2 + SEG_LEN as u64;

    let mut header = minimal_rv64_elf(64, 56, 4, 0, 0, 0, 0);
    // Out-of-order file offsets + partial overlap + empty filesz BSS segment.
    push_pt_load(
        &mut header,
        OFF2,
        0x8000_2000,
        SEG_LEN as u64,
        SEG_LEN as u64,
    );
    push_pt_load(
        &mut header,
        OFF0,
        0x8000_0000,
        SEG_LEN as u64,
        SEG_LEN as u64,
    );
    push_pt_load(
        &mut header,
        OFF1,
        0x8000_1000,
        SEG_LEN as u64,
        SEG_LEN as u64,
    );
    push_pt_load(&mut header, 0, 0x8000_3000, 0, 0x20);

    let mut seg01 = [0u8; 0x60];
    for (i, b) in seg01.iter_mut().enumerate() {
        *b = (0x10 + i) as u8;
    }
    let mut seg2 = [0u8; SEG_LEN];
    for (i, b) in seg2.iter_mut().enumerate() {
        *b = (0xA0 + i) as u8;
    }

    let mut file = tempfile::tempfile().expect("tempfile");
    file.set_len(FILE_LEN).expect("set_len sparse file");
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&header).unwrap();
    file.seek(SeekFrom::Start(OFF0)).unwrap();
    file.write_all(&seg01).unwrap();
    file.seek(SeekFrom::Start(OFF2)).unwrap();
    file.write_all(&seg2).unwrap();
    file.flush().unwrap();

    let mapping = SparseMmap::new(&file, FILE_LEN as usize);
    let image = LoadImage::parse(mapping.as_slice())
        .expect("sparse disjoint PT_LOAD segments should pack cleanly");
    let segs = image.segments();
    assert_eq!(segs.len(), 4);

    // Loader order is preserved and every segment holds its exact bytes.
    assert_eq!(&*segs[0].file_bytes, &seg2);
    assert_eq!(&*segs[1].file_bytes, &seg01[0..SEG_LEN]);
    assert_eq!(&*segs[2].file_bytes, &seg01[0x20..0x60]);
    assert!(segs[3].file_bytes.is_empty());
    assert_eq!(segs[3].zero_fill, 0x20);

    // Coalesced intervals [0x1000..0x1060) and [0x1000_0000..0x1000_0040)
    // must be packed contiguously with zero gap bytes in one allocation.
    let base_ptr = segs[1].file_bytes.as_ptr() as usize;
    assert_eq!(
        segs[2].file_bytes.as_ptr() as usize,
        base_ptr + 0x20,
        "overlapping segments must share their overlapping bytes"
    );
    assert_eq!(
        segs[0].file_bytes.as_ptr() as usize,
        base_ptr + seg01.len(),
        "disjoint segment must be packed directly after the coalesced interval without the 256 MiB gap"
    );
}

#[test]
fn test_unterminated_strtab_and_shstrtab_names_are_ignored() {
    use ruscv_sim::elf::ElfLoader;
    use std::io::Cursor;

    let build = |shstrtab: &[u8], strtab: &[u8], shstr_name: u32| {
        let shstr_off = 0x100usize;
        let str_off = 0x140usize;
        let sym_off = 0x180usize;
        let shoff = 0x200usize;
        let mut elf = minimal_rv64_elf(0, 0, 0, shoff as u64, 64, 5, 4);
        elf.resize(shoff + 5 * 64, 0);
        elf[shstr_off..shstr_off + shstrtab.len()].copy_from_slice(shstrtab);
        elf[str_off..str_off + strtab.len()].copy_from_slice(strtab);

        // Symbol 1: name offset 1, defined, value 0x8000_2000.
        let s1 = sym_off + 24;
        elf[s1..s1 + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[s1 + 6..s1 + 8].copy_from_slice(&1u16.to_le_bytes());
        elf[s1 + 8..s1 + 16].copy_from_slice(&0x8000_2000u64.to_le_bytes());

        let write_sh = |buf: &mut [u8],
                        idx: usize,
                        name: u32,
                        sh_type: u32,
                        addr: u64,
                        off: u64,
                        size: u64| {
            let o = shoff + idx * 64;
            buf[o..o + 4].copy_from_slice(&name.to_le_bytes());
            buf[o + 4..o + 8].copy_from_slice(&sh_type.to_le_bytes());
            buf[o + 16..o + 24].copy_from_slice(&addr.to_le_bytes());
            buf[o + 24..o + 32].copy_from_slice(&off.to_le_bytes());
            buf[o + 32..o + 40].copy_from_slice(&size.to_le_bytes());
        };
        write_sh(&mut elf, 1, shstr_name, 1, 0x8000_1000, 0, 8); // .tohost candidate
        write_sh(&mut elf, 2, 1, 2, 0, sym_off as u64, 2 * 24); // .symtab
        write_sh(&mut elf, 3, 9, 3, 0, str_off as u64, strtab.len() as u64); // .strtab
        write_sh(
            &mut elf,
            4,
            17,
            3,
            0,
            shstr_off as u64,
            shstrtab.len() as u64,
        ); // .shstrtab
        elf
    };

    // Unterminated `.strtab` ending in `tohost` must not resolve.
    let unterminated_str = build(b"\0.symtab\0.strtab\0.shstrtab\0", b"\0tohost", 0);
    let loader = ElfLoader::load(&mut Cursor::new(&unterminated_str)).unwrap();
    assert_eq!(loader.tohost_addr(), None);

    // Unterminated `.shstrtab` ending in `.tohost` must not resolve.
    let unterminated_shstr = build(b"\0.tohost", b"\0", 1);
    let loader = ElfLoader::load(&mut Cursor::new(&unterminated_shstr)).unwrap();
    assert_eq!(loader.tohost_addr(), None);

    // Control with trailing NUL resolves normally.
    let terminated = build(b"\0.symtab\0.strtab\0.shstrtab\0", b"\0tohost\0", 0);
    let loader = ElfLoader::load(&mut Cursor::new(&terminated)).unwrap();
    assert_eq!(loader.tohost_addr(), Some(0x8000_2000));
}

#[test]
fn test_huge_sparse_strtab_resolves_without_allocating_table_and_skips_xindex() {
    use ruscv_sim::elf::{ElfError, ElfLoader};
    use std::io::{self, Read, Seek, SeekFrom};

    struct SparseReader {
        base: Vec<u8>,
        virtual_len: u64,
        pos: u64,
    }
    impl Read for SparseReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.virtual_len {
                return Ok(0);
            }
            let avail = (self.virtual_len - self.pos).min(buf.len() as u64) as usize;
            for (i, dst) in buf[..avail].iter_mut().enumerate() {
                let idx = self.pos + i as u64;
                *dst = self.base.get(idx as usize).copied().unwrap_or(0);
            }
            self.pos += avail as u64;
            Ok(avail)
        }
    }
    impl Seek for SparseReader {
        fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
            let next = match style {
                SeekFrom::Start(off) => Some(off),
                SeekFrom::End(off) => self.virtual_len.checked_add_signed(off),
                SeekFrom::Current(off) => self.pos.checked_add_signed(off),
            }
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?;
            self.pos = next;
            Ok(next)
        }
    }

    let build_elf = |sym_entsize: u64, tohost_shndx: u16| {
        let shstrtab = b"\0.symtab\0.strtab\0.shstrtab\0";
        let strtab = b"\0tohost\0";
        let shstrtab_off = 0x100usize;
        let strtab_off = 0x140usize;
        let symtab_off = 0x180usize;
        let shoff = 0x200usize;
        let mut base = minimal_rv64_elf(0, 0, 0, shoff as u64, 64, 4, 3);
        base.resize(shoff + 4 * 64, 0);
        base[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(shstrtab);
        base[strtab_off..strtab_off + strtab.len()].copy_from_slice(strtab);

        // Symbol 0: STN_UNDEF; Symbol 1: tohost with SHN_XINDEX (skipped); Symbol 2: valid tohost.
        let write_sym = |buf: &mut [u8], idx: usize, name: u32, shndx: u16, val: u64| {
            let o = symtab_off + idx * 24;
            buf[o..o + 4].copy_from_slice(&name.to_le_bytes());
            buf[o + 6..o + 8].copy_from_slice(&shndx.to_le_bytes());
            buf[o + 8..o + 16].copy_from_slice(&val.to_le_bytes());
        };
        write_sym(&mut base, 1, 1, tohost_shndx, 0xDEAD_BEEF);
        write_sym(&mut base, 2, 1, 1, 0x8000_2000);

        let write_sh = |buf: &mut [u8],
                        idx: usize,
                        name: u32,
                        sh_type: u32,
                        off: u64,
                        size: u64,
                        entsize: u64| {
            let o = shoff + idx * 64;
            buf[o..o + 4].copy_from_slice(&name.to_le_bytes());
            buf[o + 4..o + 8].copy_from_slice(&sh_type.to_le_bytes());
            buf[o + 24..o + 32].copy_from_slice(&off.to_le_bytes());
            buf[o + 32..o + 40].copy_from_slice(&size.to_le_bytes());
            buf[o + 56..o + 64].copy_from_slice(&entsize.to_le_bytes());
        };
        let huge = 4 * 1024 * 1024 * 1024u64;
        write_sh(&mut base, 1, 1, 2, symtab_off as u64, 3 * 24, sym_entsize);
        write_sh(&mut base, 2, 9, 3, strtab_off as u64, huge, 0);
        write_sh(&mut base, 3, 17, 3, shstrtab_off as u64, huge, 0);
        base
    };

    let mut sparse = SparseReader {
        base: build_elf(24, 0xFFFF),
        virtual_len: 1u64 << 40,
        pos: 0,
    };
    let loader = ElfLoader::load(&mut sparse).unwrap();
    // SHN_XINDEX symbol 1 (0xDEAD_BEEF) must be skipped in favor of symbol 2.
    assert_eq!(loader.tohost_addr(), Some(0x8000_2000));

    let mut bad_entsize = SparseReader {
        base: build_elf(8, 1),
        virtual_len: 1u64 << 40,
        pos: 0,
    };
    assert!(matches!(
        ElfLoader::load(&mut bad_entsize),
        Err(ElfError::InvalidShEntrySize)
    ));
}

#[test]
fn test_load_into_memory_partial_io_preserves_caller_buffer() {
    use ruscv_sim::elf::{ElfError, ElfLoader};
    use std::io::{self, Cursor, Read, Seek, SeekFrom};

    struct PartialFailReader {
        prefix: Vec<u8>,
        pos: usize,
        fail_after: usize,
    }
    impl Read for PartialFailReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos >= self.fail_after {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "injected partial read failure",
                ));
            }
            let n = (self.fail_after - self.pos)
                .min(buf.len())
                .min(self.prefix.len().saturating_sub(self.pos));
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl Seek for PartialFailReader {
        fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
            let next = match style {
                SeekFrom::Start(off) => off as isize,
                SeekFrom::End(off) => self.prefix.len() as isize + off as isize,
                SeekFrom::Current(off) => self.pos as isize + off as isize,
            };
            if next < 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
            }
            self.pos = next as usize;
            Ok(self.pos as u64)
        }
    }

    // Two disjoint PT_LOAD segments: segment 0 (with BSS tail) reads completely,
    // segment 1 returns a partial prefix then errors. Neither segment may mutate `mem`.
    let mut elf = minimal_rv64_elf(64, 56, 2, 0, 0, 0, 0);
    push_pt_load(&mut elf, 0x100, 0x8000_0000, 0x40, 0x80);
    push_pt_load(&mut elf, 0x200, 0x8000_0100, 0x40, 0x40);
    elf.resize(0x200, 0x5A);
    elf.resize(0x240, 0x7E);
    let loader = ElfLoader::load(&mut Cursor::new(&elf)).unwrap();

    let mut mem = vec![0xCCu8; 0x200];
    let mut reader = PartialFailReader {
        prefix: elf,
        pos: 0,
        fail_after: 0x210, // segment 0 finishes; segment 1 fails after 0x10 bytes
    };
    assert!(matches!(
        loader.load_into_memory(&mut reader, &mut mem),
        Err(ElfError::IoError(_))
    ));
    assert!(
        mem.iter().all(|&b| b == 0xCC),
        "caller memory must remain untouched across all segments on partial I/O failure"
    );
}

#[test]
fn test_empty_segment_does_not_inflate_footprint_or_fail_load() {
    use ruscv_sim::elf::{load_elf_file, ElfLoader, LoadImage};
    use std::io::Cursor;

    let mut elf = minimal_rv64_elf(64, 56, 2, 0, 0, 0, 0);
    push_pt_load(&mut elf, 0x100, 0x8000_0000, 0, 0);
    push_pt_load(&mut elf, 0x100, 0x8000_1000, 0x100, 0x100);
    elf.resize(0x200, 0x33);

    let loader = ElfLoader::load(&mut Cursor::new(&elf)).unwrap();
    assert_eq!(loader.memory_footprint(), (0x8000_1000, 0x8000_1100));

    let loaded = load_elf_file(&elf).unwrap();
    assert_eq!(loaded.base_addr, 0x8000_1000);
    assert_eq!(loaded.memory[0], 0x33);

    let image = LoadImage::parse(&elf).unwrap();
    assert_eq!(image.base_addr(), 0x8000_1000);
    assert_eq!(image.segments().len(), 1);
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
