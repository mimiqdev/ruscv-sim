//! Fast-path vs single-step semantic parity tests (dev-plan U2).
//!
//! Each test constructs a minimal valid RV64 ELF and runs it twice through the
//! public `load_and_run_with_isa` facade: once without commit logging (which
//! exercises the Phase 2 batched direct-RAM basic-block cache) and once with
//! `--log-commits` enabled (which forces the exact single-step path). Both runs
//! must agree on exit code, cycle count, final PC, timeout state, and error.

use ruscv_sim::executor::load_and_run_with_isa;
use ruscv_sim::machine::IsaProfile;
use tempfile::NamedTempFile;

const BASE: u64 = 0x8000_0000;
const TOHOST: u64 = 0x8000_2000;

/// Build a minimal valid RV64 ELF loaded at `BASE` with 64 KiB of RWX RAM.
fn build_elf_bytes(code: &[u8]) -> Vec<u8> {
    build_elf_at(BASE, BASE, 0x10000, code)
}

/// Build a minimal valid RV64 ELF with explicit load base, entry PC, and memsz.
fn build_elf_at(base: u64, entry: u64, memsz: u64, code: &[u8]) -> Vec<u8> {
    let mut ehdr = Vec::with_capacity(64);
    ehdr.extend_from_slice(b"\x7fELF\x02\x01\x01");
    ehdr.extend_from_slice(&[0u8; 9]);
    ehdr.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    ehdr.extend_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    ehdr.extend_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    ehdr.extend_from_slice(&entry.to_le_bytes()); // e_entry
    ehdr.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    ehdr.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    ehdr.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    ehdr.extend_from_slice(&64u16.to_le_bytes()); // e_ehsize
    ehdr.extend_from_slice(&56u16.to_le_bytes()); // e_phentsize
    ehdr.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    ehdr.extend_from_slice(&0u16.to_le_bytes()); // e_shentsize
    ehdr.extend_from_slice(&0u16.to_le_bytes()); // e_shnum
    ehdr.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx

    let mut phdr = Vec::with_capacity(56);
    phdr.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    phdr.extend_from_slice(&7u32.to_le_bytes()); // PF_R | PF_W | PF_X
    phdr.extend_from_slice(&0x1000u64.to_le_bytes()); // p_offset
    phdr.extend_from_slice(&base.to_le_bytes()); // p_vaddr
    phdr.extend_from_slice(&base.to_le_bytes()); // p_paddr
    phdr.extend_from_slice(&(code.len() as u64).to_le_bytes()); // p_filesz
    phdr.extend_from_slice(&memsz.to_le_bytes()); // p_memsz
    phdr.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align

    let mut elf = Vec::with_capacity(0x1000 + code.len());
    elf.extend_from_slice(&ehdr);
    elf.extend_from_slice(&phdr);
    elf.resize(0x1000, 0);
    elf.extend_from_slice(code);
    elf
}

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
    let u = (imm as u32) & 0xfff;
    let hi = (u >> 5) & 0x7f;
    let lo = u & 0x1f;
    (hi << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (lo << 7) | opcode
}

fn enc_b(off: i32, rs2: u32, rs1: u32, funct3: u32) -> u32 {
    let u = (off as u32) & 0x1fff;
    let b12 = (u >> 12) & 1;
    let b11 = (u >> 11) & 1;
    let b10_5 = (u >> 5) & 0x3f;
    let b4_1 = (u >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn enc_u(imm20: u32, rd: u32, opcode: u32) -> u32 {
    (imm20 << 12) | (rd << 7) | opcode
}

fn enc_j(off: i32, rd: u32) -> u32 {
    let u = (off as u32) & 0x1f_ffff;
    let b20 = (u >> 20) & 1;
    let b19_12 = (u >> 12) & 0xff;
    let b11 = (u >> 11) & 1;
    let b10_1 = (u >> 1) & 0x3ff;
    (b20 << 31) | (b10_1 << 21) | (b11 << 20) | (b19_12 << 12) | (rd << 7) | 0x6f
}

fn enc_csr(csr: u32, rs1: u32, funct3: u32, rd: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x73
}

/// Emit standard exit sequence writing `(1 << 63) | exit_code_reg` to `TOHOST`
/// (`BASE + 0x2000`), assuming `pc` is `cur_off` bytes from `BASE`.
fn emit_tohost_exit(words: &mut Vec<u32>, code_reg: u32) {
    let cur_off = (words.len() * 4) as i32;
    let delta = 0x2000 - cur_off;
    let hi = ((delta + 0x800) >> 12) as u32;
    let lo = delta - ((hi as i32) << 12);
    // x28 = TOHOST
    words.push(enc_u(hi, 28, 0x17)); // auipc x28, hi
    words.push(enc_i(lo, 28, 0, 28, 0x13)); // addi x28, x28, lo
                                            // x29 = (1 << 63) | code_reg
    words.push(enc_i(1, 0, 0, 29, 0x13)); // addi x29, x0, 1
    words.push(enc_i(63, 29, 1, 29, 0x13)); // slli x29, x29, 63
    words.push(enc_r(0, code_reg, 29, 6, 29, 0x33)); // or x29, x29, code_reg
    words.push(enc_s(0, 29, 28, 3, 0x23)); // sd x29, 0(x28)
}

fn assert_parity_tohost(
    elf: &[u8],
    isa: IsaProfile,
    tohost: u64,
    max_cycles: u64,
    expected_exit: Option<u32>,
) {
    let log_file = NamedTempFile::new().expect("temp commit log");
    let fast = load_and_run_with_isa(elf, Some(max_cycles), Some(tohost), None, false, isa)
        .expect("fast-path execution succeeded");
    let slow = load_and_run_with_isa(
        elf,
        Some(max_cycles),
        Some(tohost),
        Some(log_file.path()),
        false,
        isa,
    )
    .expect("single-step execution succeeded");

    assert_eq!(fast.exit_code, slow.exit_code, "exit_code mismatch");
    assert_eq!(fast.cycles, slow.cycles, "cycle count mismatch");
    assert_eq!(fast.final_pc, slow.final_pc, "final_pc mismatch");
    assert_eq!(fast.timed_out, slow.timed_out, "timed_out mismatch");
    assert_eq!(fast.error, slow.error, "error mismatch");
    if let Some(code) = expected_exit {
        assert_eq!(fast.exit_code, code, "unexpected exit code");
        assert!(!fast.timed_out, "unexpected timeout");
    }
}

fn assert_parity(elf: &[u8], isa: IsaProfile, max_cycles: u64, expected_exit: Option<u32>) {
    assert_parity_tohost(elf, isa, TOHOST, max_cycles, expected_exit);
}

#[test]
fn fast_path_matches_single_step_on_rv64im_alu_and_memory_loop() {
    let mut w = vec![
        // x10 = BASE + 0x1000 (scratch RAM)
        enc_u(1, 10, 0x17),        // auipc x10, 1
        enc_i(200, 0, 0, 5, 0x13), // addi x5, x0, 200 (loop counter)
        enc_i(7, 0, 0, 6, 0x13),   // addi x6, x0, 7 (accumulator)
        // loop at index 3 (offset 12):
        enc_r(0x01, 5, 6, 0, 7, 0x33), // mul x7, x6, x5
        enc_i(13, 7, 4, 7, 0x13),      // xori x7, x7, 13
        enc_r(0x01, 5, 7, 7, 8, 0x33), // remu x8, x7, x5
        enc_r(0x00, 8, 6, 0, 6, 0x3b), // addw x6, x6, x8
        enc_s(0, 6, 10, 3, 0x23),      // sd x6, 0(x10)
        enc_i(0, 10, 2, 9, 0x03),      // lw x9, 0(x10)
        enc_r(0x00, 9, 6, 4, 6, 0x33), // xor x6, x6, x9
        enc_i(-1, 5, 0, 5, 0x13),      // addi x5, x5, -1
        enc_b(-32, 0, 5, 1),           // bne x5, x0, -32 -> index 3
        // Exit with (x6 & 0x7f) so exit_code encodes the computed checksum!
        enc_i(0x7f, 6, 7, 11, 0x13), // andi x11, x6, 0x7f
    ];
    emit_tohost_exit(&mut w, 11);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    for isa in [IsaProfile::Rv64imafdc, IsaProfile::Rv64ima] {
        assert_parity(&elf, isa, 50_000, None);
    }
}

#[test]
fn fast_path_invalidates_cached_block_on_self_modifying_code() {
    // Call a helper at BASE + 0x40 via `jal` so `FastBlockCache` caches a
    // block tagged specifically at `BASE + 0x40`. Then overwrite `BASE + 0x40`
    // (`addi x11, x11, 10` -> `addi x11, x11, 55`) and call `BASE + 0x40`
    // again. Without code-page invalidation, the second call hits the stale
    // cached entry and exits with 20 instead of 65.
    let patched_insn = enc_i(55, 11, 0, 11, 0x13);
    let upper = ((patched_insn.wrapping_add(0x800)) >> 12) & 0xfffff;
    let lower = (patched_insn as i32) - ((upper as i32) << 12);

    let mut w = vec![
        enc_u(0, 10, 0x17),            // 0x00: auipc x10, 0 -> BASE
        enc_i(0, 0, 0, 11, 0x13),      // 0x04: addi x11, x0, 0
        enc_j(0x38, 1), // 0x08: jal x1, +0x38 -> BASE + 0x40 (caches tag BASE + 0x40)
        enc_u(upper, 13, 0x37), // 0x0c: lui x13, upper
        enc_i(lower, 13, 0, 13, 0x13), // 0x10: addi x13, x13, lower
        enc_s(0x40, 13, 10, 2, 0x23), // 0x14: sw x13, 0x40(x10) (patches cached block!)
        enc_j(0x28, 1), // 0x18: jal x1, +0x28 -> BASE + 0x40 (revisits cached tag!)
    ];
    emit_tohost_exit(&mut w, 11); // 0x1c..0x34
    while w.len() * 4 < 0x40 {
        w.push(0x0000_0013);
    }
    // 0x40: helper block (tag_pc = BASE + 0x40)
    w.push(enc_i(10, 11, 0, 11, 0x13)); // 0x40: addi x11, x11, 10 (patched to +55)
    w.push(enc_i(0, 1, 0, 0, 0x67)); // 0x44: jalr x0, 0(x1)

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 10_000, Some(65));
}

#[test]
fn fast_path_honors_exact_clint_timer_interrupt_boundary() {
    // Install trap handler at offset 0x40 (BASE + 0x40), set mtimecmp = 40,
    // enable MTIE (bit 7) and MIE (bit 3), then spin in a tight ALU loop.
    // `mtime` reaches 40 after the 15th `addi x5, x5, 1`, so the handler exits
    // with 15.
    let mut w = vec![
        enc_u(0, 10, 0x17),           // 0x00: auipc x10, 0
        enc_i(0x40, 10, 0, 10, 0x13), // 0x04: addi x10, x10, 0x40
        enc_csr(0x305, 10, 1, 0),     // 0x08: csrw mtvec, x10
        enc_u(0x02004, 11, 0x37),     // 0x0c: lui x11, 0x02004
        enc_i(40, 0, 0, 12, 0x13),    // 0x10: addi x12, x0, 40
        enc_s(0, 12, 11, 3, 0x23),    // 0x14: sd x12, 0(x11)
        enc_i(128, 0, 0, 12, 0x13),   // 0x18: MTIE = 1 << 7
        enc_csr(0x304, 12, 2, 0),     // 0x1c: csrs mie, x12
        enc_i(8, 0, 0, 12, 0x13),     // 0x20: MIE = 1 << 3
        enc_csr(0x300, 12, 2, 0),     // 0x24: csrs mstatus, x12
        enc_i(0, 0, 0, 5, 0x13),      // 0x28: addi x5, x0, 0
        enc_i(1, 5, 0, 5, 0x13),      // 0x2c: addi x5, x5, 1
        enc_j(-4, 0),                 // 0x30: jal x0, -4
    ];
    while w.len() * 4 < 0x40 {
        w.push(0x0000_0013); // nop
    }
    // 0x40: trap handler exits with x5
    emit_tohost_exit(&mut w, 5);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 1_000, Some(15));
}

#[test]
fn fast_path_preserves_lr_sc_invalidation_on_overlapping_store() {
    let mut w = vec![
        // x10 = BASE + 0x1000
        enc_u(1, 10, 0x17),        // auipc x10, 1
        enc_i(123, 0, 0, 6, 0x13), // addi x6, x0, 123
        enc_s(0, 6, 10, 3, 0x23),  // sd x6, 0(x10)
        // LR.D x7, (x10): funct5=0b00010, aq=0, rl=0
        enc_r(0x08, 0, 10, 3, 7, 0x2f),
        // Fast-path instructions including an overlapping store to 0(x10):
        enc_i(456, 0, 0, 8, 0x13), // addi x8, x0, 456
        enc_s(0, 8, 10, 3, 0x23),  // sd x8, 0(x10)
        // SC.D x9, x6, (x10): funct5=0b00011, must FAIL (x9 == 1)!
        enc_r(0x0c, 6, 10, 3, 9, 0x2f),
    ];
    // Exit with x9 (must be 1)
    emit_tohost_exit(&mut w, 9);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 1_000, Some(1));
}

#[test]
fn fast_path_handles_mid_block_misaligned_trap_and_compressed_instructions() {
    // Mix 16-bit compressed instructions (c.li a0, 7; c.addi a0, 5) followed by
    // a misaligned 32-bit LD that traps to a handler exiting with a0 + 10 = 22.
    let mut code = Vec::new();
    // 0x00: auipc x10, 0 (4B)
    code.extend_from_slice(&enc_u(0, 10, 0x17).to_le_bytes());
    // 0x04: addi x10, x10, 0x20 (4B) -> handler at 0x20
    code.extend_from_slice(&enc_i(0x20, 10, 0, 10, 0x13).to_le_bytes());
    // 0x08: csrw mtvec, x10 (4B)
    code.extend_from_slice(&enc_csr(0x305, 10, 1, 0).to_le_bytes());
    // 0x0c: c.li x11, 7 (2B): funct3=010, imm[5]=0, rd=11, imm[4:0]=7, op=01
    let c_li_x11_7: u16 = (0b010 << 13) | (11 << 7) | (7 << 2) | 0b01;
    code.extend_from_slice(&c_li_x11_7.to_le_bytes());
    // 0x0e: c.addi x11, 5 (2B): funct3=000, imm[5]=0, rd=11, imm[4:0]=5, op=01
    let c_addi_x11_5: u16 = (11 << 7) | (5 << 2) | 0b01;
    code.extend_from_slice(&c_addi_x11_5.to_le_bytes());
    // 0x10: ld x12, 1(x10) (4B) -> misaligned LoadAddressMisaligned trap!
    code.extend_from_slice(&enc_i(1, 10, 3, 12, 0x03).to_le_bytes());
    code.resize(0x20, 0);
    // 0x20: trap handler: addi x11, x11, 10; exit with x11 (== 22)
    let mut handler = Vec::new();
    handler.push(enc_i(10, 11, 0, 11, 0x13));
    // Manually emit tohost exit relative to 0x20 + 4 = 0x24:
    let cur_off = 0x24i32;
    let delta = 0x2000 - cur_off;
    let hi = ((delta + 0x800) >> 12) as u32;
    let lo = delta - ((hi as i32) << 12);
    handler.push(enc_u(hi, 28, 0x17));
    handler.push(enc_i(lo, 28, 0, 28, 0x13));
    handler.push(enc_i(1, 0, 0, 29, 0x13));
    handler.push(enc_i(63, 29, 1, 29, 0x13));
    handler.push(enc_r(0, 11, 29, 6, 29, 0x33));
    handler.push(enc_s(0, 29, 28, 3, 0x23));
    code.extend_from_slice(&words_to_bytes(&handler));

    let elf = build_elf_bytes(&code);
    assert_parity(&elf, IsaProfile::Rv64imafdc, 1_000, Some(22));
}

#[test]
fn fast_path_matches_single_step_on_exact_budget_timeout() {
    let w = [
        enc_i(1, 5, 0, 5, 0x13),    // addi x5, x5, 1
        enc_r(0, 5, 6, 0, 6, 0x33), // add x6, x6, x5
        enc_r(0, 6, 7, 4, 7, 0x33), // xor x7, x7, x6
        enc_j(-12, 0),              // jal x0, -12
    ];
    let elf = build_elf_bytes(&words_to_bytes(&w));
    // Test budget ending mid-block (not a multiple of 4 and > 4096 batch cap).
    for budget in [1, 3, 7, 4095, 4096, 4097, 10_003] {
        assert_parity(&elf, IsaProfile::Rv64imafdc, budget, None);
    }
}

#[test]
fn fast_path_rejects_misaligned_ram_storage_offset_on_fetch() {
    // Regression: place a VALID fast instruction right at each misaligned
    // storage offset (offset 2 under rv64ima with base=0x8000_0002; offset 1
    // under rv64imafdc with base=0x8000_0001). Without the storage-offset
    // alignment guard in `build_block`, fast-path would retire the instruction
    // and advance PC past entry instead of trapping to `mtvec == 0`.
    let mut code_ima = vec![0u8; 2];
    code_ima.extend_from_slice(&enc_i(1, 5, 0, 5, 0x13).to_le_bytes()); // offset 2: addi x5, x5, 1
    let elf_ima = build_elf_at(0x8000_0002, 0x8000_0004, 0x1000, &code_ima);
    let fast_ima = load_and_run_with_isa(
        &elf_ima,
        Some(1),
        Some(0x8000_0800),
        None,
        false,
        IsaProfile::Rv64ima,
    )
    .expect("rv64ima run");
    assert_eq!(
        fast_ima.final_pc, 0,
        "misaligned storage fetch must trap to mtvec"
    );
    assert_parity_tohost(&elf_ima, IsaProfile::Rv64ima, 0x8000_0800, 1, None);

    let mut code_imafdc = vec![0u8; 1];
    let c_addi_x5_1: u16 = (5 << 7) | (1 << 2) | 0b01; // valid compressed c.addi x5, 1
    code_imafdc.extend_from_slice(&c_addi_x5_1.to_le_bytes()); // offset 1
    let elf_imafdc = build_elf_at(0x8000_0001, 0x8000_0002, 0x1000, &code_imafdc);
    let fast_imafdc = load_and_run_with_isa(
        &elf_imafdc,
        Some(1),
        Some(0x8000_0800),
        None,
        false,
        IsaProfile::Rv64imafdc,
    )
    .expect("rv64imafdc run");
    assert_eq!(
        fast_imafdc.final_pc, 0,
        "odd storage fetch must trap to mtvec"
    );
    assert_parity_tohost(&elf_imafdc, IsaProfile::Rv64imafdc, 0x8000_0800, 1, None);
}

#[test]
fn fast_path_preserves_mcycle_and_minstret_parity() {
    // Run a 50-iteration fast-batch loop, then read both `mcycle` and
    // `minstret`. With zero traps, `mcycle` at the first CSR read must equal
    // 101 (1 + 50*2) and `minstret` at the second CSR read must equal 102.
    // Branch to a distinct failure exit code (999) unless `mcycle == 101`,
    // then exit with the observed `minstret` (102), so neither counter can
    // cancel out of the assertion.
    let mut w = vec![
        enc_i(50, 0, 0, 5, 0x13),  // 0x00: addi x5, x0, 50   (1)
        enc_i(-1, 5, 0, 5, 0x13),  // 0x04: addi x5, x5, -1   (50x)
        enc_b(-4, 0, 5, 1),        // 0x08: bne x5, x0, -4    (50x)
        enc_csr(0xb00, 0, 2, 6),   // 0x0c: csrr x6, mcycle   -> must be 101
        enc_csr(0xb02, 0, 2, 7),   // 0x10: csrr x7, minstret -> must be 102
        enc_i(101, 0, 0, 8, 0x13), // 0x14: addi x8, x0, 101
        enc_b(8, 8, 6, 0),         // 0x18: beq x6, x8, +8    (skip failure)
        enc_i(999, 0, 0, 7, 0x13), // 0x1c: addi x7, x0, 999  (distinct failure)
    ];
    emit_tohost_exit(&mut w, 7);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 1_000, Some(102));
}

#[test]
fn fast_path_preserves_sv39_translation_transition_parity() {
    // M-mode fast path populates an Sv39 root page table at BASE + 0x3000 with
    // two 1 GiB leaf gigapages:
    //   - VPN[2]=2 (VA 0x8000_0000) -> PA 0x8000_0000 (identity for code/RAM)
    //   - VPN[2]=1 (VA 0x4000_0000) -> PA 0x8000_0000 (aliased data view)
    // M-mode stores 42 at PA 0x8000_1000, enables Sv39, drops to S-mode via
    // `mret`, loads 42 from VA 0x4000_1000 (proving Sv39 actually ran instead
    // of bare fast-path!), adds 7 (=49), `ecall`s back to M-mode, adds 1 (=50)
    // in M-mode fast-path, and exits via tohost.
    let mut w = vec![
        // x10 = BASE (0x8000_0000)
        enc_u(0, 10, 0x17), // 0x00: auipc x10, 0
        // Store 42 at PA BASE + 0x1000
        enc_u(1, 11, 0x17),         // 0x04: auipc x11, 1 -> BASE + 0x1004
        enc_i(-4, 11, 0, 11, 0x13), // 0x08: addi x11, x11, -4 -> BASE + 0x1000
        enc_i(42, 0, 0, 12, 0x13),  // 0x0c: addi x12, x0, 42
        enc_s(0, 12, 11, 3, 0x23),  // 0x10: sd x12, 0(x11)
        // Build gigapage PTE = ((0x8000_0000 >> 12) << 10) | 0xCF = 0x2000_00CF
        enc_u(0x20000, 13, 0x37), // 0x14: lui x13, 0x20000 -> 0x2000_0000
        enc_i(0xcf, 13, 6, 13, 0x13), // 0x18: ori x13, x13, 0xcf
        // x14 = BASE + 0x3000 (root page table)
        enc_u(3, 14, 0x17),            // 0x1c: auipc x14, 3 -> BASE + 0x301c
        enc_i(-0x1c, 14, 0, 14, 0x13), // 0x20: addi x14, x14, -0x1c -> BASE + 0x3000
        enc_s(8, 13, 14, 3, 0x23),     // 0x24: sd x13, 8(x14)  (VPN[2]=1 -> PA 0x8000_0000)
        enc_s(16, 13, 14, 3, 0x23),    // 0x28: sd x13, 16(x14) (VPN[2]=2 -> PA 0x8000_0000)
        // satp = (8 << 60) | (x14 >> 12)
        enc_i(12, 14, 5, 15, 0x13),    // 0x2c: srli x15, x14, 12
        enc_i(8, 0, 0, 16, 0x13),      // 0x30: addi x16, x0, 8
        enc_i(60, 16, 1, 16, 0x13),    // 0x34: slli x16, x16, 60
        enc_r(0, 16, 15, 6, 15, 0x33), // 0x38: or x15, x15, x16
        enc_csr(0x180, 15, 1, 0),      // 0x3c: csrw satp, x15
        // mtvec = BASE + 0x80
        enc_i(0x80, 10, 0, 17, 0x13), // 0x40: addi x17, x10, 0x80
        enc_csr(0x305, 17, 1, 0),     // 0x44: csrw mtvec, x17
        // mepc = BASE + 0x60
        enc_i(0x60, 10, 0, 17, 0x13), // 0x48: addi x17, x10, 0x60
        enc_csr(0x341, 17, 1, 0),     // 0x4c: csrw mepc, x17
        // mstatus.MPP = Supervisor (1 << 11 = 0x800)
        enc_u(1, 17, 0x37),        // 0x50: lui x17, 1 (0x1000)
        enc_i(1, 17, 5, 17, 0x13), // 0x54: srli x17, x17, 1 (0x800)
        enc_csr(0x300, 17, 1, 0),  // 0x58: csrw mstatus, x17
        0x3020_0073,               // 0x5c: mret -> enters S-mode at BASE + 0x60!
        // 0x60 (S-mode, Sv39 active): load VA 0x4000_1000 -> PA 0x8000_1000 (42)
        enc_u(0x40001, 18, 0x37),  // 0x60: lui x18, 0x40001 -> 0x4000_1000
        enc_i(0, 18, 3, 19, 0x03), // 0x64: ld x19, 0(x18) -> reads 42 via Sv39!
        enc_i(7, 19, 0, 19, 0x13), // 0x68: addi x19, x19, 7 -> 49
        0x0000_0073,               // 0x6c: ecall -> traps to M-mode handler at BASE + 0x80
    ];
    while w.len() * 4 < 0x80 {
        w.push(0x0000_0013);
    }
    // 0x80 (M-mode): add 1 (=50) and exit
    w.push(enc_i(1, 19, 0, 19, 0x13));
    emit_tohost_exit(&mut w, 19);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 10_000, Some(50));
}

#[test]
fn fast_path_keeps_batching_with_non_command_tohost_value() {
    // Store a non-command non-zero value (0x1234) into `tohost`, run a loop,
    // verify `tohost` was left untouched (not cleared), then write exit code 77.
    let mut w = vec![
        enc_u(2, 10, 0x17),               // 0x00: auipc x10, 2 -> TOHOST
        enc_u(1, 11, 0x37),               // 0x04: lui x11, 1 (0x1000)
        enc_i(0x234, 11, 0, 11, 0x13),    // 0x08: addi x11, x11, 0x234 -> 0x1234
        enc_s(0, 11, 10, 3, 0x23),        // 0x0c: sd x11, 0(x10) (non-command tohost)
        enc_i(100, 0, 0, 5, 0x13),        // 0x10: addi x5, x0, 100
        enc_i(-1, 5, 0, 5, 0x13),         // 0x14: addi x5, x5, -1
        enc_b(-4, 0, 5, 1),               // 0x18: bne x5, x0, -4
        enc_i(0, 10, 3, 12, 0x03),        // 0x1c: ld x12, 0(x10) -> must still be 0x1234
        enc_r(0x20, 11, 12, 0, 12, 0x33), // 0x20: sub x12, x12, x11 -> 0
        enc_i(77, 12, 0, 12, 0x13),       // 0x24: addi x12, x12, 77 -> 77
    ];
    emit_tohost_exit(&mut w, 12);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 5_000, Some(77));
}

#[test]
fn fast_path_does_not_wrap_address_zero_into_high_address_ram() {
    // Regression: when an ELF's segment is at high_base = 0xFFFF_FFFF_FFFF_8000
    // (memsz = 0x4000, valid in u64), LoadImage backs it with the 64 KiB
    // minimum RAM allocation (`ram_size = 0x10000`). A load from address 0
    // would wrap `0u64.wrapping_sub(high_base)` to `0x8000 < ram_size`, so
    // `checked_sub` and non-wrapping bounds are required to raise LoadAccessFault.
    let high_base: u64 = 0xFFFF_FFFF_FFFF_8000;
    let high_tohost: u64 = high_base + 0x2000;
    let mut w = vec![
        enc_u(0, 10, 0x17),           // 0x00: auipc x10, 0 -> high_base
        enc_i(0x40, 10, 0, 10, 0x13), // 0x04: addi x10, x10, 0x40 (trap handler)
        enc_csr(0x305, 10, 1, 0),     // 0x08: csrw mtvec, x10
        enc_i(0, 0, 3, 11, 0x03),     // 0x0c: ld x11, 0(x0) -> must fault!
        enc_i(99, 0, 0, 12, 0x13),    // 0x10: unreachable fallback exit code 99
    ];
    emit_tohost_exit(&mut w, 12);
    while w.len() * 4 < 0x40 {
        w.push(0x0000_0013);
    }
    // 0x40: trap handler reads mcause (must be 5 = LoadAccessFault) and exits with it!
    w.push(enc_csr(0x342, 0, 2, 13)); // csrr x13, mcause
    emit_tohost_exit(&mut w, 13);

    let elf = build_elf_at(high_base, high_base, 0x4000, &words_to_bytes(&w));
    assert_parity_tohost(&elf, IsaProfile::Rv64imafdc, high_tohost, 1_000, Some(5));
}
