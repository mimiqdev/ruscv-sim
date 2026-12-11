//! Fast-path vs single-step semantic parity tests (dev-plan U2 / U3).
//!
//! Each test constructs a minimal valid RV64 ELF and runs it twice through the
//! public `load_and_run_with_isa` facade: once without commit logging (which
//! exercises the batched direct-RAM basic-block cache and Sv39 software TLB
//! fast path) and once with `--log-commits` enabled (which forces the exact
//! single-step path). Both runs must agree on exit code, cycle count, final PC,
//! timeout state, and error.

use ruscv_sim::csr::{mstatus, SATP_MODE_SV39};
use ruscv_sim::executor::load_and_run_with_isa;
use ruscv_sim::machine::IsaProfile;
use ruscv_sim::mmu::pte::flags;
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

/// Like `assert_parity`, but requires both fast and single-step runs to exit
/// cleanly without timing out or raising a simulator error when checking a
/// folded/non-trivial exit code, returning the agreed exit code.
fn assert_parity_exited(elf: &[u8], isa: IsaProfile, max_cycles: u64) -> u32 {
    let log_file = NamedTempFile::new().expect("temp commit log");
    let fast = load_and_run_with_isa(elf, Some(max_cycles), Some(TOHOST), None, false, isa)
        .expect("fast-path execution succeeded");
    let slow = load_and_run_with_isa(
        elf,
        Some(max_cycles),
        Some(TOHOST),
        Some(log_file.path()),
        false,
        isa,
    )
    .expect("single-step execution succeeded");

    assert!(!fast.timed_out, "fast-path timed out unexpectedly");
    assert!(fast.error.is_none(), "fast-path error: {:?}", fast.error);
    assert_eq!(fast.exit_code, slow.exit_code, "exit_code mismatch");
    assert_eq!(fast.cycles, slow.cycles, "cycle count mismatch");
    assert_eq!(fast.final_pc, slow.final_pc, "final_pc mismatch");
    assert_eq!(fast.timed_out, slow.timed_out, "timed_out mismatch");
    assert_eq!(fast.error, slow.error, "error mismatch");
    fast.exit_code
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

// ---------------------------------------------------------------------------
// U3 Sv39 paged fast-path parity suite
// ---------------------------------------------------------------------------

const SV39_RAM_SIZE: usize = 0x4_0000; // 256 KiB at BASE (0x8000_0000)

fn enc_sfence_vma(rs1: u32, rs2: u32) -> u32 {
    (0b000_1001u32 << 25) | (rs2 << 20) | (rs1 << 15) | 0x73
}

/// Emit instructions to materialize an arbitrary 64-bit immediate into `rd`.
fn emit_li64(w: &mut Vec<u32>, rd: u32, val: u64) {
    let lo32 = val as u32;
    let lo_sext = (lo32 as i32) as i64 as u64;
    if lo_sext == val {
        let upper = (lo32.wrapping_add(0x800) >> 12) & 0xfffff;
        let lower = (lo32 as i32) - ((upper as i32) << 12);
        w.push(enc_u(upper, rd, 0x37)); // lui rd, upper
        if lower != 0 {
            w.push(enc_i(lower, rd, 0, rd, 0x13)); // addi rd, rd, lower
        }
        return;
    }
    w.push(enc_i(((val >> 53) & 0x7ff) as i32, 0, 0, rd, 0x13));
    for shift in [42, 31, 20, 9] {
        w.push(enc_i(11, rd, 1, rd, 0x13)); // slli rd, rd, 11
        let chunk = ((val >> shift) & 0x7ff) as i32;
        if chunk != 0 {
            w.push(enc_i(chunk, rd, 6, rd, 0x13)); // ori rd, rd, chunk
        }
    }
    w.push(enc_i(9, rd, 1, rd, 0x13)); // slli rd, rd, 9
    let low9 = (val & 0x1ff) as i32;
    if low9 != 0 {
        w.push(enc_i(low9, rd, 6, rd, 0x13)); // ori rd, rd, low9
    }
}

/// Emit `tohost` exit storing `(1 << 63) | regs[code_reg]` to absolute address `tohost_addr`
/// (which may be a physical address in M-mode or a virtual alias in S/U-mode).
fn emit_tohost_exit_addr(w: &mut Vec<u32>, tohost_addr: u64, code_reg: u32) {
    emit_li64(w, 28, tohost_addr);
    w.push(enc_i(1, 0, 0, 29, 0x13)); // addi x29, x0, 1
    w.push(enc_i(63, 29, 1, 29, 0x13)); // slli x29, x29, 63
    w.push(enc_r(0, code_reg, 29, 6, 29, 0x33)); // or x29, x29, code_reg
    w.push(enc_s(0, 29, 28, 3, 0x23)); // sd x29, 0(x28)
}

/// Emit M-mode bootstrap: set `mtvec`, `satp`, `mepc`, `mstatus`, and `mret`.
fn emit_m_to_mode(w: &mut Vec<u32>, root_ppn: u64, entry_va: u64, mtvec_pa: u64, mstatus_val: u64) {
    emit_li64(w, 30, mtvec_pa);
    w.push(enc_csr(0x305, 30, 1, 0)); // csrw mtvec, x30
    emit_li64(w, 30, (SATP_MODE_SV39 << 60) | root_ppn);
    w.push(enc_csr(0x180, 30, 1, 0)); // csrw satp, x30
    emit_li64(w, 30, entry_va);
    w.push(enc_csr(0x341, 30, 1, 0)); // csrw mepc, x30
    emit_li64(w, 30, mstatus_val);
    w.push(enc_csr(0x300, 30, 1, 0)); // csrw mstatus, x30
    w.push(0x3020_0073); // mret
}

struct Sv39Image {
    ram: Vec<u8>,
}

impl Sv39Image {
    fn new() -> Self {
        Self {
            ram: vec![0u8; SV39_RAM_SIZE],
        }
    }

    fn write_u64(&mut self, pa: u64, val: u64) {
        let off = (pa - BASE) as usize;
        self.ram[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn write_bytes(&mut self, pa: u64, bytes: &[u8]) {
        let off = (pa - BASE) as usize;
        self.ram[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn write_words(&mut self, pa: u64, words: &[u32]) {
        self.write_bytes(pa, &words_to_bytes(words));
    }

    fn map_4k(
        &mut self,
        root_pa: u64,
        mid_pa: u64,
        leaf_pa: u64,
        va: u64,
        pa: u64,
        perm: u64,
    ) -> u64 {
        let vpn = [(va >> 12) & 0x1ff, (va >> 21) & 0x1ff, (va >> 30) & 0x1ff];
        self.write_u64(root_pa + vpn[2] * 8, ((mid_pa >> 12) << 10) | flags::V);
        self.write_u64(mid_pa + vpn[1] * 8, ((leaf_pa >> 12) << 10) | flags::V);
        let leaf_pte_pa = leaf_pa + vpn[0] * 8;
        self.write_u64(leaf_pte_pa, ((pa >> 12) << 10) | perm | flags::V);
        leaf_pte_pa
    }

    fn map_2m(&mut self, root_pa: u64, mid_pa: u64, va: u64, pa: u64, perm: u64) {
        let vpn2 = (va >> 30) & 0x1ff;
        let vpn1 = (va >> 21) & 0x1ff;
        self.write_u64(root_pa + vpn2 * 8, ((mid_pa >> 12) << 10) | flags::V);
        self.write_u64(mid_pa + vpn1 * 8, ((pa >> 12) << 10) | perm | flags::V);
    }

    fn map_1g(&mut self, root_pa: u64, va: u64, pa: u64, perm: u64) {
        let vpn2 = (va >> 30) & 0x1ff;
        self.write_u64(root_pa + vpn2 * 8, ((pa >> 12) << 10) | perm | flags::V);
    }

    fn build_elf(&self) -> Vec<u8> {
        build_elf_at(BASE, BASE, SV39_RAM_SIZE as u64, &self.ram)
    }
}

#[test]
fn fast_path_sv39_smode_and_umode_loops_parity() {
    // Runs a >5,000-instruction Sv39 loop (crossing the 4096 batch cap so
    // `tlb_advance_ram_write_gen` preserves the TLB across consecutive batches)
    // in both S-mode and U-mode, exercising ALU, MUL/REM, LD/SD/LW/SW/LH/SH/LB/SB,
    // and compressed instructions.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const DATA_PA: u64 = BASE + 0x2_1000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const DATA_VA: u64 = 0x2_0000;

    for (is_user, isa) in [
        (false, IsaProfile::Rv64imafdc),
        (false, IsaProfile::Rv64ima),
        (true, IsaProfile::Rv64imafdc),
        (true, IsaProfile::Rv64ima),
    ] {
        let mut img = Sv39Image::new();
        let u_bit = if is_user { flags::U } else { 0 };
        img.map_4k(
            ROOT_PA,
            MID_PA,
            LEAF_PA,
            CODE_VA,
            CODE_PA,
            flags::R | flags::X | flags::A | u_bit,
        );
        img.map_4k(
            ROOT_PA,
            MID_PA,
            LEAF_PA,
            DATA_VA,
            DATA_PA,
            flags::R | flags::W | flags::A | flags::D | u_bit,
        );

        let mut boot = Vec::new();
        let mpp = if is_user {
            0
        } else {
            1u64 << mstatus::MPP_SHIFT
        };
        emit_m_to_mode(&mut boot, ROOT_PA >> 12, CODE_VA, MTVEC_PA, mpp);
        img.write_words(BASE, &boot);

        // M-mode trap handler exits with x11 (the loop checksum).
        let mut handler = Vec::new();
        emit_tohost_exit_addr(&mut handler, TOHOST, 11);
        img.write_words(MTVEC_PA, &handler);

        // 450 iterations × 14 instructions = 6,300 instructions (> 4096 batch cap).
        let mut w = Vec::new();
        emit_li64(&mut w, 10, DATA_VA);
        w.push(enc_i(450, 0, 0, 5, 0x13)); // addi x5, x0, 450
        w.push(enc_i(17, 0, 0, 6, 0x13)); // addi x6, x0, 17
        let loop_idx = w.len();
        w.push(enc_r(0x01, 5, 6, 0, 7, 0x33)); // mul x7, x6, x5
        w.push(enc_i(29, 7, 4, 7, 0x13)); // xori x7, x7, 29
        w.push(enc_s(0, 7, 10, 3, 0x23)); // sd x7, 0(x10)
        w.push(enc_s(8, 7, 10, 2, 0x23)); // sw x7, 8(x10)
        w.push(enc_s(12, 7, 10, 1, 0x23)); // sh x7, 12(x10)
        w.push(enc_s(14, 7, 10, 0, 0x23)); // sb x7, 14(x10)
        w.push(enc_i(0, 10, 3, 8, 0x03)); // ld x8, 0(x10)
        w.push(enc_i(8, 10, 6, 9, 0x03)); // lwu x9, 8(x10)
        w.push(enc_i(12, 10, 5, 12, 0x03)); // lhu x12, 12(x10)
        w.push(enc_i(14, 10, 4, 13, 0x03)); // lbu x13, 14(x10)
        w.push(enc_r(0x00, 8, 6, 4, 6, 0x33)); // xor x6, x6, x8
        w.push(enc_r(0x00, 9, 6, 0, 6, 0x33)); // add x6, x6, x9
        w.push(enc_r(0x00, 12, 6, 4, 6, 0x33)); // xor x6, x6, x12
        w.push(enc_r(0x00, 13, 6, 0, 6, 0x33)); // add x6, x6, x13
        w.push(enc_i(-1, 5, 0, 5, 0x13)); // addi x5, x5, -1
        let back = -(((w.len() - loop_idx) * 4) as i32);
        w.push(enc_b(back, 0, 5, 1)); // bne x5, x0, loop
        w.push(enc_i(0x7f, 6, 7, 11, 0x13)); // andi x11, x6, 0x7f
        w.push(0x0000_0073); // ecall -> M-mode exit
        img.write_words(CODE_PA, &w);

        assert_parity(&img.build_elf(), isa, 50_000, None);
    }
}

#[test]
fn fast_path_sv39_superpages_4k_2m_1g_parity() {
    // Exercises 4 KiB page + 2 MiB megapage (crossing two 4 KiB pages for both
    // instruction fetch and data!) + 1 GiB gigapage in S-mode fast batches.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;

    // 4 KiB entry page at VA 0x1_0000 -> PA BASE + 0x2_0000
    const ENTRY_VA: u64 = 0x1_0000;
    const ENTRY_PA: u64 = BASE + 0x2_0000;
    // 2 MiB megapage at VA 0x0020_0000 -> PA BASE (0x8000_0000 is 2 MiB & 1 GiB aligned)
    const MEGA_VA: u64 = 0x0020_0000;
    const MEGA_CODE_OFF_A: u64 = 0x2_2000;
    const MEGA_CODE_OFF_B: u64 = 0x2_3000;
    const MEGA_DATA_OFF_A: u64 = 0x2_4000;
    const MEGA_DATA_OFF_B: u64 = 0x2_5000;
    // 1 GiB gigapage at VA 0x4000_0000 -> PA BASE
    const GIGA_VA: u64 = 0x4000_0000;
    const GIGA_DATA_OFF: u64 = 0x2_6000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        ENTRY_VA,
        ENTRY_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_2m(
        ROOT_PA,
        MID_PA,
        MEGA_VA,
        BASE,
        flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    img.map_1g(
        ROOT_PA,
        GIGA_VA,
        BASE,
        flags::R | flags::W | flags::A | flags::D,
    );

    img.write_u64(BASE + MEGA_DATA_OFF_A, 11);
    img.write_u64(BASE + MEGA_DATA_OFF_B, 22);
    img.write_u64(BASE + GIGA_DATA_OFF, 33);

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        ENTRY_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut handler = Vec::new();
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    img.write_words(MTVEC_PA, &handler);

    // 4 KiB entry page: jumps into 2 MiB megapage sub-page A.
    let mut entry = Vec::new();
    emit_li64(&mut entry, 10, MEGA_VA + MEGA_CODE_OFF_A);
    entry.push(enc_i(0, 10, 0, 0, 0x67)); // jalr x0, 0(x10)
    img.write_words(ENTRY_PA, &entry);

    // 2 MiB sub-page A: loops reading MEGA_DATA_OFF_A & MEGA_DATA_OFF_B, then
    // jumps to 2 MiB sub-page B (distinct 4 KiB page inside same 2 MiB mapping).
    let mut sub_a = Vec::new();
    emit_li64(&mut sub_a, 12, MEGA_VA + MEGA_DATA_OFF_A);
    emit_li64(&mut sub_a, 13, MEGA_VA + MEGA_DATA_OFF_B);
    sub_a.push(enc_i(50, 0, 0, 5, 0x13)); // 50 iterations
    sub_a.push(enc_i(0, 0, 0, 11, 0x13)); // x11 = 0
    let lp = sub_a.len();
    sub_a.push(enc_i(0, 12, 3, 6, 0x03)); // ld x6, 0(x12) (11)
    sub_a.push(enc_i(0, 13, 3, 7, 0x03)); // ld x7, 0(x13) (22)
    sub_a.push(enc_r(0, 6, 11, 0, 11, 0x33)); // add x11, x11, x6
    sub_a.push(enc_r(0, 7, 11, 0, 11, 0x33)); // add x11, x11, x7
    sub_a.push(enc_i(-1, 5, 0, 5, 0x13));
    let back = -(((sub_a.len() - lp) * 4) as i32);
    sub_a.push(enc_b(back, 0, 5, 1));
    emit_li64(&mut sub_a, 10, MEGA_VA + MEGA_CODE_OFF_B);
    sub_a.push(enc_i(0, 10, 0, 0, 0x67));
    img.write_words(BASE + MEGA_CODE_OFF_A, &sub_a);

    // 2 MiB sub-page B: reads 1 GiB gigapage data, stores back, adds to x11, ecall.
    let mut sub_b = Vec::new();
    emit_li64(&mut sub_b, 14, GIGA_VA + GIGA_DATA_OFF);
    sub_b.push(enc_i(0, 14, 3, 8, 0x03)); // ld x8, 0(x14) (33)
    sub_b.push(enc_r(0, 8, 11, 0, 11, 0x33)); // x11 = 50*(11+22) + 33 = 1683
    sub_b.push(enc_s(8, 11, 14, 3, 0x23)); // sd x11, 8(x14)
    sub_b.push(enc_i(8, 14, 3, 11, 0x03)); // ld x11, 8(x14)
    sub_b.push(enc_i(0xff, 11, 7, 11, 0x13)); // andi x11, x11, 0xff -> 1683 & 0xff = 147
    sub_b.push(0x0000_0073); // ecall
    img.write_words(BASE + MEGA_CODE_OFF_B, &sub_b);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 20_000, Some(147));
}

#[test]
fn fast_path_sv39_mmode_mprv_parity() {
    // M-mode with `satp = Sv39` and `MPRV=1, MPP=S` (and then `MPP=U`):
    // instruction fetch is untranslated M-mode while loads/stores translate via
    // Sv39 inside fast batches.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const S_DATA_PA: u64 = BASE + 0x2_1000;
    const U_DATA_PA: u64 = BASE + 0x2_2000;
    const S_DATA_VA: u64 = 0x3_0000;
    const U_DATA_VA: u64 = 0x4_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        S_DATA_VA,
        S_DATA_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        U_DATA_VA,
        U_DATA_PA,
        flags::R | flags::W | flags::U | flags::A | flags::D,
    );
    img.write_u64(S_DATA_PA, 10);
    img.write_u64(U_DATA_PA, 20);

    let mut w = Vec::new();
    // Enable Sv39 in satp (stays in M-mode!).
    emit_li64(&mut w, 10, (SATP_MODE_SV39 << 60) | (ROOT_PA >> 12));
    w.push(enc_csr(0x180, 10, 1, 0)); // csrw satp, x10

    // Set MPRV=1, MPP=S (1 << 11)
    emit_li64(&mut w, 10, mstatus::MPRV | (1u64 << mstatus::MPP_SHIFT));
    w.push(enc_csr(0x300, 10, 1, 0)); // csrw mstatus, x10

    // 100-iteration M-mode MPRV=S loop: load/add/store via S_DATA_VA -> S_DATA_PA.
    emit_li64(&mut w, 12, S_DATA_VA);
    w.push(enc_i(100, 0, 0, 5, 0x13));
    let lp1 = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03)); // ld x6, 0(x12)
    w.push(enc_i(1, 6, 0, 6, 0x13)); // addi x6, x6, 1
    w.push(enc_s(0, 6, 12, 3, 0x23)); // sd x6, 0(x12)
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    let back1 = -(((w.len() - lp1) * 4) as i32);
    w.push(enc_b(back1, 0, 5, 1)); // S_DATA_PA becomes 110

    // Switch to MPRV=1, MPP=U (0 << 11): 50-iteration loop on U_DATA_VA -> U_DATA_PA.
    emit_li64(&mut w, 10, mstatus::MPRV);
    w.push(enc_csr(0x300, 10, 1, 0));
    emit_li64(&mut w, 13, U_DATA_VA);
    w.push(enc_i(50, 0, 0, 5, 0x13));
    let lp2 = w.len();
    w.push(enc_i(0, 13, 3, 7, 0x03)); // ld x7, 0(x13)
    w.push(enc_i(2, 7, 0, 7, 0x13)); // addi x7, x7, 2
    w.push(enc_s(0, 7, 13, 3, 0x23)); // sd x7, 0(x13)
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    let back2 = -(((w.len() - lp2) * 4) as i32);
    w.push(enc_b(back2, 0, 5, 1)); // U_DATA_PA becomes 120

    // Clear MPRV -> verify raw physical reads from S_DATA_PA (110) + U_DATA_PA (120) = 230.
    w.push(enc_csr(0x300, 0, 1, 0)); // csrw mstatus, x0
    emit_li64(&mut w, 14, S_DATA_PA);
    emit_li64(&mut w, 15, U_DATA_PA);
    w.push(enc_i(0, 14, 3, 8, 0x03)); // 110
    w.push(enc_i(0, 15, 3, 9, 0x03)); // 120
    w.push(enc_r(0, 9, 8, 0, 11, 0x33)); // x11 = 230
    emit_tohost_exit_addr(&mut w, TOHOST, 11);
    img.write_words(BASE, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(230));
}

#[test]
fn fast_path_sv39_sum_and_mxr_parity() {
    // S-mode exercises:
    // 1) SUM=1 loop reading/writing U=1 page -> succeeds
    // 2) SUM=0 load of U=1 page -> traps with LoadPageFault (13); M-mode handler
    //    records mcause and skips faulting insn (`mepc += 4`)
    // 3) MXR=1 loop reading X=1,R=0 page -> succeeds
    // 4) MXR=0 load of X=1,R=0 page -> traps with LoadPageFault (13); handler skips
    // Exits with (sum_val + mxr_val + fault_count) = (45 + 33 + 2) = 80.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const USER_PA: u64 = BASE + 0x2_1000;
    const XONLY_PA: u64 = BASE + 0x2_2000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const USER_VA: u64 = 0x2_0000;
    const XONLY_VA: u64 = 0x3_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        USER_VA,
        USER_PA,
        flags::R | flags::W | flags::U | flags::A | flags::D,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        XONLY_VA,
        XONLY_PA,
        flags::X | flags::A,
    );
    img.write_u64(USER_PA, 25);
    img.write_u64(XONLY_PA, 33);

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    // M-mode trap handler:
    //   if mcause == 9 (S-mode ecall) -> exit with x11
    //   if mcause == 13 (LoadPageFault) -> x21 += 1; mepc += 4; mret
    //   else -> exit with 200 + mcause
    let mut h = vec![
        enc_csr(0x342, 0, 2, 22),    // 0x00: csrr x22, mcause
        enc_i(13, 0, 0, 23, 0x13),   // 0x04: addi x23, x0, 13
        enc_b(24, 23, 22, 1),        // 0x08: bne x22, x23, +24 -> 0x20 (check ecall)
        enc_i(1, 21, 0, 21, 0x13),   // 0x0c: x21 += 1
        enc_csr(0x341, 0, 2, 24),    // 0x10: csrr x24, mepc
        enc_i(4, 24, 0, 24, 0x13),   // 0x14: mepc += 4
        enc_csr(0x341, 24, 1, 0),    // 0x18: csrw mepc, x24
        0x3020_0073,                 // 0x1c: mret
        enc_i(9, 0, 0, 23, 0x13),    // 0x20: addi x23, x0, 9 (Supervisor ECALL)
        enc_b(8, 23, 22, 0),         // 0x24: beq x22, x23, +8 (exit x11)
        enc_i(200, 22, 0, 11, 0x13), // 0x28: failure: x11 = 200 + mcause
    ];
    emit_tohost_exit_addr(&mut h, TOHOST, 11);
    img.write_words(MTVEC_PA, &h);

    let mut w = Vec::new();
    emit_li64(&mut w, 12, USER_VA);
    emit_li64(&mut w, 13, XONLY_VA);
    emit_li64(&mut w, 14, mstatus::SUM);
    emit_li64(&mut w, 15, mstatus::MXR);
    w.push(enc_i(0, 0, 0, 21, 0x13)); // fault_count = 0

    // 1) Enable SUM, loop 20x incrementing *USER_VA (25 -> 45).
    w.push(enc_csr(0x100, 14, 2, 0)); // csrs sstatus, SUM
    w.push(enc_i(20, 0, 0, 5, 0x13));
    let lp1 = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03));
    w.push(enc_i(1, 6, 0, 6, 0x13));
    w.push(enc_s(0, 6, 12, 3, 0x23));
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    let back1 = -(((w.len() - lp1) * 4) as i32);
    w.push(enc_b(back1, 0, 5, 1));
    // 2) Clear SUM -> load USER_VA must fault (LoadPageFault, skipped by handler).
    w.push(enc_csr(0x100, 14, 3, 0)); // csrc sstatus, SUM
    w.push(enc_i(0, 12, 3, 7, 0x03)); // FAULT #1!

    // 3) Enable MXR, loop 20x reading *XONLY_VA (33).
    w.push(enc_csr(0x100, 15, 2, 0)); // csrs sstatus, MXR
    w.push(enc_i(20, 0, 0, 5, 0x13));
    let lp2 = w.len();
    w.push(enc_i(0, 13, 3, 8, 0x03));
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    let back2 = -(((w.len() - lp2) * 4) as i32);
    w.push(enc_b(back2, 0, 5, 1));
    // 4) Clear MXR -> load XONLY_VA must fault (LoadPageFault, skipped by handler).
    w.push(enc_csr(0x100, 15, 3, 0)); // csrc sstatus, MXR
    w.push(enc_i(0, 13, 3, 7, 0x03)); // FAULT #2!

    // x11 = x6 (45) + x8 (33) + x21 (2) = 80
    w.push(enc_r(0, 8, 6, 0, 11, 0x33));
    w.push(enc_r(0, 21, 11, 0, 11, 0x33));
    w.push(0x0000_0073); // ecall
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(80));
}

#[test]
fn fast_path_sv39_sfence_vma_and_satp_switch_parity() {
    // S-mode warms DATA_VA -> DATA_A_PA (11), remaps PTE via 1 GiB identity map
    // and executes all 4 SFENCE.VMA forms, then switches `satp` to ROOT2 which
    // maps DATA_VA -> DATA_C_PA (44) and runs a loop on it.
    const ROOT1_PA: u64 = BASE + 0x1_0000;
    const MID1_PA: u64 = BASE + 0x1_1000;
    const LEAF1_PA: u64 = BASE + 0x1_2000;
    const ROOT2_PA: u64 = BASE + 0x1_3000;
    const MID2_PA: u64 = BASE + 0x1_4000;
    const LEAF2_PA: u64 = BASE + 0x1_5000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const DATA_A_PA: u64 = BASE + 0x2_1000;
    const DATA_B_PA: u64 = BASE + 0x2_2000;
    const DATA_C_PA: u64 = BASE + 0x2_3000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const DATA_VA: u64 = 0x2_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT1_PA,
        MID1_PA,
        LEAF1_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    let data_pte_pa = img.map_4k(
        ROOT1_PA,
        MID1_PA,
        LEAF1_PA,
        DATA_VA,
        DATA_A_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    img.map_1g(
        ROOT1_PA,
        BASE,
        BASE,
        flags::R | flags::W | flags::A | flags::D,
    );

    img.map_4k(
        ROOT2_PA,
        MID2_PA,
        LEAF2_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT2_PA,
        MID2_PA,
        LEAF2_PA,
        DATA_VA,
        DATA_C_PA,
        flags::R | flags::W | flags::A | flags::D,
    );

    img.write_u64(DATA_A_PA, 11);
    img.write_u64(DATA_B_PA, 22);
    img.write_u64(DATA_C_PA, 44);

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT1_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut handler = Vec::new();
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    img.write_words(MTVEC_PA, &handler);

    let pte_b = ((DATA_B_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    let satp2 = (SATP_MODE_SV39 << 60) | (ROOT2_PA >> 12);

    let mut w = Vec::new();
    emit_li64(&mut w, 12, DATA_VA);
    emit_li64(&mut w, 13, data_pte_pa);
    emit_li64(&mut w, 14, pte_b);
    emit_li64(&mut w, 15, satp2);
    w.push(enc_i(0, 0, 0, 16, 0x13)); // asid = 0

    // Warm DATA_VA -> 11 via small loop.
    w.push(enc_i(10, 0, 0, 5, 0x13));
    let lp1 = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03)); // 11
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp1) * 4) as i32), 0, 5, 1));

    // Remap DATA_VA -> DATA_B_PA, exercise all 4 SFENCE.VMA forms, read 22.
    w.push(enc_s(0, 14, 13, 3, 0x23)); // *data_pte_pa = pte_b
    w.push(enc_sfence_vma(12, 0)); // VA-only
    w.push(enc_sfence_vma(0, 16)); // ASID-only
    w.push(enc_sfence_vma(12, 16)); // VA+ASID
    w.push(enc_sfence_vma(0, 0)); // global
    w.push(enc_i(10, 0, 0, 5, 0x13));
    let lp2 = w.len();
    w.push(enc_i(0, 12, 3, 7, 0x03)); // 22
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp2) * 4) as i32), 0, 5, 1));

    // Switch satp to ROOT2 -> DATA_VA maps to DATA_C_PA (44)!
    w.push(enc_csr(0x180, 15, 1, 0)); // csrw satp, satp2
    w.push(enc_i(10, 0, 0, 5, 0x13));
    let lp3 = w.len();
    w.push(enc_i(0, 12, 3, 8, 0x03)); // 44
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp3) * 4) as i32), 0, 5, 1));

    // x11 = 11 + 22 + 44 = 77
    w.push(enc_r(0, 7, 6, 0, 11, 0x33));
    w.push(enc_r(0, 8, 11, 0, 11, 0x33));
    w.push(0x0000_0073); // ecall
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(77));
}

#[test]
fn fast_path_sv39_32bit_instruction_straddling_4k_page_boundary_parity() {
    // Part 1 (valid straddle across NON-contiguous physical pages):
    //   VA 0x1_0000 -> PA BASE + 0x2_0000
    //   VA 0x1_1000 -> PA BASE + 0x2_5000 (non-contiguous!)
    //   Place fast instructions at 0x1_0FF6..0x1_0FFE, then a 32-bit
    //   `addi x11, x11, 37` straddling 0x1_0FFE..0x1_1002 (low parcel on page A,
    //   high parcel on non-contiguous page B!), followed by fast loop on page B.
    // Part 2 (faulting straddle):
    //   VA 0x1_2000 -> PA BASE + 0x2_6000 (X=1)
    //   VA 0x1_3000 -> UNMAPPED!
    //   Jump to 0x1_2FFE containing a 32-bit instruction -> must raise
    //   InstructionPageFault (12) with mepc == 0x1_2FFE and mtval == 0x1_3000!
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const PAGE_A_PA: u64 = BASE + 0x2_0000;
    const PAGE_B_PA: u64 = BASE + 0x2_5000; // deliberately non-contiguous!
    const PAGE_C_PA: u64 = BASE + 0x2_6000;
    const PAGE_A_VA: u64 = 0x1_0000;
    const PAGE_B_VA: u64 = 0x1_1000;
    const PAGE_C_VA: u64 = 0x1_2000;
    const PAGE_D_VA: u64 = 0x1_3000; // unmapped!

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        PAGE_A_VA,
        PAGE_A_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        PAGE_B_VA,
        PAGE_B_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        PAGE_C_VA,
        PAGE_C_PA,
        flags::R | flags::X | flags::A,
    );

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        PAGE_A_VA + 0x0FF6,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    // Trap handler verifies mcause == 12, mepc == PAGE_C_VA + 0xFFE, mtval == PAGE_D_VA;
    // if all match, adds 10 to x11 and exits (3 + 5 + 37 + 12 + 10 = 67).
    let mut h = vec![
        enc_csr(0x342, 0, 2, 22), // mcause
        enc_i(12, 0, 0, 23, 0x13),
        enc_b(36, 23, 22, 1),     // bne -> fail
        enc_csr(0x341, 0, 2, 22), // mepc
    ];
    emit_li64(&mut h, 23, PAGE_C_VA + 0x0FFE);
    h.push(enc_b(24, 23, 22, 1));
    h.push(enc_csr(0x343, 0, 2, 22)); // mtval
    emit_li64(&mut h, 23, PAGE_D_VA);
    h.push(enc_b(12, 23, 22, 1));
    h.push(enc_i(10, 11, 0, 11, 0x13)); // success: x11 += 10 -> 67
    h.push(enc_j(8, 0)); // skip fail
                         // fail:
    h.push(enc_i(250, 0, 0, 11, 0x13));
    emit_tohost_exit_addr(&mut h, TOHOST, 11);
    img.write_words(MTVEC_PA, &h);

    // Page A @ 0xFF6:
    //   0xFF6: c.li x11, 3 (2B)
    //   0xFF8: c.addi x11, 5 (2B) -> x11 = 8
    //   0xFFA: addi x11, x11, 0 (4B) -> stays inside Page A (ends at 0xFFE)
    //   0xFFE: low 16 bits of 32-bit `addi x11, x11, 37`!
    let c_li_x11_3: u16 = (0b010 << 13) | (11 << 7) | (3 << 2) | 0b01;
    let c_addi_x11_5: u16 = (11 << 7) | (5 << 2) | 0b01;
    let straddle_insn = enc_i(37, 11, 0, 11, 0x13).to_le_bytes();
    let mut page_a_tail = Vec::new();
    page_a_tail.extend_from_slice(&c_li_x11_3.to_le_bytes());
    page_a_tail.extend_from_slice(&c_addi_x11_5.to_le_bytes());
    page_a_tail.extend_from_slice(&enc_i(0, 11, 0, 11, 0x13).to_le_bytes());
    page_a_tail.extend_from_slice(&straddle_insn[0..2]); // 0xFFE..0x1000
    img.write_bytes(PAGE_A_PA + 0x0FF6, &page_a_tail);

    // Page B @ 0x000:
    //   0x000: high 16 bits of `addi x11, x11, 37` (completes straddle -> x11 = 45)
    //   0x002: c.addi x11, 12 (2B) -> x11 = 57
    //   0x004: jump to PAGE_C_VA + 0xFFE (faulting straddle!)
    let c_addi_x11_12: u16 = (11 << 7) | (12 << 2) | 0b01;
    let mut page_b_head = Vec::new();
    page_b_head.extend_from_slice(&straddle_insn[2..4]); // 0x000..0x002
    page_b_head.extend_from_slice(&c_addi_x11_12.to_le_bytes()); // 0x002..0x004
    let mut jmp = Vec::new();
    emit_li64(&mut jmp, 10, PAGE_C_VA + 0x0FFE);
    jmp.push(enc_i(0, 10, 0, 0, 0x67)); // jalr x0, 0(x10)
    page_b_head.extend_from_slice(&words_to_bytes(&jmp));
    img.write_bytes(PAGE_B_PA, &page_b_head);

    // Page C @ 0xFFE: low 16 bits of a 32-bit instruction (low bits == 0b11).
    img.write_bytes(PAGE_C_PA + 0x0FFE, &straddle_insn[0..2]);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 5_000, Some(67));
}

#[test]
fn fast_path_sv39_virtual_alias_smc_and_auipc_jal_parity() {
    // Two distinct virtual pages VA1 (RWX) and VA2 (RX) map to the SAME physical
    // helper page `HELPER_PA`:
    //   0) Store a harmless word at VA1 + 0x100 BEFORE caching VA2 so `VA1`'s
    //      Store TLB entry is already warm when the SMC patch runs later!
    //   1) Call helper via VA2 -> caches PA-tagged block, checks AUIPC == VA2, adds 10.
    //   2) Call helper via VA1 -> hits SAME PA-tagged block, checks AUIPC == VA1, adds 10.
    //   3) Store patched `addi x11, x11, 55` through VA1 (hits warm Store TLB
    //      INSIDE the fast batch -> virtual-alias SMC invalidates block cache!).
    //   4) Call helper via VA2 again -> must observe patched +55 (not stale +10)!
    // Final x11 = 10 + 10 + 55 = 75 (plus 1 if both AUIPC checks passed = 76).
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const MAIN_PA: u64 = BASE + 0x2_0000;
    const HELPER_PA: u64 = BASE + 0x2_1000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const MAIN_VA: u64 = 0x1_0000;
    const VA1: u64 = 0x2_0000;
    const VA2: u64 = 0x4_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        MAIN_VA,
        MAIN_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        VA1,
        HELPER_PA,
        flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        VA2,
        HELPER_PA,
        flags::R | flags::X | flags::A,
    );

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        MAIN_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut handler = Vec::new();
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    img.write_words(MTVEC_PA, &handler);

    // Helper at HELPER_PA (shared by VA1 and VA2):
    //   0x00: auipc x20, 0        -> must equal caller's VA (VA2 or VA1)!
    //   0x04: addi x11, x11, 10   -> PATCHED via VA1 to `addi x11, x11, 55`!
    //   0x08: jal x0, +8          -> relative jump over poison instruction
    //   0x0c: addi x11, x11, 99   -> skipped
    //   0x10: jalr x0, 0(x1)      -> return to virtual link address in x1
    let helper = [
        enc_u(0, 20, 0x17),
        enc_i(10, 11, 0, 11, 0x13),
        enc_j(8, 0),
        enc_i(99, 11, 0, 11, 0x13),
        enc_i(0, 1, 0, 0, 0x67),
    ];
    img.write_words(HELPER_PA, &helper);

    let patched_insn = enc_i(55, 11, 0, 11, 0x13);
    let mut main = Vec::new();
    main.push(enc_i(0, 0, 0, 11, 0x13)); // x11 = 0
    emit_li64(&mut main, 12, VA1);
    emit_li64(&mut main, 13, VA2);
    emit_li64(&mut main, 14, patched_insn as u64);

    // 0) Warm VA1's Store TLB entry on an unused word of the same 4 KiB page
    //    BEFORE executing/caching the helper via VA2, so step 3's patching store
    //    hits the warm D-TLB and runs inside the fast batch itself!
    main.push(enc_s(0x100, 0, 12, 2, 0x23)); // sw x0, 0x100(VA1)

    // 1) Call VA2; verify x20 == VA2.
    main.push(enc_i(0, 13, 0, 1, 0x67)); // jalr x1, 0(x13)
    main.push(enc_b(8, 13, 20, 0)); // beq x20, x13, +8
    main.push(enc_i(200, 0, 0, 11, 0x13)); // fail marker

    // 2) Call VA1; verify x20 == VA1 (hits same PA-tagged block!).
    main.push(enc_i(0, 12, 0, 1, 0x67)); // jalr x1, 0(x12)
    main.push(enc_b(8, 12, 20, 0)); // beq x20, x12, +8
    main.push(enc_i(201, 0, 0, 11, 0x13)); // fail marker

    // 3) Patch HELPER_PA + 4 via VA1 (SMC across virtual aliases!).
    main.push(enc_s(4, 14, 12, 2, 0x23)); // sw x14, 4(x12)

    // 4) Call VA2 again -> must execute patched +55!
    main.push(enc_i(0, 13, 0, 1, 0x67)); // jalr x1, 0(x13)
    main.push(enc_i(1, 11, 0, 11, 0x13)); // +1 -> 76
    main.push(0x0000_0073); // ecall
    img.write_words(MAIN_PA, &main);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(76));
}

#[test]
fn fast_path_sv39_pt_page_write_inside_batch_parity() {
    // Warms a 1 GiB linear direct-map Store TLB entry on a non-PT page, then
    // inside a fast batch writes a new PTE into the tracked L0 page table via
    // that 1 GiB mapping (remapping DATA_VA from DATA_A_PA=10 to DATA_B_PA=77)
    // and IMMEDIATELY loads DATA_VA without SFENCE.VMA.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const DATA_A_PA: u64 = BASE + 0x2_1000;
    const DATA_B_PA: u64 = BASE + 0x2_2000;
    const SCRATCH_PA: u64 = BASE + 0x2_3000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const DATA_VA: u64 = 0x2_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    let data_pte_pa = img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        DATA_VA,
        DATA_A_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    // 1 GiB linear map covering both SCRATCH_PA (non-PT) and LEAF_PA (tracked PT).
    img.map_1g(
        ROOT_PA,
        BASE,
        BASE,
        flags::R | flags::W | flags::A | flags::D,
    );
    img.write_u64(DATA_A_PA, 10);
    img.write_u64(DATA_B_PA, 77);

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut handler = Vec::new();
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    img.write_words(MTVEC_PA, &handler);

    let pte_b = ((DATA_B_PA >> 12) << 10) | flags::R | flags::W | flags::A | flags::D | flags::V;
    let mut w = Vec::new();
    emit_li64(&mut w, 12, DATA_VA);
    emit_li64(&mut w, 13, SCRATCH_PA);
    emit_li64(&mut w, 14, data_pte_pa);
    emit_li64(&mut w, 15, pte_b);

    // Warm DATA_VA Load entry and 1 GiB Store entry on SCRATCH_PA (non-PT).
    w.push(enc_i(10, 0, 0, 5, 0x13));
    let lp = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03)); // ld x6, 0(DATA_VA) -> 10
    w.push(enc_s(0, 6, 13, 3, 0x23)); // sd x6, 0(SCRATCH_PA) -> warms 1 GiB Store!
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp) * 4) as i32), 0, 5, 1));

    // Inside the fast batch: overwrite tracked L0 PTE via warmed 1 GiB Store,
    // then immediately load DATA_VA with NO SFENCE.VMA!
    w.push(enc_s(0, 15, 14, 3, 0x23)); // sd pte_b, 0(data_pte_pa)
    w.push(enc_i(0, 12, 3, 7, 0x03)); // ld x7, 0(DATA_VA) -> MUST read 77!
    w.push(enc_r(0, 7, 6, 0, 11, 0x33)); // x11 = 10 + 77 = 87
    w.push(0x0000_0073); // ecall
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(87));
}

#[test]
fn fast_path_sv39_tohost_exit_via_virtual_alias_parity() {
    // S-mode maps `TOHOST_VA = 0x5_0000` -> physical `TOHOST` (0x8000_2000),
    // warms `TOHOST_VA`'s Store TLB entry with a non-command value (`0x1234`),
    // runs a fast loop, and writes `(1 << 63) | 73` directly to `TOHOST_VA`
    // inside the fast batch.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const TOHOST_VA: u64 = 0x5_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        TOHOST_VA,
        TOHOST,
        flags::R | flags::W | flags::A | flags::D,
    );

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut w = Vec::new();
    // Warm `TOHOST_VA`'s Store TLB entry with a non-command non-zero value
    // (`0x1234`) so the exit store below hits the D-TLB inside the fast batch!
    emit_li64(&mut w, 28, TOHOST_VA);
    emit_li64(&mut w, 29, 0x1234);
    w.push(enc_s(0, 29, 28, 3, 0x23)); // sd 0x1234, 0(TOHOST_VA)
    w.push(enc_i(300, 0, 0, 5, 0x13));
    w.push(enc_i(0, 0, 0, 11, 0x13));
    let lp = w.len();
    w.push(enc_i(1, 11, 0, 11, 0x13));
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp) * 4) as i32), 0, 5, 1));
    // Exit directly from S-mode via warm virtual alias TOHOST_VA with (300 - 227) = 73!
    w.push(enc_i(-227, 11, 0, 11, 0x13));
    emit_tohost_exit_addr(&mut w, TOHOST_VA, 11);
    // Sentinel after exit that must NOT execute:
    w.push(enc_i(1, 11, 0, 11, 0x13));
    w.push(enc_j(-4, 0));
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(73));
}

#[test]
fn fast_path_sv39_ad_bit_transition_parity() {
    // Fresh 4 KiB page mapped with R|W|V (A=0, D=0).
    // S-mode loads (triggers hardware A=1), loops loads (fast batch), stores
    // (triggers hardware D=1), loops stores (fast batch), then reads back the
    // PTE to verify both A and D bits are set.
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const FRESH_PA: u64 = BASE + 0x2_1000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const FRESH_VA: u64 = 0x2_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    let fresh_pte_pa = img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        FRESH_VA,
        FRESH_PA,
        flags::R | flags::W, // A=0, D=0!
    );
    img.map_1g(ROOT_PA, BASE, BASE, flags::R | flags::A);
    img.write_u64(FRESH_PA, 15);

    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    let mut handler = Vec::new();
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    img.write_words(MTVEC_PA, &handler);

    let mut w = Vec::new();
    emit_li64(&mut w, 12, FRESH_VA);
    emit_li64(&mut w, 13, fresh_pte_pa);

    // 1) Load loop (first load triggers hardware A=1; subsequent loads batch).
    w.push(enc_i(30, 0, 0, 5, 0x13));
    let lp1 = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03)); // 15
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp1) * 4) as i32), 0, 5, 1));

    // 2) Store loop (first store triggers hardware D=1; subsequent stores batch).
    w.push(enc_i(30, 0, 0, 5, 0x13));
    let lp2 = w.len();
    w.push(enc_i(0, 12, 3, 6, 0x03));
    w.push(enc_i(1, 6, 0, 6, 0x13));
    w.push(enc_s(0, 6, 12, 3, 0x23));
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp2) * 4) as i32), 0, 5, 1)); // *FRESH_PA = 45

    // 3) Read PTE via 1 GiB identity map: (pte & 0xC0) must be 0xC0 (A|D).
    w.push(enc_i(0, 13, 3, 7, 0x03));
    w.push(enc_i(0xc0, 7, 7, 7, 0x13)); // andi x7, x7, 0xc0
    w.push(enc_i(6, 7, 5, 7, 0x13)); // srli x7, x7, 6 -> must be 3
    w.push(enc_r(0, 7, 6, 0, 11, 0x33)); // x11 = 45 + 3 = 48
    w.push(0x0000_0073); // ecall
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(48));
}

#[test]
fn fast_path_sv39_fault_alignment_priority_and_timer_interrupt_parity() {
    // Verifies exact mid-block trap boundaries under Sv39:
    //   1) Misaligned `ld` to UNMAPPED VA -> LoadAddressMisaligned (4), NOT LoadPageFault (13)
    //   2) Misaligned `sd` to READ-ONLY VA -> StoreAddressMisaligned (6), NOT StorePageFault (15)
    //   3) Aligned `sd` to READ-ONLY VA -> StorePageFault (15)
    //   4) Aligned `ld` to NON-CANONICAL VA -> LoadPageFault (13)
    //   5) S-mode Sv39 tight loop interrupted by CLINT MTIP at exact `mtime == mtimecmp`
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const CODE_PA: u64 = BASE + 0x2_0000;
    const RO_PA: u64 = BASE + 0x2_1000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const CODE_VA: u64 = 0x1_0000;
    const RO_VA: u64 = 0x2_0000;
    const UNMAPPED_VA: u64 = 0x9_0000;
    const NON_CANONICAL_VA: u64 = 0x0000_0040_0000_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        CODE_VA,
        CODE_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        RO_VA,
        RO_PA,
        flags::R | flags::A | flags::D, // Read-only (W=0)!
    );
    img.write_u64(RO_PA, 0x1234);

    // M-mode bootstrap: arm CLINT mtimecmp = 400 and enable MTIE (bit 7), then mret to S-mode.
    let mut boot = Vec::new();
    emit_li64(&mut boot, 10, 0x0200_4000); // CLINT mtimecmp
    boot.push(enc_i(400, 0, 0, 11, 0x13));
    boot.push(enc_s(0, 11, 10, 3, 0x23)); // mtimecmp = 400
    boot.push(enc_i(128, 0, 0, 11, 0x13)); // MTIE = 1 << 7
    boot.push(enc_csr(0x304, 11, 2, 0)); // csrs mie, MTIE
    boot.push(enc_i(0, 0, 0, 21, 0x13)); // x21 = cause accumulator
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        CODE_VA,
        MTVEC_PA,
        1u64 << mstatus::MPP_SHIFT,
    );
    img.write_words(BASE, &boot);

    // M-mode trap handler:
    //   - If mcause < 0 (interrupt, i.e., MTIP): verify x21 == 38 (4+6+15+13)
    //     and x5 > 0, then exit with 38 (or 250 on mismatch)!
    //   - Else (synchronous exception): x21 += mcause; mepc += 4; mret!
    let mut h = vec![
        enc_csr(0x342, 0, 2, 22),      // 0x00: csrr x22, mcause
        enc_b(24, 0, 22, 4),           // 0x04: blt x22, x0, +24 -> 0x1c (interrupt!)
        enc_r(0, 22, 21, 0, 21, 0x33), // 0x08: x21 += mcause (expected 4+6+15+13 = 38)
        enc_csr(0x341, 0, 2, 23),      // 0x0c: csrr x23, mepc
        enc_i(4, 23, 0, 23, 0x13),     // 0x10: mepc += 4
        enc_csr(0x341, 23, 1, 0),      // 0x14: csrw mepc, x23
        0x3020_0073,                   // 0x18: mret
        enc_i(38, 0, 0, 24, 0x13),     // 0x1c: expected cause sum = 38
        enc_b(12, 24, 21, 1),          // 0x20: bne x21, x24, +12 -> fail
        enc_b(8, 0, 5, 0),             // 0x24: beq x5, x0, +8 -> fail (loop never ran)
        enc_j(8, 0),                   // 0x28: skip fail -> exit with x21 (38)
        enc_i(250, 0, 0, 21, 0x13),    // 0x2c: fail marker
    ];
    emit_tohost_exit_addr(&mut h, TOHOST, 21);
    img.write_words(MTVEC_PA, &h);

    let mut w = Vec::new();
    emit_li64(&mut w, 12, UNMAPPED_VA);
    emit_li64(&mut w, 13, RO_VA);
    emit_li64(&mut w, 14, NON_CANONICAL_VA);
    // Warm RO_VA load entry first so RO_VA is in D-TLB for loads.
    w.push(enc_i(0, 13, 3, 6, 0x03));
    // 1) Misaligned load to unmapped VA -> cause 4 (NOT 13)
    w.push(enc_i(1, 12, 3, 7, 0x03));
    // 2) Misaligned store to RO VA -> cause 6 (NOT 15)
    w.push(enc_s(1, 6, 13, 3, 0x23));
    // 3) Aligned store to RO VA -> cause 15
    w.push(enc_s(0, 6, 13, 3, 0x23));
    // 4) Aligned load to non-canonical VA -> cause 13
    w.push(enc_i(0, 14, 3, 7, 0x03));
    // 5) Tight S-mode Sv39 loop until MTIP fires at exact mtime == 400!
    w.push(enc_i(0, 0, 0, 5, 0x13));
    w.push(enc_i(1, 5, 0, 5, 0x13)); // addi x5, x5, 1
    w.push(enc_j(-4, 0)); // jal x0, -4
    img.write_words(CODE_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 2_000, Some(38));
}

// =========================================================================
// Scalar F/D + Zcd Fast-Path Parity Tests
// =========================================================================

fn enc_r4(rs3: u32, fmt: u32, rs2: u32, rs1: u32, rm: u32, rd: u32, opcode: u32) -> u32 {
    (rs3 << 27) | (fmt << 25) | (rs2 << 20) | (rs1 << 15) | (rm << 12) | (rd << 7) | opcode
}

fn enc_flw(fd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 2, fd, 0x07)
}

fn enc_fld(fd: u32, rs1: u32, imm: i32) -> u32 {
    enc_i(imm, rs1, 3, fd, 0x07)
}

fn enc_fsw(fs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, fs2, rs1, 2, 0x27)
}

fn enc_fsd(fs2: u32, rs1: u32, imm: i32) -> u32 {
    enc_s(imm, fs2, rs1, 3, 0x27)
}

fn enc_opfp(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32) -> u32 {
    enc_r(funct7, rs2, rs1, funct3, rd, 0x53)
}

fn enc_c_fld(rd_prime: u16, rs1_prime: u16, uimm: u16) -> u16 {
    assert_eq!(uimm & 7, 0);
    (0b001 << 13)
        | (((uimm >> 3) & 0b111) << 10)
        | ((rs1_prime & 0b111) << 7)
        | (((uimm >> 6) & 0b11) << 5)
        | ((rd_prime & 0b111) << 2)
}

fn enc_c_fsd(rs2_prime: u16, rs1_prime: u16, uimm: u16) -> u16 {
    assert_eq!(uimm & 7, 0);
    (0b101 << 13)
        | (((uimm >> 3) & 0b111) << 10)
        | ((rs1_prime & 0b111) << 7)
        | (((uimm >> 6) & 0b11) << 5)
        | ((rs2_prime & 0b111) << 2)
}

fn enc_c_fldsp(rd: u16, uimm: u16) -> u16 {
    assert_eq!(uimm & 7, 0);
    (0b001 << 13)
        | (((uimm >> 5) & 1) << 12)
        | ((rd & 0x1f) << 7)
        | (((uimm >> 3) & 0b11) << 5)
        | (((uimm >> 6) & 0b111) << 2)
        | 0b10
}

fn enc_c_fsdsp(rs2: u16, uimm: u16) -> u16 {
    assert_eq!(uimm & 7, 0);
    (0b101 << 13)
        | (((uimm >> 3) & 0b111) << 10)
        | (((uimm >> 6) & 0b111) << 7)
        | ((rs2 & 0x1f) << 2)
        | 0b10
}

/// Emit `mstatus.FS = fs_bits` (clears old FS bits then sets `fs_bits`), clobbering `tmp`.
fn emit_set_mstatus_fs(words: &mut Vec<u32>, tmp: u32, fs_bits: u64) {
    emit_li64(words, tmp, mstatus::FS);
    words.push(enc_csr(0x300, tmp, 3, 0)); // csrc mstatus, FS
    if fs_bits != 0 {
        emit_li64(words, tmp, fs_bits);
        words.push(enc_csr(0x300, tmp, 2, 0)); // csrs mstatus, fs_bits
    }
}

/// Mix `val_reg` into `acc_reg`: `acc = ((acc << 5) ^ acc ^ val) & 0x7fff` via simple xor/add.
fn emit_fold_u64(words: &mut Vec<u32>, acc: u32, val: u32, tmp: u32) {
    words.push(enc_i(7, acc, 1, tmp, 0x13)); // slli tmp, acc, 7
    words.push(enc_i(13, acc, 5, acc, 0x13)); // srli acc, acc, 13
    words.push(enc_r(0, tmp, acc, 4, acc, 0x33)); // xor acc, acc, tmp
    words.push(enc_r(0, val, acc, 4, acc, 0x33)); // xor acc, acc, val
}

#[test]
fn fast_path_fp_double_and_single_compute_and_fma_parity() {
    // Runs a tight RV64D + RV64F loop covering FLW, FLD, FSW, FSD, FADD, FSUB,
    // FMUL, FDIV, FSQRT, FMADD, FMSUB, FNMSUB, FNMADD in both precisions, then
    // folds final FPR bits, fcsr.fflags, and mstatus.FS (must be Dirty) into the
    // exit code. Verified under both Rv64imafd and Rv64imafdc.
    let mut w = Vec::new();
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_INITIAL);
    w.push(enc_csr(0x003, 0, 1, 0)); // csrw fcsr, x0 (frm = RNE, fflags = 0)

    // Data buffer at BASE + 0x3000
    emit_li64(&mut w, 10, BASE + 0x3000);

    // Seed doubles in memory: d0 = 1.5, d1 = 0.25, d2 = 3.0; singles: s0 = 1.25f, s1 = 0.5f, s2 = 2.5f
    emit_li64(&mut w, 5, 1.5f64.to_bits());
    w.push(enc_s(0, 5, 10, 3, 0x23));
    emit_li64(&mut w, 5, 0.25f64.to_bits());
    w.push(enc_s(8, 5, 10, 3, 0x23));
    emit_li64(&mut w, 5, 3.0f64.to_bits());
    w.push(enc_s(16, 5, 10, 3, 0x23));
    emit_li64(&mut w, 5, u64::from(1.25f32.to_bits()));
    w.push(enc_s(24, 5, 10, 2, 0x23));
    emit_li64(&mut w, 5, u64::from(0.5f32.to_bits()));
    w.push(enc_s(28, 5, 10, 2, 0x23));
    emit_li64(&mut w, 5, u64::from(2.5f32.to_bits()));
    w.push(enc_s(32, 5, 10, 2, 0x23));

    // Load initial registers
    w.push(enc_fld(1, 10, 0)); // f1 = 1.5
    w.push(enc_fld(2, 10, 8)); // f2 = 0.25
    w.push(enc_fld(3, 10, 16)); // f3 = 3.0
    w.push(enc_flw(4, 10, 24)); // f4 = 1.25f
    w.push(enc_flw(5, 10, 28)); // f5 = 0.5f
    w.push(enc_flw(6, 10, 32)); // f6 = 2.5f

    // Loop 40 times inside fast batches
    w.push(enc_i(40, 0, 0, 7, 0x13)); // x7 = 40
    let loop_start = w.len();
    // Double ops:
    w.push(enc_opfp(0x01, 2, 1, 0, 1)); // fadd.d f1, f1, f2 (RNE)
    w.push(enc_opfp(0x05, 2, 3, 0, 8)); // fsub.d f8, f3, f2
    w.push(enc_opfp(0x09, 8, 1, 0, 9)); // fmul.d f9, f1, f8
    w.push(enc_opfp(0x0d, 3, 9, 0, 9)); // fdiv.d f9, f9, f3
    w.push(enc_opfp(0x2d, 0, 9, 0, 9)); // fsqrt.d f9, f9
    w.push(enc_r4(2, 1, 9, 1, 0, 10, 0x43)); // fmadd.d f10, f1, f9, f2
    w.push(enc_r4(3, 1, 2, 10, 0, 11, 0x47)); // fmsub.d f11, f10, f2, f3
    w.push(enc_r4(1, 1, 2, 11, 0, 12, 0x4b)); // fnmsub.d f12, f11, f2, f1
    w.push(enc_r4(3, 1, 2, 12, 0, 13, 0x4f)); // fnmadd.d f13, f12, f2, f3
    w.push(enc_fsd(13, 10, 40));
    w.push(enc_fld(1, 10, 40));
    // Keep f1 positive and bounded via fadd.d f1, f9, f2
    w.push(enc_opfp(0x01, 2, 9, 0, 1));

    // Single ops:
    w.push(enc_opfp(0x00, 5, 4, 0, 4)); // fadd.s f4, f4, f5
    w.push(enc_opfp(0x04, 5, 6, 0, 14)); // fsub.s f14, f6, f5
    w.push(enc_opfp(0x08, 14, 4, 0, 15)); // fmul.s f15, f4, f14
    w.push(enc_opfp(0x0c, 6, 15, 0, 15)); // fdiv.s f15, f15, f6
    w.push(enc_opfp(0x2c, 0, 15, 0, 15)); // fsqrt.s f15, f15
    w.push(enc_r4(5, 0, 15, 4, 0, 16, 0x43)); // fmadd.s f16, f4, f15, f5
    w.push(enc_r4(6, 0, 5, 16, 0, 17, 0x47)); // fmsub.s f17, f16, f5, f6
    w.push(enc_r4(4, 0, 5, 17, 0, 18, 0x4b)); // fnmsub.s f18, f17, f5, f4
    w.push(enc_r4(6, 0, 5, 18, 0, 19, 0x4f)); // fnmadd.s f19, f18, f5, f6
    w.push(enc_fsw(19, 10, 48));
    w.push(enc_flw(4, 10, 48));
    w.push(enc_opfp(0x00, 5, 15, 0, 4));

    w.push(enc_i(-1, 7, 0, 7, 0x13));
    let back = -(((w.len() - loop_start) * 4) as i32);
    w.push(enc_b(back, 0, 7, 1)); // bne x7, x0, loop_start

    // Fold results + fflags + mstatus.FS into x11
    w.push(enc_i(0, 0, 0, 11, 0x13));
    for &freg in &[1u32, 9, 10, 11, 12, 13] {
        w.push(enc_opfp(0x71, 0, freg, 0, 12)); // fmv.x.d x12, freg
        emit_fold_u64(&mut w, 11, 12, 13);
    }
    for &freg in &[4u32, 15, 16, 17, 18, 19] {
        w.push(enc_opfp(0x70, 0, freg, 0, 12)); // fmv.x.w x12, freg
        emit_fold_u64(&mut w, 11, 12, 13);
    }
    w.push(enc_csr(0x001, 0, 2, 12)); // frflags x12
    emit_fold_u64(&mut w, 11, 12, 13);
    // Verify mstatus.FS == Dirty (bits 14:13 == 0b11)
    w.push(enc_csr(0x300, 0, 2, 12)); // csrr x12, mstatus
    w.push(enc_i(13, 12, 5, 12, 0x13)); // srli x12, x12, 13
    w.push(enc_i(3, 12, 7, 12, 0x13)); // andi x12, x12, 3
    w.push(enc_i(3, 0, 0, 13, 0x13));
    w.push(enc_b(8, 13, 12, 0)); // beq x12, 3, +8
    w.push(enc_i(0x7f, 0, 0, 11, 0x13)); // fail marker if not Dirty
    w.push(enc_i(0x7f, 11, 7, 11, 0x13)); // mask to 7-bit exit code
    emit_tohost_exit(&mut w, 11);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity_exited(&elf, IsaProfile::Rv64imafd, 20_000);
    assert_parity_exited(&elf, IsaProfile::Rv64imafdc, 20_000);
}

#[test]
fn fast_path_fp_all_op_families_nan_boxing_and_x0_clamping_parity() {
    // Exercises fsgnj{,n,x}, fmin/fmax (-0.0 vs +0.0 & sNaN), feq/flt/fle,
    // fclass.{s,d}, all 18 fcvt variants, fmv.{x.w,x.d,w.x,d.x}, unboxed single
    // NaN-boxing vs raw transfer (fsw & fmv.x.w), and rd == x0 clamping.
    let mut w = Vec::new();
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_INITIAL);
    w.push(enc_csr(0x003, 0, 1, 0)); // fcsr = 0
    emit_li64(&mut w, 10, BASE + 0x3000);
    w.push(enc_i(0, 0, 0, 11, 0x13)); // hash accumulator

    // Prepare special values via fmv.d.x / fmv.w.x
    // f1 = -0.0d, f2 = +0.0d, f3 = -3.75d, f4 = 42.5d, f5 = double sNaN
    emit_li64(&mut w, 5, (-0.0f64).to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 1)); // fmv.d.x f1, x5
    emit_li64(&mut w, 5, (0.0f64).to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 2)); // fmv.d.x f2, x5
    emit_li64(&mut w, 5, (-3.75f64).to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 3)); // fmv.d.x f3, x5
    emit_li64(&mut w, 5, (42.5f64).to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 4)); // fmv.d.x f4, x5
    emit_li64(&mut w, 5, 0x7ff0_0000_0000_0001u64); // double sNaN
    w.push(enc_opfp(0x79, 0, 5, 0, 5)); // fmv.d.x f5, x5

    // Single specials: f6 = -0.0f, f7 = +0.0f, f8 = -2.5f, f9 = single sNaN
    emit_li64(&mut w, 5, u64::from((-0.0f32).to_bits()));
    w.push(enc_opfp(0x78, 0, 5, 0, 6)); // fmv.w.x f6, x5 (NaN-boxed)
    emit_li64(&mut w, 5, u64::from((0.0f32).to_bits()));
    w.push(enc_opfp(0x78, 0, 5, 0, 7)); // fmv.w.x f7, x5
    emit_li64(&mut w, 5, u64::from((-2.5f32).to_bits()));
    w.push(enc_opfp(0x78, 0, 5, 0, 8)); // fmv.w.x f8, x5
    emit_li64(&mut w, 5, u64::from(0x7f80_0001u32)); // single sNaN
    w.push(enc_opfp(0x78, 0, 5, 0, 9)); // fmv.w.x f9, x5

    // FSGNJ / FSGNJN / FSGNJX (double & single)
    for funct3 in 0..=2u32 {
        w.push(enc_opfp(0x11, 3, 4, funct3, 12)); // double
        w.push(enc_opfp(0x71, 0, 12, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x10, 8, 7, funct3, 12)); // single
        w.push(enc_opfp(0x71, 0, 12, 0, 12)); // inspect full NaN-boxed 64 bits
        emit_fold_u64(&mut w, 11, 12, 13);
    }

    // FMIN / FMAX (-0.0 vs +0.0, and sNaN raising NV)
    for funct3 in 0..=1u32 {
        w.push(enc_opfp(0x15, 2, 1, funct3, 12)); // fmin/fmax.d(-0.0, +0.0)
        w.push(enc_opfp(0x71, 0, 12, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x14, 7, 6, funct3, 12)); // fmin/fmax.s(-0.0, +0.0)
        w.push(enc_opfp(0x71, 0, 12, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x15, 5, 4, funct3, 12)); // double sNaN
        w.push(enc_opfp(0x71, 0, 12, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x14, 9, 8, funct3, 12)); // single sNaN
        w.push(enc_opfp(0x71, 0, 12, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
    }

    // FEQ / FLT / FLE + FCLASS (double & single)
    for funct3 in 0..=2u32 {
        w.push(enc_opfp(0x51, 4, 3, funct3, 12)); // double
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x50, 7, 8, funct3, 12)); // single
        emit_fold_u64(&mut w, 11, 12, 13);
    }
    w.push(enc_opfp(0x71, 0, 1, 1, 12)); // fclass.d(-0.0)
    emit_fold_u64(&mut w, 11, 12, 13);
    w.push(enc_opfp(0x70, 0, 9, 1, 12)); // fclass.s(sNaN)
    emit_fold_u64(&mut w, 11, 12, 13);

    // All 18 FCVT instructions
    emit_li64(&mut w, 14, (-123_456i64) as u64);
    for rs2 in 0..=3u32 {
        w.push(enc_opfp(0x60, rs2, 8, 0, 12)); // fcvt.{w,wu,l,lu}.s
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x61, rs2, 3, 0, 12)); // fcvt.{w,wu,l,lu}.d
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x68, rs2, 14, 0, 15)); // fcvt.s.{w,wu,l,lu}
        w.push(enc_opfp(0x71, 0, 15, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
        w.push(enc_opfp(0x69, rs2, 14, 0, 15)); // fcvt.d.{w,wu,l,lu}
        w.push(enc_opfp(0x71, 0, 15, 0, 12));
        emit_fold_u64(&mut w, 11, 12, 13);
    }
    w.push(enc_opfp(0x20, 1, 4, 0, 15)); // fcvt.s.d
    w.push(enc_opfp(0x71, 0, 15, 0, 12));
    emit_fold_u64(&mut w, 11, 12, 13);
    w.push(enc_opfp(0x21, 0, 8, 0, 15)); // fcvt.d.s
    w.push(enc_opfp(0x71, 0, 15, 0, 12));
    emit_fold_u64(&mut w, 11, 12, 13);

    // Unboxed single NaN-boxing test:
    // Write 0x1234_5678_bf80_0000 (upper 32 != 0xffff_ffff, low 32 = -1.0f with bit 31 = 1!)
    // Load via FLD into f20:
    //   - fclass.s f20 MUST see canonical qNaN (bit 9 = 0x200), NOT negative normal!
    //   - fadd.s f21, f20, f7 MUST produce NaN-boxed canonical qNaN 0xffff_ffff_7fc0_0000!
    //   - fmv.x.w x12, f20 MUST transfer raw low 32 bits sign-extended: 0xffff_ffff_bf80_0000!
    //   - fsw f20, 0(x10) MUST store raw low 32 bits: 0xbf80_0000!
    emit_li64(&mut w, 5, 0x1234_5678_bf80_0000u64);
    w.push(enc_s(0, 5, 10, 3, 0x23));
    w.push(enc_fld(20, 10, 0));
    w.push(enc_opfp(0x70, 0, 20, 1, 12)); // fclass.s -> 0x200 (qNaN)
    emit_fold_u64(&mut w, 11, 12, 13);
    w.push(enc_opfp(0x00, 7, 20, 0, 21)); // fadd.s -> 0xffff_ffff_7fc0_0000
    w.push(enc_opfp(0x71, 0, 21, 0, 12));
    emit_fold_u64(&mut w, 11, 12, 13);
    w.push(enc_opfp(0x70, 0, 20, 0, 12)); // fmv.x.w -> 0xffff_ffff_bf80_0000 (sign-ext!)
    emit_fold_u64(&mut w, 11, 12, 13);
    w.push(enc_fsw(20, 10, 8)); // fsw -> raw 0xbf80_0000
    w.push(enc_i(8, 10, 6, 12, 0x03)); // lwu x12, 8(x10) -> 0x0000_0000_bf80_0000
    emit_fold_u64(&mut w, 11, 12, 13);

    // rd == x0 clamping on every GPR-writing FP op: capture x0 immediately
    // after each individual instruction and latch any nonzero sample into x27
    // (outside the 7-bit folded hash) so a later clamped write or hash wrap can
    // never hide an earlier failure.
    w.push(enc_i(0, 0, 0, 27, 0x13)); // x27 = x0 violation latch
    for &op in &[
        enc_opfp(0x51, 4, 4, 2, 0),  // feq.d x0, f4, f4 (result 1)
        enc_opfp(0x71, 0, 4, 1, 0),  // fclass.d x0, f4 (nonzero)
        enc_opfp(0x61, 0, 4, 0, 0),  // fcvt.w.d x0, f4 (42)
        enc_opfp(0x70, 0, 20, 0, 0), // fmv.x.w x0, f20 (nonzero)
        enc_opfp(0x71, 0, 4, 0, 0),  // fmv.x.d x0, f4 (nonzero)
    ] {
        w.push(op);
        w.push(enc_r(0, 0, 0, 0, 12, 0x33)); // add x12, x0, x0 (must read 0!)
        w.push(enc_r(0, 12, 27, 6, 27, 0x33)); // or x27, x27, x12
        emit_fold_u64(&mut w, 11, 12, 13);
    }
    w.push(enc_csr(0x001, 0, 2, 12)); // frflags x12 (unconditional!)
    emit_fold_u64(&mut w, 11, 12, 13);

    w.push(enc_i(0x7f, 11, 7, 11, 0x13));
    // If any x0 sample was nonzero, overwrite exit code with 250 (outside 0..=127).
    w.push(enc_b(8, 0, 27, 0)); // beq x27, x0, +8
    w.push(enc_i(250, 0, 0, 11, 0x13));
    emit_tohost_exit(&mut w, 11);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    let exit = assert_parity_exited(&elf, IsaProfile::Rv64imafdc, 10_000);
    assert_ne!(exit, 250, "x0 clamping violation latched");
}

#[test]
fn fast_path_fp_mstatus_fs_dirty_and_cached_fs_off_trap_parity() {
    // Part A: Verify mstatus.FS stays Clean across non-mutating FP batches
    // (fsw, fsd, fclass, fmv.x.*, exact feq/fcvt.w.d), becomes Dirty on
    // flag-raising GPR-only FP ops (feq.d with sNaN) both on first NV set AND
    // when NV is already set in fflags, and becomes Dirty on FLW.
    // Part B: Cache a helper block (`addi x11, x11, 5; fld f1, 0(x12); ret`)
    // while FS == Dirty, then clear FS to FS_OFF and call the SAME cached block:
    //   B1) With an ALIGNED, READABLE x12 pointing to a distinct sentinel value
    //       (99.0d while f1 holds 2.0d): leading `addi` must retire, `fld` must
    //       trap IllegalInstruction (mcause == 2) without overwriting f1!
    //   B2) With an UNALIGNED x12 (+1): leading `addi` must retire, `fld` must
    //       trap IllegalInstruction (mcause == 2, NOT LoadAddressMisaligned == 4)!
    let mut code = vec![0u32; 0x500];
    let mtvec_off = 0x380; // byte offset 0xe00
    let helper_off = 0x440; // byte offset 0x1100
    let helper_pc = BASE + (helper_off as u64) * 4;

    let mut w = Vec::new();
    // Set mtvec = BASE + mtvec_off * 4
    emit_li64(&mut w, 5, BASE + (mtvec_off as u64) * 4);
    w.push(enc_csr(0x305, 5, 1, 0)); // csrw mtvec, x5

    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_INITIAL);
    w.push(enc_csr(0x003, 0, 1, 0)); // fcsr = 0
    emit_li64(&mut w, 10, BASE + 0x3000);
    // x11 = score: A1(+1) + A2a(+2) + A2b(+8) + A3(+4) + B_warm(+5)
    //              + B1_prefix(+5) + B1_trap(+20) + B1_f1_unchanged(+16)
    //              + B2_prefix(+5) + B2_trap(+20) = 86
    w.push(enc_i(0, 0, 0, 11, 0x13));

    // Seed f1 = 2.0d, f2 = double sNaN, f3 = 2.0f; also store 2.0d at BASE+0x3000
    emit_li64(&mut w, 5, 2.0f64.to_bits());
    w.push(enc_s(0, 5, 10, 3, 0x23));
    w.push(enc_opfp(0x79, 0, 5, 0, 1)); // f1 = 2.0d
    emit_li64(&mut w, 5, 0x7ff0_0000_0000_0001u64);
    w.push(enc_opfp(0x79, 0, 5, 0, 2)); // f2 = sNaN
    emit_li64(&mut w, 5, u64::from(2.0f32.to_bits()));
    w.push(enc_opfp(0x78, 0, 5, 0, 3)); // f3 = 2.0f

    // Part A1: Set FS = Clean, run ONLY non-mutating FP ops in a batch -> FS must stay Clean (2)
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_CLEAN);
    w.push(enc_fsw(3, 10, 8));
    w.push(enc_fsd(1, 10, 16));
    w.push(enc_opfp(0x70, 0, 3, 1, 6)); // fclass.s
    w.push(enc_opfp(0x71, 0, 1, 1, 6)); // fclass.d
    w.push(enc_opfp(0x70, 0, 3, 0, 6)); // fmv.x.w
    w.push(enc_opfp(0x71, 0, 1, 0, 6)); // fmv.x.d
    w.push(enc_opfp(0x51, 1, 1, 2, 6)); // feq.d 2.0 == 2.0 (zero flags)
    w.push(enc_opfp(0x61, 0, 1, 0, 6)); // fcvt.w.d 2.0 -> 2 (zero flags)
    w.push(enc_csr(0x300, 0, 2, 7)); // csrr x7, mstatus
    w.push(enc_i(13, 7, 5, 7, 0x13));
    w.push(enc_i(3, 7, 7, 7, 0x13)); // FS bits (Clean == 2)
    w.push(enc_i(2, 0, 0, 8, 0x13));
    w.push(enc_b(8, 8, 7, 1)); // bne -> skip +1
    w.push(enc_i(1, 11, 0, 11, 0x13)); // +1

    // Part A2a: Set FS = Clean, run `feq.d` on sNaN (GPR-only, raises NV) -> FS must become Dirty (3)
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_CLEAN);
    w.push(enc_opfp(0x51, 2, 1, 2, 6)); // feq.d x6, f1, f2 (sNaN -> NV!)
    w.push(enc_csr(0x300, 0, 2, 7));
    w.push(enc_i(13, 7, 5, 7, 0x13));
    w.push(enc_i(3, 7, 7, 7, 0x13)); // Dirty == 3
    w.push(enc_i(3, 0, 0, 8, 0x13));
    w.push(enc_b(8, 8, 7, 1));
    w.push(enc_i(2, 11, 0, 11, 0x13)); // +2

    // Part A2b: Restore FS = Clean while LEAVING NV already set in fflags, then
    // repeat `feq.d` on sNaN -> nonzero accrual must STILL dirty FS even though
    // fflags value did not change!
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_CLEAN);
    w.push(enc_opfp(0x51, 2, 1, 2, 6)); // feq.d x6, f1, f2 (NV already set!)
    w.push(enc_csr(0x300, 0, 2, 7));
    w.push(enc_i(13, 7, 5, 7, 0x13));
    w.push(enc_i(3, 7, 7, 7, 0x13)); // Dirty == 3
    w.push(enc_i(3, 0, 0, 8, 0x13));
    w.push(enc_b(8, 8, 7, 1));
    w.push(enc_i(8, 11, 0, 11, 0x13)); // +8

    // Part A3: Set FS = Clean, run `flw` (no flags, writes FPR) -> FS must become Dirty (3)
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_CLEAN);
    w.push(enc_flw(4, 10, 8));
    w.push(enc_csr(0x300, 0, 2, 7));
    w.push(enc_i(13, 7, 5, 7, 0x13));
    w.push(enc_i(3, 7, 7, 7, 0x13));
    w.push(enc_i(3, 0, 0, 8, 0x13));
    w.push(enc_b(8, 8, 7, 1));
    w.push(enc_i(4, 11, 0, 11, 0x13)); // +4

    // Part B: Call helper at helper_pc while FS == Dirty and x12 aligned (caches block!)
    emit_li64(&mut w, 13, helper_pc);
    w.push(enc_i(0, 10, 0, 12, 0x13)); // x12 = BASE + 0x3000 (aligned, holds 2.0d)
    w.push(enc_i(0, 13, 0, 1, 0x67)); // jalr x1, 0(x13) -> +5, caches block, f1 = 2.0d

    // Part B1: Overwrite [BASE + 0x3000] with distinct 99.0d (still ALIGNED & READABLE!),
    // clear FS = FS_OFF, and call the SAME cached block!
    // Must retire +5, trap mcause == 2 at fld (handler adds +20 and skips fld -> ret),
    // and leave f1 == 2.0d (NOT 99.0d)!
    emit_li64(&mut w, 5, 99.0f64.to_bits());
    w.push(enc_s(0, 5, 10, 3, 0x23)); // [BASE + 0x3000] = 99.0d
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_OFF);
    w.push(enc_i(0, 10, 0, 12, 0x13)); // x12 = BASE + 0x3000 (ALIGNED, readable!)
    w.push(enc_i(0, 13, 0, 1, 0x67)); // jalr -> +5 prefix, fld traps (+20), mret skips fld -> ret

    // Re-enable FS = Clean to inspect f1: must still hold 2.0d, NOT 99.0d!
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_CLEAN);
    w.push(enc_opfp(0x71, 0, 1, 0, 7)); // fmv.x.d x7, f1
    emit_li64(&mut w, 8, 2.0f64.to_bits());
    w.push(enc_b(8, 8, 7, 1)); // bne -> skip +16
    w.push(enc_i(16, 11, 0, 11, 0x13)); // +16

    // Part B2: Clear FS = FS_OFF and make x12 UNALIGNED (+1), then call the SAME cached block!
    // Must retire +5 and trap mcause == 2 (IllegalInstruction, NOT 4 LoadAddressMisaligned)!
    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_OFF);
    w.push(enc_i(1, 10, 0, 12, 0x13)); // x12 = BASE + 0x3001 (unaligned!)
    w.push(enc_i(0, 13, 0, 1, 0x67)); // jalr -> +5 prefix, fld traps (+20), mret skips fld -> ret

    emit_tohost_exit_addr(&mut w, TOHOST, 11);

    assert!(w.len() < mtvec_off);
    code[..w.len()].copy_from_slice(&w);

    // Helper @ helper_pc:
    //   0x00: addi x11, x11, 5
    //   0x04: fld  f1, 0(x12)
    //   0x08: jalr x0, 0(x1)
    let helper = [
        enc_i(5, 11, 0, 11, 0x13),
        enc_fld(1, 12, 0),
        enc_i(0, 1, 0, 0, 0x67),
    ];
    code[helper_off..helper_off + helper.len()].copy_from_slice(&helper);

    // Trap handler @ mtvec_off:
    //   Verify mcause == 2 (IllegalInstruction) and mepc == helper_pc + 4.
    //   If both match, x11 += 20; else poison x11 = 250. Advance mepc += 4 and mret!
    let mut h = vec![
        enc_csr(0x342, 0, 2, 20), // mcause
        enc_i(2, 0, 0, 21, 0x13),
        enc_b(24, 21, 20, 1),     // bne -> fail
        enc_csr(0x341, 0, 2, 20), // mepc
    ];
    emit_li64(&mut h, 21, helper_pc + 4);
    h.push(enc_b(12, 21, 20, 1)); // bne -> fail
    h.push(enc_i(20, 11, 0, 11, 0x13)); // +20
    h.push(enc_j(8, 0));
    h.push(enc_i(250, 0, 0, 11, 0x13)); // fail marker
    h.push(enc_csr(0x341, 0, 2, 20)); // mepc
    h.push(enc_i(4, 20, 0, 20, 0x13)); // skip trapping fld -> helper's ret
    h.push(enc_csr(0x341, 20, 1, 0)); // csrw mepc
    h.push(0x3020_0073); // mret
    code[mtvec_off..mtvec_off + h.len()].copy_from_slice(&h);

    let elf = build_elf_bytes(&words_to_bytes(&code));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 10_000, Some(86));
}

#[test]
fn fast_path_fp_dynamic_and_static_rounding_modes_parity() {
    // 1) Tests dynamic rm = 7 across all 5 legal fcsr.frm modes (0..=4) on fcvt.w.d(±1.5).
    // 2) Seeds f4 with sentinel 0x1234_5678_9abc_def0 and fflags = 0, then tests
    //    all reserved dynamic frm values (5, 6, 7) on both `fcvt.d.s` and `fadd.d`
    //    AND both reserved static rm values (5, 6) on `fadd.d` (8 traps total).
    //    After every trap, verifies FS stayed Clean, fflags remained 0, and f4's
    //    full 64 bits remained unchanged!
    const SENTINEL: u64 = 0x1234_5678_9abc_def0;
    let mut code = vec![0u32; 0x500];
    let mtvec_off = 0x400; // byte offset 0x1000

    let mut w = Vec::new();
    emit_li64(&mut w, 5, BASE + (mtvec_off as u64) * 4);
    w.push(enc_csr(0x305, 5, 1, 0)); // csrw mtvec, x5

    emit_set_mstatus_fs(&mut w, 5, mstatus::FS_INITIAL);
    w.push(enc_csr(0x003, 0, 1, 0)); // fcsr = 0
    w.push(enc_i(0, 0, 0, 11, 0x13)); // x11 = accumulator
    w.push(enc_i(0, 0, 0, 25, 0x13)); // x25 = illegal-trap counter (expected 8)
    w.push(enc_i(0, 0, 0, 26, 0x13)); // x26 = preservation check counter (expected 8)

    // f1 = 1.5d, f2 = -1.5d, f3 = 1.5f, f4 = SENTINEL
    emit_li64(&mut w, 5, 1.5f64.to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 1));
    emit_li64(&mut w, 5, (-1.5f64).to_bits());
    w.push(enc_opfp(0x79, 0, 5, 0, 2));
    emit_li64(&mut w, 5, u64::from(1.5f32.to_bits()));
    w.push(enc_opfp(0x78, 0, 5, 0, 3));
    emit_li64(&mut w, 19, SENTINEL); // x19 holds SENTINEL for comparisons
    w.push(enc_opfp(0x79, 0, 19, 0, 4)); // f4 = SENTINEL

    // Loop over frm = 0..=4 (RNE, RTZ, RDN, RUP, RMM):
    for frm in 0..=4u32 {
        w.push(enc_i(frm as i32, 0, 0, 6, 0x13));
        w.push(enc_csr(0x002, 6, 1, 0)); // fsrm x0, x6
        w.push(enc_opfp(0x61, 0, 1, 7, 7)); // fcvt.w.d x7, f1, dyn
        w.push(enc_opfp(0x61, 0, 2, 7, 8)); // fcvt.w.d x8, f2, dyn
        w.push(enc_r(0, 7, 11, 0, 11, 0x33)); // x11 += x7
        w.push(enc_r(0, 8, 11, 4, 11, 0x33)); // x11 ^= x8
    }

    // Clear fflags = 0 before testing illegal rounding traps.
    w.push(enc_csr(0x001, 0, 1, 0)); // fsflags x0, x0

    // Helper closure: emit an illegal FP instruction under FS = Clean and verify
    // FS stayed Clean, fflags == 0, and f4 == SENTINEL (x26 += 1 on full match).
    let emit_check_preserved = |w: &mut Vec<u32>, illegal_insn: u32| {
        emit_set_mstatus_fs(w, 5, mstatus::FS_CLEAN);
        w.push(illegal_insn);
        // Check FS == Clean (2):
        w.push(enc_csr(0x300, 0, 2, 7));
        w.push(enc_i(13, 7, 5, 7, 0x13));
        w.push(enc_i(3, 7, 7, 7, 0x13));
        w.push(enc_i(2, 0, 0, 8, 0x13));
        w.push(enc_b(24, 8, 7, 1)); // bne -> skip +1
                                    // Check fflags == 0:
        w.push(enc_csr(0x001, 0, 2, 7)); // frflags x7
        w.push(enc_b(16, 0, 7, 1)); // bne x7, x0 -> skip +1
                                    // Check f4 == SENTINEL (fmv.x.d does not dirty FS):
        w.push(enc_opfp(0x71, 0, 4, 0, 7)); // fmv.x.d x7, f4
        w.push(enc_b(8, 19, 7, 1)); // bne x7, x19 -> skip +1
        w.push(enc_i(1, 26, 0, 26, 0x13)); // x26 += 1
    };

    // Reserved dynamic frm = 5, 6, 7 on both fcvt.d.s (rm=7) and fadd.d (rm=7) (6 traps):
    for bad_frm in [5i32, 6, 7] {
        w.push(enc_i(bad_frm, 0, 0, 6, 0x13));
        w.push(enc_csr(0x002, 6, 1, 0)); // fsrm = bad_frm
        emit_check_preserved(&mut w, enc_opfp(0x21, 0, 3, 7, 4)); // fcvt.d.s f4, f3, dyn
        emit_check_preserved(&mut w, enc_opfp(0x01, 2, 1, 7, 4)); // fadd.d f4, f1, f2, dyn
    }

    // Restore legal frm = 0, then test static reserved rm = 5 and rm = 6 on fadd.d (2 traps):
    w.push(enc_csr(0x002, 0, 1, 0)); // fsrm = 0
    emit_check_preserved(&mut w, enc_opfp(0x01, 2, 1, 5, 4)); // static rm = 5
    emit_check_preserved(&mut w, enc_opfp(0x01, 2, 1, 6, 4)); // static rm = 6

    // Verify x25 == 8 and x26 == 8; poison exit code to 250 (outside 0..=127)
    // on any mismatch so a shared preservation failure cannot pass!
    w.push(enc_r(0, 25, 11, 0, 11, 0x33));
    w.push(enc_r(0, 26, 11, 0, 11, 0x33));
    w.push(enc_i(0x7f, 11, 7, 11, 0x13));
    w.push(enc_i(8, 0, 0, 8, 0x13));
    w.push(enc_b(12, 8, 25, 1)); // bne x25, 8 -> fail
    w.push(enc_b(8, 8, 26, 1)); // bne x26, 8 -> fail
    w.push(enc_j(8, 0));
    w.push(enc_i(250, 0, 0, 11, 0x13)); // fail marker (never aliases 12)
    emit_tohost_exit_addr(&mut w, TOHOST, 11);

    assert!(w.len() < mtvec_off);
    code[..w.len()].copy_from_slice(&w);

    // Trap handler: verify mcause == 2, increment x25, advance mepc += 4, mret.
    let mut h = vec![
        enc_csr(0x342, 0, 2, 20), // mcause
        enc_i(2, 0, 0, 21, 0x13),
        enc_b(12, 21, 20, 1),      // bne -> fail
        enc_i(1, 25, 0, 25, 0x13), // x25 += 1
        enc_j(8, 0),
        enc_i(100, 25, 0, 25, 0x13), // poison x25 on wrong mcause
        enc_csr(0x341, 0, 2, 20),    // mepc
        enc_i(4, 20, 0, 20, 0x13),   // mepc += 4
        enc_csr(0x341, 20, 1, 0),    // csrw mepc
        0x3020_0073,                 // mret
    ];
    emit_tohost_exit_addr(&mut h, TOHOST, 25); // unreachable safety net
    code[mtvec_off..mtvec_off + h.len()].copy_from_slice(&h);

    let elf = build_elf_bytes(&words_to_bytes(&code));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 20_000, Some(12));
}

#[test]
fn fast_path_fp_zcd_compressed_and_non_fp_profile_parity() {
    // Part A: Under Rv64imafdc, execute a loop using all four Zcd 16-bit
    // instructions (`c.fld`, `c.fsd`, `c.fldsp`, `c.fsdsp`) mixed with `fadd.d`.
    let mut bytes = Vec::new();
    let mut prologue = Vec::new();
    emit_set_mstatus_fs(&mut prologue, 5, mstatus::FS_INITIAL);
    emit_li64(&mut prologue, 8, BASE + 0x3000); // x8 (s0 / rs1'=0) = buffer
    emit_li64(&mut prologue, 2, BASE + 0x3100); // x2 (sp) = stack buffer
    emit_li64(&mut prologue, 5, 1.25f64.to_bits());
    prologue.push(enc_s(0, 5, 8, 3, 0x23)); // [x8 + 0] = 1.25
    emit_li64(&mut prologue, 5, 0.5f64.to_bits());
    prologue.push(enc_s(8, 5, 2, 3, 0x23)); // [sp + 8] = 0.5
    prologue.push(enc_i(30, 0, 0, 9, 0x13)); // x9 = 30 iterations
    bytes.extend_from_slice(&words_to_bytes(&prologue));

    // Loop body with Zcd 16-bit ops:
    let loop_byte_off = bytes.len();
    // c.fld f8 (rd'=0), 0(x8)
    bytes.extend_from_slice(&enc_c_fld(0, 0, 0).to_le_bytes());
    // c.fldsp f9, 8(x2)
    bytes.extend_from_slice(&enc_c_fldsp(9, 8).to_le_bytes());
    // fadd.d f8, f8, f9 (32-bit)
    bytes.extend_from_slice(&enc_opfp(0x01, 9, 8, 0, 8).to_le_bytes());
    // c.fsd f8 (rs2'=0), 0(x8)
    bytes.extend_from_slice(&enc_c_fsd(0, 0, 0).to_le_bytes());
    // c.fsdsp f8, 16(x2)
    bytes.extend_from_slice(&enc_c_fsdsp(8, 16).to_le_bytes());
    // addi x9, x9, -1
    bytes.extend_from_slice(&enc_i(-1, 9, 0, 9, 0x13).to_le_bytes());
    let back_off = -((bytes.len() - loop_byte_off) as i32);
    bytes.extend_from_slice(&enc_b(back_off, 0, 9, 1).to_le_bytes());

    // After 30 iterations: 1.25 + 30 * 0.5 = 16.25 -> fcvt.w.d -> 16!
    // Verify both [x8+0] and [sp+16] hold 16.25.
    let mut epilogue = vec![
        enc_fld(10, 8, 0),
        enc_fld(11, 2, 16),
        enc_opfp(0x01, 11, 10, 0, 10), // 16.25 + 16.25 = 32.5
        enc_opfp(0x61, 0, 10, 1, 11),  // fcvt.w.d RTZ -> 32
    ];
    emit_tohost_exit_addr(&mut epilogue, TOHOST, 11);
    bytes.extend_from_slice(&words_to_bytes(&epilogue));

    let elf = build_elf_bytes(&bytes);
    assert_parity(&elf, IsaProfile::Rv64imafdc, 10_000, Some(32));

    // Part B: Under Rv64imac (no F/D/Zcd), a block containing `c.fld` must trap
    // IllegalInstruction (mcause == 2) without executing the FP load.
    let mut non_fp = vec![0u8; 0x900];
    let mut main = Vec::new();
    emit_li64(&mut main, 5, BASE + 0x800);
    main.push(enc_csr(0x305, 5, 1, 0)); // mtvec = BASE + 0x800
    emit_li64(&mut main, 8, BASE + 0x3000);
    main.push(enc_i(7, 0, 0, 11, 0x13)); // x11 = 7
    let mut main_bytes = words_to_bytes(&main);
    main_bytes.extend_from_slice(&enc_c_fld(0, 0, 0).to_le_bytes()); // illegal under imac!
    main_bytes.extend_from_slice(&enc_i(99, 0, 0, 11, 0x13).to_le_bytes());
    non_fp[..main_bytes.len()].copy_from_slice(&main_bytes);

    let mut handler = vec![
        enc_csr(0x342, 0, 2, 20), // mcause
        enc_i(2, 0, 0, 21, 0x13),
        enc_b(12, 21, 20, 1),
        enc_i(10, 11, 0, 11, 0x13), // x11 = 7 + 10 = 17
        enc_j(8, 0),
        enc_i(250, 0, 0, 11, 0x13),
    ];
    emit_tohost_exit_addr(&mut handler, TOHOST, 11);
    let hbytes = words_to_bytes(&handler);
    non_fp[0x800..0x800 + hbytes.len()].copy_from_slice(&hbytes);

    assert_parity(
        &build_elf_bytes(&non_fp),
        IsaProfile::Rv64imac,
        5_000,
        Some(17),
    );
}

#[test]
fn fast_path_sv39_fp_loop_tohost_and_alias_smc_parity() {
    // S-mode Sv39 paged execution with mstatus.FS = Initial:
    //   1) Runs a tight S-mode FP loop (fld, fmadd.d, fadd.s, fsd).
    //   2) Warms VA1 (RWX) and VA2 (RX) aliasing HELPER_PA, then patches
    //      HELPER_PA via an FP store (`fsw`!) through VA1 to prove FP stores
    //      trigger virtual-alias SMC invalidation.
    //   3) Warms TOHOST_VA Store TLB, then writes `(1 << 63) | exit_code` via
    //      `fsd` (FP store!) through TOHOST_VA inside the fast batch!
    const ROOT_PA: u64 = BASE + 0x1_0000;
    const MID_PA: u64 = BASE + 0x1_1000;
    const LEAF_PA: u64 = BASE + 0x1_2000;
    const MAIN_PA: u64 = BASE + 0x2_0000;
    const DATA_PA: u64 = BASE + 0x2_1000;
    const HELPER_PA: u64 = BASE + 0x2_2000;
    const MTVEC_PA: u64 = BASE + 0x0_0800;
    const MAIN_VA: u64 = 0x1_0000;
    const DATA_VA: u64 = 0x2_0000;
    const VA1: u64 = 0x3_0000;
    const VA2: u64 = 0x4_0000;
    const TOHOST_VA: u64 = 0x5_0000;

    let mut img = Sv39Image::new();
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        MAIN_VA,
        MAIN_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        DATA_VA,
        DATA_PA,
        flags::R | flags::W | flags::A | flags::D,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        VA1,
        HELPER_PA,
        flags::R | flags::W | flags::X | flags::A | flags::D,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        VA2,
        HELPER_PA,
        flags::R | flags::X | flags::A,
    );
    img.map_4k(
        ROOT_PA,
        MID_PA,
        LEAF_PA,
        TOHOST_VA,
        TOHOST,
        flags::R | flags::W | flags::A | flags::D,
    );

    // Seed FP data page: [0]=1.0d, [8]=2.0d, [16]=0.5d
    img.write_u64(DATA_PA, 1.0f64.to_bits());
    img.write_u64(DATA_PA + 8, 2.0f64.to_bits());
    img.write_u64(DATA_PA + 16, 0.5f64.to_bits());

    // Boot M -> S with mstatus.FS = Initial
    let mut boot = Vec::new();
    emit_m_to_mode(
        &mut boot,
        ROOT_PA >> 12,
        MAIN_VA,
        MTVEC_PA,
        (1u64 << mstatus::MPP_SHIFT) | mstatus::FS_INITIAL,
    );
    img.write_words(BASE, &boot);

    // Helper @ HELPER_PA:
    //   0x00: addi x11, x11, 10   (patched via FSW through VA1 to `addi x11, x11, 40`!)
    //   0x04: jalr x0, 0(x1)
    let helper = [enc_i(10, 11, 0, 11, 0x13), enc_i(0, 1, 0, 0, 0x67)];
    img.write_words(HELPER_PA, &helper);
    let patched = enc_i(40, 11, 0, 11, 0x13);

    let mut w = Vec::new();
    emit_li64(&mut w, 10, DATA_VA);
    emit_li64(&mut w, 12, VA1);
    emit_li64(&mut w, 13, VA2);
    emit_li64(&mut w, 14, TOHOST_VA);

    // 1) Sv39 S-mode FP loop: 20 iterations of f1 = f1 * 1.0 + 0.5 (starts at 2.0 -> ends at 12.0)
    w.push(enc_fld(1, 10, 8)); // f1 = 2.0
    w.push(enc_fld(2, 10, 0)); // f2 = 1.0
    w.push(enc_fld(3, 10, 16)); // f3 = 0.5
    w.push(enc_i(20, 0, 0, 5, 0x13)); // x5 = 20
    let lp = w.len();
    w.push(enc_r4(3, 1, 2, 1, 0, 1, 0x43)); // fmadd.d f1, f1, f2, f3
    w.push(enc_fsd(1, 10, 24));
    w.push(enc_fld(1, 10, 24));
    w.push(enc_i(-1, 5, 0, 5, 0x13));
    w.push(enc_b(-(((w.len() - lp) * 4) as i32), 0, 5, 1));
    w.push(enc_opfp(0x61, 0, 1, 1, 11)); // fcvt.w.d RTZ -> x11 = 12

    // 2) Warm VA1 Store TLB with an FP store (`fsw`) to unused offset 0x100,
    //    call VA2 (x11 += 10 -> 22, caches HELPER_PA), patch HELPER_PA+0 via `fsw`
    //    through warm VA1, call VA2 again (x11 += 40 -> 62)!
    emit_li64(&mut w, 6, u64::from(patched));
    w.push(enc_opfp(0x78, 0, 6, 0, 4)); // fmv.w.x f4, patched
    w.push(enc_fsw(4, 12, 0x100)); // warm VA1 Store TLB
    w.push(enc_i(0, 13, 0, 1, 0x67)); // call VA2 (+10 -> 22)
    w.push(enc_fsw(4, 12, 0)); // virtual-alias SMC via FSW!
    w.push(enc_i(0, 13, 0, 1, 0x67)); // call VA2 (+40 -> 62)

    // 3) Warm TOHOST_VA Store TLB with a non-command `fsd` (0x1234), then exit
    //    via `fsd` writing `(1 << 63) | 62` directly through warm TOHOST_VA!
    emit_li64(&mut w, 6, 0x1234);
    w.push(enc_opfp(0x79, 0, 6, 0, 5)); // f5 = 0x1234
    w.push(enc_fsd(5, 14, 0)); // warm TOHOST_VA Store TLB
    w.push(enc_i(1, 0, 0, 6, 0x13));
    w.push(enc_i(63, 6, 1, 6, 0x13));
    w.push(enc_r(0, 11, 6, 6, 6, 0x33)); // x6 = (1 << 63) | 62
    w.push(enc_opfp(0x79, 0, 6, 0, 6)); // fmv.d.x f6, x6
    w.push(enc_fsd(6, 14, 0)); // exit via FSD to TOHOST_VA!
    w.push(enc_i(99, 0, 0, 11, 0x13)); // must never execute
    img.write_words(MAIN_PA, &w);

    assert_parity(&img.build_elf(), IsaProfile::Rv64imafdc, 10_000, Some(62));
}

// ---------------------------------------------------------------------------
// P1-1: Deterministic randomized + edge-case A/B differential parity tests
// (single-step vs `RiscvCore::run_fast_batch_on_ram`)
// ---------------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn choose(&mut self, len: usize) -> usize {
        (self.next_u64() as usize) % len
    }
}

const EDGE_OPERAND_POOL: &[u64] = &[
    0,
    1,
    2,
    31,
    32,
    63,
    64,
    u64::MAX,                 // -1
    i64::MIN as u64,          // 0x8000_0000_0000_0000
    i64::MAX as u64,          // 0x7FFF_FFFF_FFFF_FFFF
    (i32::MIN as i64) as u64, // 0xFFFF_FFFF_8000_0000 (sign-ext i32::MIN)
    (i32::MIN as u32) as u64, // 0x0000_0000_8000_0000 (zero-ext i32::MIN)
    i32::MAX as u64,          // 0x0000_0000_7FFF_FFFF
    0xFFFF_FFFF_7FFF_FFFFu64, // sign-ext upper + i32::MAX lower
    0xFFFF_FFFFu64,           // u32::MAX
    0xFFFF_FFFF_FFFF_FFFEu64, // -2
    0x8000_0000_0000_0001u64, // i64::MIN + 1
    0xDEAD_BEEF_0000_001Fu64, // upper garbage + low shamt 31
    0xCAFE_BABE_0000_0020u64, // upper garbage + low shamt 32
    0x1234_5678_0000_003Fu64, // upper garbage + low shamt 63
];

const SHIFT_AMTS_64: &[u32] = &[0, 1, 31, 32, 63];
const SHIFT_AMTS_32: &[u32] = &[0, 1, 15, 31];

fn enc_shift_imm64(funct7_hi: u32, shamt: u32, rs1: u32, funct3: u32, rd: u32) -> u32 {
    (funct7_hi << 25) | ((shamt & 0x3f) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x13
}

fn enc_shift_imm32(funct7: u32, shamt: u32, rs1: u32, funct3: u32, rd: u32) -> u32 {
    (funct7 << 25) | ((shamt & 0x1f) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x1b
}

#[test]
fn fast_path_randomized_rv64im_differential_parity() {
    use ruscv_sim::ext::testing::{assert_fast_vs_single_step_parity, ExtensionParityCase};

    let mut rng = SplitMix64(0x5EED_C0DE_641D_1A2B);

    // Every base RV64I ALU/shift/OP-32/OP-IMM-32/upper-imm/branch and RV64M opcode.
    // (opcode, funct3, funct7) for R-type ops in Op (0x33) and Op32 (0x3b).
    const R_OPS: &[(u32, u32, u32)] = &[
        // RV64I Op
        (0x33, 0b000, 0x00), // ADD
        (0x33, 0b000, 0x20), // SUB
        (0x33, 0b001, 0x00), // SLL
        (0x33, 0b010, 0x00), // SLT
        (0x33, 0b011, 0x00), // SLTU
        (0x33, 0b100, 0x00), // XOR
        (0x33, 0b101, 0x00), // SRL
        (0x33, 0b101, 0x20), // SRA
        (0x33, 0b110, 0x00), // OR
        (0x33, 0b111, 0x00), // AND
        // RV64I Op32
        (0x3b, 0b000, 0x00), // ADDW
        (0x3b, 0b000, 0x20), // SUBW
        (0x3b, 0b001, 0x00), // SLLW
        (0x3b, 0b101, 0x00), // SRLW
        (0x3b, 0b101, 0x20), // SRAW
        // RV64M Op
        (0x33, 0b000, 0x01), // MUL
        (0x33, 0b001, 0x01), // MULH
        (0x33, 0b010, 0x01), // MULHSU
        (0x33, 0b011, 0x01), // MULHU
        (0x33, 0b100, 0x01), // DIV
        (0x33, 0b101, 0x01), // DIVU
        (0x33, 0b110, 0x01), // REM
        (0x33, 0b111, 0x01), // REMU
        // RV64M Op32
        (0x3b, 0b000, 0x01), // MULW
        (0x3b, 0b100, 0x01), // DIVW
        (0x3b, 0b101, 0x01), // DIVUW
        (0x3b, 0b110, 0x01), // REMW
        (0x3b, 0b111, 0x01), // REMUW
    ];
    const IMM_ALU_F3: &[u32] = &[0b000, 0b010, 0b011, 0b100, 0b110, 0b111];
    const BRANCH_F3: &[u32] = &[0b000, 0b001, 0b100, 0b101, 0b110, 0b111];
    const IMM12_EDGE: &[i32] = &[0, 1, -1, 127, -128, 2047, -2048];
    const IMM20_EDGE: &[u32] = &[0, 1, 0x7_FFFF, 0x8_0000, 0xF_FFFF, 0x1_2345];

    for trial in 0..32usize {
        let mut initial_regs = [0u64; 32];
        for reg in initial_regs.iter_mut().skip(1) {
            *reg = if rng.next_u64() & 1 == 0 {
                EDGE_OPERAND_POOL[rng.choose(EDGE_OPERAND_POOL.len())]
            } else {
                rng.next_u64()
            };
        }

        let mut words = Vec::with_capacity(260);
        let target_len = 240usize;
        while words.len() < target_len {
            let rd = if rng.next_u64().is_multiple_of(10) {
                0
            } else {
                (rng.next_u64() as u32 % 31) + 1
            };
            let rs1 = rng.next_u64() as u32 % 32;
            let rs2 = rng.next_u64() as u32 % 32;
            let kind = rng.choose(100);

            if kind < 52 {
                let (opcode, f3, f7) = R_OPS[rng.choose(R_OPS.len())];
                words.push(enc_r(f7, rs2, rs1, f3, rd, opcode));
            } else if kind < 70 {
                let f3 = IMM_ALU_F3[rng.choose(IMM_ALU_F3.len())];
                let imm = if rng.next_u64() & 1 == 0 {
                    IMM12_EDGE[rng.choose(IMM12_EDGE.len())]
                } else {
                    ((rng.next_u64() as i32) << 20) >> 20
                };
                words.push(enc_i(imm, rs1, f3, rd, 0x13));
            } else if kind < 78 {
                let shamt = SHIFT_AMTS_64[rng.choose(SHIFT_AMTS_64.len())];
                let insn = match rng.choose(3) {
                    0 => enc_shift_imm64(0x00, shamt, rs1, 0b001, rd), // SLLI
                    1 => enc_shift_imm64(0x00, shamt, rs1, 0b101, rd), // SRLI
                    _ => enc_shift_imm64(0x20, shamt, rs1, 0b101, rd), // SRAI
                };
                words.push(insn);
            } else if kind < 86 {
                let shamt = SHIFT_AMTS_32[rng.choose(SHIFT_AMTS_32.len())];
                let imm12 = if rng.next_u64() & 1 == 0 {
                    IMM12_EDGE[rng.choose(IMM12_EDGE.len())]
                } else {
                    ((rng.next_u64() as i32) << 20) >> 20
                };
                let insn = match rng.choose(4) {
                    0 => enc_i(imm12, rs1, 0b000, rd, 0x1b),           // ADDIW
                    1 => enc_shift_imm32(0x00, shamt, rs1, 0b001, rd), // SLLIW
                    2 => enc_shift_imm32(0x00, shamt, rs1, 0b101, rd), // SRLIW
                    _ => enc_shift_imm32(0x20, shamt, rs1, 0b101, rd), // SRAIW
                };
                words.push(insn);
            } else if kind < 92 {
                let imm20 = if rng.next_u64() & 1 == 0 {
                    IMM20_EDGE[rng.choose(IMM20_EDGE.len())]
                } else {
                    (rng.next_u64() as u32) & 0xF_FFFF
                };
                let opcode = if rng.next_u64() & 1 == 0 { 0x37 } else { 0x17 }; // LUI / AUIPC
                words.push(enc_u(imm20, rd, opcode));
            } else if words.len() + 4 < target_len {
                // Forward branch skipping 2 or 3 instructions so both taken & not-taken
                // produce distinct architectural state without creating loops.
                let f3 = BRANCH_F3[rng.choose(BRANCH_F3.len())];
                let skip = (rng.choose(2) + 2) as i32; // +8 or +12 bytes
                let b_rs2 = if rng.next_u64().is_multiple_of(3) {
                    rs1
                } else {
                    rs2
                };
                words.push(enc_b(skip * 4, b_rs2, rs1, f3));
            } else {
                words.push(enc_i(1, rs1, 0, rd, 0x13));
            }
        }

        // Append a small counted backward-branch loop so negative branch offsets
        // and multi-block backward control flow are also differentially verified.
        words.push(enc_i(5, 0, 0, 31, 0x13)); // addi x31, x0, 5
        words.push(enc_r(0x00, 31, 1, 0b000, 1, 0x33)); // add x1, x1, x31
        words.push(enc_i(-1, 31, 0b000, 31, 0x13)); // addi x31, x31, -1
        words.push(enc_b(-8, 0, 31, 0b001)); // bne x31, x0, -8

        let isa = if trial % 2 == 0 {
            IsaProfile::Rv64imafdc
        } else {
            IsaProfile::Rva23Scalar
        };
        let test_sv39 = trial < 4;

        let summary = assert_fast_vs_single_step_parity(&ExtensionParityCase {
            isa,
            initial_regs,
            program_bytes: ExtensionParityCase::encode_words(&words),
            expect_fast_batch_exec: true,
            test_sv39,
            ..Default::default()
        });

        assert!(
            summary.bare_fast_batch_executed > 0,
            "trial {trial}: expected run_fast_batch_on_ram to execute instructions"
        );
        if test_sv39 {
            assert!(
                summary.sv39_fast_batch_executed > 0,
                "trial {trial}: expected Sv39 run_fast_batch_on_ram to execute instructions"
            );
        }
        assert_eq!(
            summary.regs[0], 0,
            "trial {trial}: x0 immutability violated"
        );
        assert_ne!(summary.minstret, 0);
        assert_ne!(summary.mcycle, 0);
    }
}

#[test]
fn fast_path_exhaustive_rv64im_edge_case_differential_parity() {
    use ruscv_sim::ext::testing::{assert_fast_vs_single_step_parity, ExtensionParityCase};

    // Focused edge pool covering 0, 1, -1, i64::{MIN,MAX}, i32::{MIN,MAX},
    // u32::MAX, u64::MAX, and shift boundary amounts 0/1/31/32/63.
    const EDGE_PAIR_POOL: &[u64] = &[
        0,
        1,
        u64::MAX,                 // -1
        i64::MIN as u64,          // 0x8000_0000_0000_0000
        i64::MAX as u64,          // 0x7FFF_FFFF_FFFF_FFFF
        (i32::MIN as i64) as u64, // 0xFFFF_FFFF_8000_0000
        (i32::MIN as u32) as u64, // 0x0000_0000_8000_0000
        i32::MAX as u64,          // 0x0000_0000_7FFF_FFFF
        0xFFFF_FFFFu64,           // u32::MAX
        31,
        32,
        63,
    ];

    // Build a shared instruction template using x1 = a, x2 = b as read-only inputs,
    // x30 as a scratch-RAM base pointer (so every value-producing op is stored to its
    // own 8-byte RAM slot and compared bit-for-bit at end_pc without clobbering),
    // and x0 companion encodings (testing rd == x0 immutability).
    let enc_sd = |imm: i32, rs2: u32, rs1: u32| -> u32 {
        let u = (imm as u32) & 0xFFF;
        let imm_11_5 = (u >> 5) & 0x7F;
        let imm_4_0 = u & 0x1F;
        (imm_11_5 << 25) | (rs2 << 20) | (rs1 << 15) | (0b011 << 12) | (imm_4_0 << 7) | 0x23
    };
    let mut template = Vec::new();
    let mut dst = 3u32;
    let mut next_rd = || {
        let r = dst;
        dst = if dst == 29 { 3 } else { dst + 1 };
        r
    };
    let mut slot_offset = 0i32;
    let mut emit_store_slot = |tmpl: &mut Vec<u32>, rd: u32| {
        assert!(
            slot_offset <= 2040,
            "scratch slot offset exceeds 12-bit imm"
        );
        tmpl.push(enc_sd(slot_offset, rd, 30));
        slot_offset += 8;
    };

    // All 28 RV64I + RV64M R-type ops (both normal rd + RAM slot and rd = x0):
    const ALL_R_OPS: &[(u32, u32, u32)] = &[
        (0x33, 0b000, 0x00),
        (0x33, 0b000, 0x20),
        (0x33, 0b001, 0x00),
        (0x33, 0b010, 0x00),
        (0x33, 0b011, 0x00),
        (0x33, 0b100, 0x00),
        (0x33, 0b101, 0x00),
        (0x33, 0b101, 0x20),
        (0x33, 0b110, 0x00),
        (0x33, 0b111, 0x00),
        (0x3b, 0b000, 0x00),
        (0x3b, 0b000, 0x20),
        (0x3b, 0b001, 0x00),
        (0x3b, 0b101, 0x00),
        (0x3b, 0b101, 0x20),
        (0x33, 0b000, 0x01),
        (0x33, 0b001, 0x01),
        (0x33, 0b010, 0x01),
        (0x33, 0b011, 0x01),
        (0x33, 0b100, 0x01),
        (0x33, 0b101, 0x01),
        (0x33, 0b110, 0x01),
        (0x33, 0b111, 0x01),
        (0x3b, 0b000, 0x01),
        (0x3b, 0b100, 0x01),
        (0x3b, 0b101, 0x01),
        (0x3b, 0b110, 0x01),
        (0x3b, 0b111, 0x01),
    ];
    for &(opcode, f3, f7) in ALL_R_OPS {
        let rd = next_rd();
        template.push(enc_r(f7, 2, 1, f3, rd, opcode));
        emit_store_slot(&mut template, rd);
        template.push(enc_r(f7, 2, 1, f3, 0, opcode)); // rd = x0
    }

    // All I-type ALU ops & shift edge amounts (0, 1, 31, 32, 63) + OP-IMM-32 (0, 1, 15, 31):
    for &imm in &[-2048i32, -1, 0, 1, 2047] {
        for &f3 in &[0b000u32, 0b010, 0b011, 0b100, 0b110, 0b111] {
            let rd = next_rd();
            template.push(enc_i(imm, 1, f3, rd, 0x13));
            emit_store_slot(&mut template, rd);
            template.push(enc_i(imm, 1, f3, 0, 0x13)); // rd = x0
        }
        let rd = next_rd();
        template.push(enc_i(imm, 1, 0b000, rd, 0x1b)); // ADDIW
        emit_store_slot(&mut template, rd);
        template.push(enc_i(imm, 1, 0b000, 0, 0x1b));
    }
    for &shamt in SHIFT_AMTS_64 {
        for f7_hi in [0x00u32, 0x20] {
            if f7_hi == 0x00 {
                let rd = next_rd();
                template.push(enc_shift_imm64(0x00, shamt, 1, 0b001, rd)); // SLLI
                emit_store_slot(&mut template, rd);
                template.push(enc_shift_imm64(0x00, shamt, 1, 0b001, 0));
            }
            let rd = next_rd();
            template.push(enc_shift_imm64(f7_hi, shamt, 1, 0b101, rd)); // SRLI / SRAI
            emit_store_slot(&mut template, rd);
            template.push(enc_shift_imm64(f7_hi, shamt, 1, 0b101, 0));
        }
    }
    for &shamt in SHIFT_AMTS_32 {
        let rd = next_rd();
        template.push(enc_shift_imm32(0x00, shamt, 1, 0b001, rd)); // SLLIW
        emit_store_slot(&mut template, rd);
        template.push(enc_shift_imm32(0x00, shamt, 1, 0b001, 0));
        let rd = next_rd();
        template.push(enc_shift_imm32(0x00, shamt, 1, 0b101, rd)); // SRLIW
        emit_store_slot(&mut template, rd);
        template.push(enc_shift_imm32(0x00, shamt, 1, 0b101, 0));
        let rd = next_rd();
        template.push(enc_shift_imm32(0x20, shamt, 1, 0b101, rd)); // SRAIW
        emit_store_slot(&mut template, rd);
        template.push(enc_shift_imm32(0x20, shamt, 1, 0b101, 0));
    }
    for &imm20 in &[0u32, 1, 0x7_FFFF, 0x8_0000, 0xF_FFFF] {
        let rd = next_rd();
        template.push(enc_u(imm20, rd, 0x37)); // LUI
        emit_store_slot(&mut template, rd);
        template.push(enc_u(imm20, 0, 0x37));
        let rd = next_rd();
        template.push(enc_u(imm20, rd, 0x17)); // AUIPC
        emit_store_slot(&mut template, rd);
        template.push(enc_u(imm20, 0, 0x17));
    }
    // All 6 branch conditions comparing x1 vs x2 (taken skips +8 over a distinct
    // power-of-two bit marker so each branch outcome is uniquely observable in x31):
    for (idx, &f3) in [0b000u32, 0b001, 0b100, 0b101, 0b110, 0b111]
        .iter()
        .enumerate()
    {
        template.push(enc_b(8, 2, 1, f3));
        template.push(enc_i(1i32 << idx, 31, 0, 31, 0x13)); // executed only when NOT taken
    }

    let program_bytes = ExtensionParityCase::encode_words(&template);
    let mut pairs_checked = 0usize;
    for &a in EDGE_PAIR_POOL {
        for &b in EDGE_PAIR_POOL {
            let mut initial_regs = [0u64; 32];
            initial_regs[1] = a;
            initial_regs[2] = b;
            initial_regs[30] = ruscv_sim::ext::testing::DEFAULT_PARITY_RAM_BASE + 0x2000;
            let summary = assert_fast_vs_single_step_parity(&ExtensionParityCase {
                isa: IsaProfile::Rv64imafdc,
                initial_regs,
                program_bytes: program_bytes.clone(),
                expect_fast_batch_exec: true,
                test_sv39: false,
                ..Default::default()
            });
            assert!(
                summary.bare_fast_batch_executed > 0,
                "pair ({a:#x}, {b:#x}): expected fast batch execution"
            );
            assert_eq!(summary.regs[0], 0);
            pairs_checked += 1;
        }
    }
    assert_eq!(pairs_checked, EDGE_PAIR_POOL.len() * EDGE_PAIR_POOL.len());
}
