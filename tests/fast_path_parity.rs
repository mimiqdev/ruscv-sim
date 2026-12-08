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
    let mut w = Vec::new();
    // Execute a helper block twice; on iteration 1 it adds 10, then we patch
    // that exact instruction in our own 4 KiB code page to add 55, and execute
    // it again. Expected final sum = 10 + 55 = 65.
    // 0x00: auipc x10, 0           # x10 = BASE
    // 0x04: addi x11, x0, 0        # sum = 0
    // 0x08: addi x12, x0, 2        # iterations = 2
    // 0x0c: addi x11, x11, 10      # PATCH TARGET (offset 0x0c)
    // 0x10: addi x12, x12, -1
    // 0x14: beq  x12, x0, +20      # done -> 0x28
    // 0x18: lw   x13, 0x24(x10)    # load patched word from 0x24? Wait: put data after exit!
    // Better: compute patched instruction word `addi x11, x11, 55` in register via LUI+ADDI!
    let patched_insn = enc_i(55, 11, 0, 11, 0x13);
    let upper = ((patched_insn.wrapping_add(0x800)) >> 12) & 0xfffff;
    let lower = (patched_insn as i32) - ((upper as i32) << 12);

    w.push(enc_u(0, 10, 0x17)); // 0x00: auipc x10, 0
    w.push(enc_i(0, 0, 0, 11, 0x13)); // 0x04: addi x11, x0, 0
    w.push(enc_i(2, 0, 0, 12, 0x13)); // 0x08: addi x12, x0, 2
    w.push(enc_i(10, 11, 0, 11, 0x13)); // 0x0c: addi x11, x11, 10 (will be patched!)
    w.push(enc_i(-1, 12, 0, 12, 0x13)); // 0x10: addi x12, x12, -1
    w.push(enc_b(20, 0, 12, 0)); // 0x14: beq x12, x0, +20 -> 0x28
    w.push(enc_u(upper, 13, 0x37)); // 0x18: lui x13, upper
    w.push(enc_i(lower, 13, 0, 13, 0x13)); // 0x1c: addi x13, x13, lower
    w.push(enc_s(0x0c, 13, 10, 2, 0x23)); // 0x20: sw x13, 0x0c(x10)  (self-modifying store!)
    w.push(enc_j(-24, 0)); // 0x24: jal x0, -24 -> 0x0c
                           // 0x28: exit with x11 (must be 65, not 20!)
    emit_tohost_exit(&mut w, 11);

    let elf = build_elf_bytes(&words_to_bytes(&w));
    assert_parity(&elf, IsaProfile::Rv64imafdc, 10_000, Some(65));
}

#[test]
fn fast_path_honors_exact_clint_timer_interrupt_boundary() {
    // Install trap handler at offset 0x40 (BASE + 0x40), set mtimecmp = 40,
    // enable MTIE (bit 7) and MIE (bit 3), then spin in a tight ALU loop.
    // Handler writes x5 (loop count when interrupted) to tohost.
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
    assert_parity(&elf, IsaProfile::Rv64imafdc, 1_000, None);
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
    // Regression: when ELF base_addr is misaligned relative to the profile's
    // fetch width (e.g. base = 0x8000_0002, entry = 0x8000_0004 under rv64ima;
    // or base = 0x8000_0001, entry = 0x8000_0002 under rv64imafdc), the
    // storage-offset alignment rule must reject the fetch identically to
    // single-step instead of executing from RAM.
    let mut code = vec![0u8; 4];
    code.extend_from_slice(&enc_i(1, 5, 0, 5, 0x13).to_le_bytes());
    code.extend_from_slice(&enc_j(-4, 0).to_le_bytes());

    let elf_ima = build_elf_at(0x8000_0002, 0x8000_0004, 0x1000, &code);
    assert_parity_tohost(&elf_ima, IsaProfile::Rv64ima, 0x8000_0800, 10, None);

    let elf_imafdc = build_elf_at(0x8000_0001, 0x8000_0002, 0x1000, &code);
    assert_parity_tohost(&elf_imafdc, IsaProfile::Rv64imafdc, 0x8000_0800, 10, None);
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
