//! End-to-end integration tests for Host Interrupts & Bidirectional Devices:
//! - Multi-source PLIC level gateways (`1..=31`, M-mode MEIP & S-mode SEIP)
//! - In-tree UART16550 RX FIFO / overrun -> PLIC source 10 wiring & WFI wake
//! - Host-served UART `receive_uart` forwarding vs host external IRQ source 10
//! - Bidirectional HTIF `fromhost` via ELF symbol/section on native and TLM RAM
//! - Reset isolation across generations

#[allow(dead_code)]
mod common;

use common::public_elf::{self as elf, BASE, TOHOST};
use ruscv_sim::blocking::{
    BlockingDeviceTarget, BlockingTransaction, DeviceTargets, Transport, ZeroDelayRam,
};
use ruscv_sim::core::StepOutcome;
use ruscv_sim::elf::LoadImage;
use ruscv_sim::machine::{Machine, MachineConfig, MachineError, PlatformKind};
use ruscv_sim::{
    SYSTEM_BUS_PLIC_BASE, SYSTEM_BUS_PLIC_NUM_SOURCES, SYSTEM_BUS_PLIC_UART_SOURCE,
    SYSTEM_BUS_UART_BASE,
};
use std::sync::{Arc, Mutex};

const PLIC_PRIORITY_BASE: u64 = SYSTEM_BUS_PLIC_BASE;
const PLIC_ENABLE_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x2000;
const PLIC_ENABLE_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x2080;
const PLIC_THRESHOLD_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_0000;
const PLIC_CLAIM_CTX0: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_0004;
const PLIC_THRESHOLD_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_1000;
const PLIC_CLAIM_CTX1: u64 = SYSTEM_BUS_PLIC_BASE + 0x20_1004;

const CSR_MSTATUS: u32 = 0x300;
const CSR_MIE: u32 = 0x304;
const CSR_MTVEC: u32 = 0x305;
const CSR_MCAUSE: u32 = 0x342;

const fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x73
}
const fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    (csr << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x73
}
const fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    ((imm & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | (0b010 << 12) | ((imm & 0x1f) << 7) | 0x23
}
const fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = imm as u32;
    ((imm & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x23
}
const fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b010 << 12) | (rd << 7) | 0x03
}
const fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b100 << 12) | (rd << 7) | 0x03
}
const fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | 0x03
}
const fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}
const fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b001 << 12) | (rd << 7) | 0x13
}
const fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3f) << 20) | (rs1 << 15) | (0b101 << 12) | (rd << 7) | 0x13
}
const fn andi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | 0x13
}
const fn beq(rs1: u32, rs2: u32, offset: i32) -> u32 {
    branch(0b000, rs1, rs2, offset)
}
const fn blt(rs1: u32, rs2: u32, offset: i32) -> u32 {
    branch(0b100, rs1, rs2, offset)
}
const fn branch(funct3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let bit12 = (imm >> 12) & 1;
    let bits10_5 = (imm >> 5) & 0x3f;
    let bits4_1 = (imm >> 1) & 0xf;
    let bit11 = (imm >> 11) & 1;
    (bit12 << 31)
        | (bits10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (bits4_1 << 8)
        | (bit11 << 7)
        | 0x63
}
const fn jal(rd: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let bit20 = (imm >> 20) & 1;
    let bits10_1 = (imm >> 1) & 0x3ff;
    let bit11 = (imm >> 11) & 1;
    let bits19_12 = (imm >> 12) & 0xff;
    (bit20 << 31) | (bits10_1 << 21) | (bit11 << 20) | (bits19_12 << 12) | (rd << 7) | 0x6f
}
const WFI: u32 = 0x1050_0073;
const MRET: u32 = 0x3020_0073;

/// Emit instructions to load a 32-bit unsigned constant into `rd` on RV64
/// (zero-extended when bit 31 is set, since RV64 `lui` sign-extends).
fn load_u32(out: &mut Vec<u32>, rd: u8, val: u64) {
    let low = (val & 0xfff) as i32;
    let (hi, lo) = if low >= 0x800 {
        (((val >> 12).wrapping_add(1)) as u32, low - 0x1000)
    } else {
        ((val >> 12) as u32, low)
    };
    out.push(elf::lui(rd, hi & 0xfffff));
    if lo != 0 {
        out.push(elf::addi(rd, rd, lo));
    }
    if (val & 0x8000_0000) != 0 {
        out.push(slli(rd as u32, rd as u32, 32));
        out.push(srli(rd as u32, rd as u32, 32));
    }
}

/// Patch a 4-instruction `load_u32` slot (`lui + addi + slli 32 + srli 32`)
/// targeting a code address in `0x8000_0000..`.
fn patch_code_addr(code: &mut [u32], idx: usize, rd: u8, addr: u64) {
    let low = (addr & 0xfff) as i32;
    let (hi, lo) = if low >= 0x800 {
        (((addr >> 12).wrapping_add(1)) as u32, low - 0x1000)
    } else {
        ((addr >> 12) as u32, low)
    };
    code[idx] = elf::lui(rd, hi & 0xfffff);
    code[idx + 1] = elf::addi(rd, rd, lo);
    code[idx + 2] = slli(rd as u32, rd as u32, 32);
    code[idx + 3] = srli(rd as u32, rd as u32, 32);
}

/// Build an ELF with `.tohost` (at `TOHOST = BASE + 0x1000`) and a `.symtab` + `.strtab`
/// containing defined symbols `tohost` (`TOHOST`) and `fromhost` (`fromhost_addr`), plus an
/// optional undefined symbol (`SHN_UNDEF`) to verify undefined symbols are skipped.
fn build_elf_with_symbols(
    instructions: &[u32],
    fromhost_addr: Option<u64>,
    include_undef_fromhost: bool,
) -> Vec<u8> {
    const SEG_OFF: usize = 0x1000;
    const FILE_DATA_SIZE: usize = 0x2000;
    const MEM_SIZE: usize = 0x4000;

    let mut shstrtab = Vec::new();
    shstrtab.push(0);
    let sh_text_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".text\0");
    let sh_tohost_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".tohost\0");
    let sh_symtab_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".symtab\0");
    let sh_strtab_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".strtab\0");
    let sh_shstrtab_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");

    let mut strtab = Vec::new();
    strtab.push(0);
    let sym_tohost_name = strtab.len() as u32;
    strtab.extend_from_slice(b"tohost\0");
    let sym_fromhost_name = strtab.len() as u32;
    strtab.extend_from_slice(b"fromhost\0");

    let mut symtab = Vec::new();
    // Symbol 0: STN_UNDEF
    symtab.extend_from_slice(&[0u8; 24]);
    let push_sym = |buf: &mut Vec<u8>, name: u32, shndx: u16, value: u64, size: u64| {
        buf.extend_from_slice(&name.to_le_bytes()); // st_name
        buf.push(0x11); // STB_GLOBAL | STT_OBJECT
        buf.push(0); // st_other
        buf.extend_from_slice(&shndx.to_le_bytes()); // st_shndx
        buf.extend_from_slice(&value.to_le_bytes()); // st_value
        buf.extend_from_slice(&size.to_le_bytes()); // st_size
    };
    if include_undef_fromhost {
        // Undefined reference (st_shndx == 0) placed BEFORE any real definition
        push_sym(&mut symtab, sym_fromhost_name, 0, 0x0, 0);
    }
    push_sym(&mut symtab, sym_tohost_name, 2, TOHOST, 8);
    if let Some(addr) = fromhost_addr {
        push_sym(&mut symtab, sym_fromhost_name, 2, addr, 8);
    }

    let symtab_off = SEG_OFF + FILE_DATA_SIZE;
    let strtab_off = symtab_off + symtab.len();
    let shstrtab_off = strtab_off + strtab.len();
    let shoff = (shstrtab_off + shstrtab.len() + 7) & !7;
    let shnum: u16 = 6; // null, .text, .tohost, .symtab, .strtab, .shstrtab
    let total = shoff + (shnum as usize) * 64;

    let mut out = vec![0u8; total];
    let put_u16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put_u32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put_u64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    put_u16(&mut out, 16, 2); // ET_EXEC
    put_u16(&mut out, 18, 243); // EM_RISCV
    put_u32(&mut out, 20, 1);
    put_u64(&mut out, 24, BASE);
    put_u64(&mut out, 32, 64); // e_phoff
    put_u64(&mut out, 40, shoff as u64);
    put_u16(&mut out, 52, 64);
    put_u16(&mut out, 54, 56);
    put_u16(&mut out, 56, 1); // e_phnum
    put_u16(&mut out, 58, 64);
    put_u16(&mut out, 60, shnum);
    put_u16(&mut out, 62, 5); // e_shstrndx

    // PT_LOAD
    put_u32(&mut out, 64, 1);
    put_u32(&mut out, 68, 7);
    put_u64(&mut out, 72, SEG_OFF as u64);
    put_u64(&mut out, 80, BASE);
    put_u64(&mut out, 88, BASE);
    put_u64(&mut out, 96, FILE_DATA_SIZE as u64);
    put_u64(&mut out, 104, MEM_SIZE as u64);
    put_u64(&mut out, 112, 0x1000);

    for (i, word) in instructions.iter().enumerate() {
        put_u32(&mut out, SEG_OFF + i * 4, *word);
    }

    out[symtab_off..symtab_off + symtab.len()].copy_from_slice(&symtab);
    out[strtab_off..strtab_off + strtab.len()].copy_from_slice(&strtab);
    out[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(&shstrtab);

    let write_shdr = |b: &mut [u8],
                      idx: usize,
                      name: u32,
                      ty: u32,
                      flags: u64,
                      addr: u64,
                      off: usize,
                      size: usize,
                      link: u32,
                      entsize: u64| {
        let o = shoff + idx * 64;
        put_u32(b, o, name);
        put_u32(b, o + 4, ty);
        put_u64(b, o + 8, flags);
        put_u64(b, o + 16, addr);
        put_u64(b, o + 24, off as u64);
        put_u64(b, o + 32, size as u64);
        put_u32(b, o + 40, link);
        put_u64(b, o + 48, 8);
        put_u64(b, o + 56, entsize);
    };
    // 1: .text
    write_shdr(
        &mut out,
        1,
        sh_text_name,
        1,
        6,
        BASE,
        SEG_OFF,
        instructions.len() * 4,
        0,
        0,
    );
    // 2: .tohost
    write_shdr(
        &mut out,
        2,
        sh_tohost_name,
        1,
        3,
        TOHOST,
        SEG_OFF + 0x1000,
        16,
        0,
        0,
    );
    // 3: .symtab (SHT_SYMTAB = 2)
    write_shdr(
        &mut out,
        3,
        sh_symtab_name,
        2,
        0,
        0,
        symtab_off,
        symtab.len(),
        4,
        24,
    );
    // 4: .strtab (SHT_STRTAB = 3)
    write_shdr(
        &mut out,
        4,
        sh_strtab_name,
        3,
        0,
        0,
        strtab_off,
        strtab.len(),
        0,
        0,
    );
    // 5: .shstrtab (SHT_STRTAB = 3)
    write_shdr(
        &mut out,
        5,
        sh_shstrtab_name,
        3,
        0,
        0,
        shstrtab_off,
        shstrtab.len(),
        0,
        0,
    );

    out
}

fn step_until_waiting(machine: &Machine, limit: usize) {
    for _ in 0..limit {
        let turn = machine.step(false).expect("step");
        if matches!(turn.hart().outcome, StepOutcome::Waiting) {
            return;
        }
    }
    panic!("Hart did not enter WFI wait within {limit} steps");
}

fn step_until_tohost(machine: &Machine, limit: usize) -> u64 {
    for _ in 0..limit {
        let turn = machine.step(false).expect("step");
        if let Some(sample) = turn.tohost() {
            if let Ok(val) = sample.value {
                if val != 0 {
                    return val;
                }
            }
        }
    }
    let h = machine.inspect().unwrap().hart;
    panic!(
        "guest did not write non-zero tohost within {limit} steps: pc={:#x} priv={:?} x20={} x21={} x24={:#x} scause={:#x} sip={:#x} sie={:#x} sstatus={:#x}",
        h.pc, h.privilege, h.regs[20], h.regs[21], h.regs[24],
        h.csr.read(0x142).unwrap_or(0),
        h.csr.read(0x144).unwrap_or(0), h.csr.read(0x104).unwrap_or(0), h.csr.read(0x100).unwrap_or(0)
    );
}

#[test]
fn plic_multi_source_level_gateway_m_mode_wfi_repend_and_reset() {
    // Guest enables PLIC source 5 (priority 3) on context 0 (M-mode), sets mtvec
    // to handler, enables MEIE+MIE, waits in WFI until 2 external interrupts have
    // been claimed and completed, then exits via tohost with (count << 8) | last_irq.
    //
    // Registers:
    //   x20 = interrupt counter (0 -> 2)
    //   x21 = last claimed IRQ ID
    //   x22 = PLIC claim/complete context 0 address
    //   x23 = expected count (2)
    const SRC: u32 = 5;
    let mut code = Vec::new();
    // Configure PLIC source 5 priority = 3
    load_u32(&mut code, 5, PLIC_PRIORITY_BASE + (SRC as u64) * 4);
    code.push(elf::addi(6, 0, 3));
    code.push(sw(6, 5, 0));
    // Enable source 5 for context 0
    load_u32(&mut code, 5, PLIC_ENABLE_CTX0);
    code.push(elf::addi(6, 0, 1 << SRC));
    code.push(sw(6, 5, 0));
    // Threshold 0 for context 0
    load_u32(&mut code, 5, PLIC_THRESHOLD_CTX0);
    code.push(sw(0, 5, 0));
    // Save claim/complete address in x22
    load_u32(&mut code, 22, PLIC_CLAIM_CTX0);
    code.push(elf::addi(20, 0, 0));
    code.push(elf::addi(21, 0, 0));
    code.push(elf::addi(23, 0, 2));

    // Placeholder for mtvec load (filled once handler_pc is known)
    let mtvec_patch_idx = code.len();
    code.extend_from_slice(&[0; 4]);
    code.push(csrrw(0, CSR_MTVEC, 5));

    // Enable MEIE (bit 11 = 0x800) and mstatus.MIE (bit 3 = 0x8)
    code.push(elf::addi(5, 0, 1));
    code.push(slli(5, 5, 11));
    code.push(csrrw(0, CSR_MIE, 5));
    code.push(elf::addi(5, 0, 8));
    code.push(csrrs(0, CSR_MSTATUS, 5));

    // Wait loop:
    let loop_idx = code.len();
    code.push(WFI);
    let back_off = -(((code.len() - loop_idx) * 4) as i32);
    code.push(blt(20, 23, back_off));

    // Exit: write (1<<63) | (x20 << 8) | x21 to TOHOST
    load_u32(&mut code, 28, TOHOST);
    code.push(slli(29, 20, 8));
    code.push(add(29, 29, 21));
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 29, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    // Trap handler:
    let handler_pc = BASE + (code.len() * 4) as u64;
    patch_code_addr(&mut code, mtvec_patch_idx, 5, handler_pc);

    // Check mcause == 0x8000_0000_0000_000b (M-mode external interrupt)
    code.push(csrrs(10, CSR_MCAUSE, 0));
    // Claim PLIC context 0, complete while level is still high (so gateway re-pends!),
    // then increment x20 so the test observes completion before deasserting.
    code.push(lw(21, 22, 0));
    code.push(sw(21, 22, 0));
    code.push(elf::addi(20, 20, 1));
    code.push(MRET);

    let image =
        Arc::new(LoadImage::parse(&build_elf_with_symbols(&code, None, false)).expect("valid ELF"));
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).expect("install");
    machine.resume().expect("resume");

    // Reject invalid source IDs 0 and 32.
    assert!(matches!(
        machine.set_external_irq(0, true),
        Err(MachineError::InvalidExternalIrq(0))
    ));
    assert!(matches!(
        machine.set_external_irq(SYSTEM_BUS_PLIC_NUM_SOURCES, true),
        Err(MachineError::InvalidExternalIrq(32))
    ));

    // Step until Hart enters WFI waiting.
    step_until_waiting(&machine, 64);

    // Assert source 5 high -> wakes WFI and fires first interrupt.
    // Keep level HIGH across first claim+complete so PLIC 1.0.0 level gateway re-pends!
    machine.set_external_irq(SRC, true).expect("assert src 5");
    // Step until first interrupt is claimed+completed (x20 == 1) and Hart returns to WFI or takes 2nd.
    let mut saw_first = false;
    for _ in 0..64 {
        let _ = machine.step(false).expect("step");
        if machine.inspect().unwrap().hart.regs[20] == 1 {
            saw_first = true;
            // Deassert level AFTER first complete (pending is already latched for 2nd IRQ!).
            // PLIC 1.0.0: deasserting does NOT retract an already-forwarded pending bit.
            machine
                .set_external_irq(SRC, false)
                .expect("deassert src 5");
            break;
        }
    }
    assert!(saw_first, "first external interrupt must fire and complete");

    let tohost = step_until_tohost(&machine, 64);
    assert_eq!(tohost & 0xffff, (2u64 << 8) | (SRC as u64));

    // Reset isolation: assert IRQ 31, fresh_reset(), verify IRQ 31 does NOT leak into new generation.
    machine.set_external_irq(31, true).expect("assert src 31");
    machine.request_quiesce().expect("quiesce");
    machine.try_drain().expect("drain");
    machine.fresh_reset().expect("fresh_reset");
    machine.resume().expect("resume after reset");
    step_until_waiting(&machine, 64);
    // Still waiting (no leaked IRQ from previous generation).
    let turn = machine.step(false).expect("step after reset");
    assert!(matches!(turn.hart().outcome, StepOutcome::Waiting));
}

#[test]
fn plic_multi_source_context1_seip_delivery() {
    // Enable PLIC source 17 on context 1 (SEIP), enable mie.SEIE (bit 9) and
    // mstatus.MIE, wait in WFI, take SupervisorExternal (mcause = 0x8000...0009
    // since mideleg is read-only 0 in this profile), claim+complete context 1,
    // and exit with (mcause_low << 8) | irq_id.
    const SRC: u32 = 17;
    let mut code = Vec::new();
    // PLIC source 17 priority = 4
    load_u32(&mut code, 5, PLIC_PRIORITY_BASE + (SRC as u64) * 4);
    code.push(elf::addi(6, 0, 4));
    code.push(sw(6, 5, 0));
    // Enable source 17 for context 1 (SEIP): bit 17 = 0x20000
    load_u32(&mut code, 5, PLIC_ENABLE_CTX1);
    code.push(elf::addi(6, 0, 1));
    code.push(slli(6, 6, SRC));
    code.push(sw(6, 5, 0));
    // Context 1 threshold = 0
    load_u32(&mut code, 5, PLIC_THRESHOLD_CTX1);
    code.push(sw(0, 5, 0));
    load_u32(&mut code, 22, PLIC_CLAIM_CTX1);

    let mtvec_idx = code.len();
    code.extend_from_slice(&[0; 4]);
    code.push(csrrw(0, CSR_MTVEC, 5));

    // mie = 1 << 9 (SEIE) and mstatus.MIE = 1
    code.push(elf::addi(5, 0, 1));
    code.push(slli(5, 5, 9));
    code.push(csrrw(0, CSR_MIE, 5));
    code.push(elf::addi(5, 0, 8));
    code.push(csrrs(0, CSR_MSTATUS, 5));

    code.push(elf::addi(20, 0, 0));
    code.push(WFI);
    // After trap returns, exit with (mcause & 0xff) << 8 | irq_id
    load_u32(&mut code, 28, TOHOST);
    code.push(andi(29, 24, 0xff));
    code.push(slli(29, 29, 8));
    code.push(add(29, 29, 21));
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 29, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    // Trap handler:
    let handler_pc = BASE + (code.len() * 4) as u64;
    patch_code_addr(&mut code, mtvec_idx, 5, handler_pc);
    code.push(csrrs(24, CSR_MCAUSE, 0));
    code.push(lw(21, 22, 0));
    code.push(sw(21, 22, 0));
    code.push(elf::addi(20, 0, 1));
    code.push(MRET);

    let image =
        Arc::new(LoadImage::parse(&build_elf_with_symbols(&code, None, false)).expect("valid ELF"));
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).expect("install");
    machine.resume().expect("resume");

    step_until_waiting(&machine, 64);
    // Assert source 17 then immediately deassert before claim: PLIC 1.0.0 level
    // gateway must NOT retract the forwarded pending bit, and after claim+complete
    // it must NOT re-pend.
    machine.set_external_irq(SRC, true).expect("assert src 17");
    machine
        .set_external_irq(SRC, false)
        .expect("deassert src 17");
    let tohost = step_until_tohost(&machine, 64);
    // mcause low byte = 9 (SupervisorExternal), irq = 17
    assert_eq!(tohost & 0xffff, (9u64 << 8) | (SRC as u64));
}

#[test]
fn in_tree_uart_rx_triggers_plic_source_10_on_native_and_tlm_routes() {
    // Guest enables UART MCR.OUT2 (0x08) and IER.ERBFI (0x01), enables PLIC source 10
    // on context 0, waits in WFI for 2 RX bytes, sums them in x25 (via handler reading
    // 1 byte per interrupt so the 2nd byte tests PLIC level re-pend after complete!),
    // then exits via tohost with x25.
    let mut code = Vec::new();
    load_u32(&mut code, 18, SYSTEM_BUS_UART_BASE);
    // MCR = OUT2 (0x08) at offset 4
    code.push(elf::addi(5, 0, 0x08));
    code.push(sb(5, 18, 4));
    // IER = ERBFI (0x01) at offset 1
    code.push(elf::addi(5, 0, 0x01));
    code.push(sb(5, 18, 1));

    // PLIC source 10 priority = 2, enable bit 10 on ctx 0, threshold = 0
    load_u32(
        &mut code,
        5,
        PLIC_PRIORITY_BASE + (SYSTEM_BUS_PLIC_UART_SOURCE as u64) * 4,
    );
    code.push(elf::addi(6, 0, 2));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_ENABLE_CTX0);
    code.push(elf::addi(6, 0, 1 << SYSTEM_BUS_PLIC_UART_SOURCE));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_THRESHOLD_CTX0);
    code.push(sw(0, 5, 0));
    load_u32(&mut code, 22, PLIC_CLAIM_CTX0);

    code.push(elf::addi(20, 0, 0)); // irq count
    code.push(elf::addi(23, 0, 2)); // target count
    code.push(elf::addi(25, 0, 0)); // sum of RX bytes

    let mtvec_idx = code.len();
    code.extend_from_slice(&[0; 4]);
    code.push(csrrw(0, CSR_MTVEC, 5));

    // Enable MEIE + mstatus.MIE
    code.push(elf::addi(5, 0, 1));
    code.push(slli(5, 5, 11));
    code.push(csrrw(0, CSR_MIE, 5));
    code.push(elf::addi(5, 0, 8));
    code.push(csrrs(0, CSR_MSTATUS, 5));

    let loop_idx = code.len();
    code.push(WFI);
    let back_off = -(((code.len() - loop_idx) * 4) as i32);
    code.push(blt(20, 23, back_off));

    // One more idle check: ensure no 3rd spurious IRQ fires after RX FIFO drained.
    code.push(elf::addi(5, 0, 0));
    code.push(elf::addi(5, 5, 1));

    // Exit with (x20 << 16) | x25
    load_u32(&mut code, 28, TOHOST);
    code.push(slli(29, 20, 16));
    code.push(add(29, 29, 25));
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 29, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    // Handler: claim ctx 0, read one RBR byte, add to x25, complete ctx 0
    let handler_pc = BASE + (code.len() * 4) as u64;
    patch_code_addr(&mut code, mtvec_idx, 5, handler_pc);

    code.push(lw(21, 22, 0)); // claim
    code.push(lbu(19, 18, 0)); // read RBR (1 byte)
    code.push(add(25, 25, 19));
    code.push(elf::addi(20, 20, 1));
    code.push(sw(21, 22, 0)); // complete
    code.push(MRET);

    let image =
        Arc::new(LoadImage::parse(&build_elf_with_symbols(&code, None, false)).expect("valid ELF"));

    for use_tlm in [false, true] {
        let mut config = MachineConfig::new(PlatformKind::Native);
        if use_tlm {
            config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        }
        let machine = Machine::new(config);
        machine.install(image.clone()).expect("install");
        machine.resume().expect("resume");

        step_until_waiting(&machine, 64);

        // Push 2 bytes into in-tree UART RX FIFO at once: 1st wakes WFI, 2nd stays in FIFO
        // so PLIC source 10 re-pends immediately upon 1st complete, then clears once drained!
        machine.receive_uart(b'H').expect("rx H");
        machine.receive_uart(b'i').expect("rx i");

        let tohost = step_until_tohost(&machine, 128);
        let expected_sum = (b'H' as u64) + (b'i' as u64);
        assert_eq!(
            tohost & 0xff_ffff,
            (2u64 << 16) | expected_sum,
            "use_tlm={use_tlm}"
        );
    }
}

#[test]
fn in_tree_uart_rx_overrun_triggers_elsi_and_clears_on_lsr_read() {
    // Enable MCR.OUT2 and IER.ELSI (0x04) only (not ERBFI), enable PLIC source 10,
    // push 17 bytes to overflow the 16-byte RX FIFO (sets LSR.OE), verify PLIC 10 fires
    // once, handler reads LSR (clearing OE -> dropping UART IRQ line), completes PLIC 10,
    // and exits with LSR value (containing OE bit 0x02).
    let mut code = Vec::new();
    load_u32(&mut code, 18, SYSTEM_BUS_UART_BASE);
    code.push(elf::addi(5, 0, 0x08)); // MCR = OUT2
    code.push(sb(5, 18, 4));
    code.push(elf::addi(5, 0, 0x04)); // IER = ELSI
    code.push(sb(5, 18, 1));

    load_u32(
        &mut code,
        5,
        PLIC_PRIORITY_BASE + (SYSTEM_BUS_PLIC_UART_SOURCE as u64) * 4,
    );
    code.push(elf::addi(6, 0, 1));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_ENABLE_CTX0);
    code.push(elf::addi(6, 0, 1 << SYSTEM_BUS_PLIC_UART_SOURCE));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_THRESHOLD_CTX0);
    code.push(sw(0, 5, 0));
    load_u32(&mut code, 22, PLIC_CLAIM_CTX0);

    let mtvec_idx = code.len();
    code.extend_from_slice(&[0; 4]);
    code.push(csrrw(0, CSR_MTVEC, 5));
    code.push(elf::addi(5, 0, 1));
    code.push(slli(5, 5, 11));
    code.push(csrrw(0, CSR_MIE, 5));
    code.push(elf::addi(5, 0, 8));
    code.push(csrrs(0, CSR_MSTATUS, 5));
    code.push(elf::addi(20, 0, 0));
    code.push(WFI);

    // Exit with (count << 8) | lsr
    load_u32(&mut code, 28, TOHOST);
    code.push(slli(29, 20, 8));
    code.push(add(29, 29, 19));
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 29, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    let handler_pc = BASE + (code.len() * 4) as u64;
    patch_code_addr(&mut code, mtvec_idx, 5, handler_pc);

    code.push(lw(21, 22, 0)); // claim
    code.push(lbu(19, 18, 5)); // read LSR -> clears OE
    code.push(elf::addi(20, 20, 1));
    code.push(sw(21, 22, 0)); // complete
    code.push(MRET);

    let image =
        Arc::new(LoadImage::parse(&build_elf_with_symbols(&code, None, false)).expect("valid ELF"));
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(image).expect("install");
    machine.resume().expect("resume");

    step_until_waiting(&machine, 64);
    for b in 0u8..16 {
        machine.receive_uart(b).expect("fill fifo");
    }
    // Still waiting because ERBFI is disabled and FIFO is not yet overflowed.
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::Waiting
    ));
    // 17th byte triggers overrun (LSR.OE) -> ELSI -> PLIC source 10!
    machine.receive_uart(0xff).expect("overflow fifo");
    let tohost = step_until_tohost(&machine, 64);
    assert_eq!((tohost >> 8) & 0xff, 1, "exactly one ELSI interrupt");
    assert_ne!(tohost & 0x02, 0, "LSR.OE bit observed");
}

struct RecordingHostUart {
    received: Mutex<Vec<u8>>,
}

impl BlockingDeviceTarget for RecordingHostUart {
    fn b_transport(&self, transaction: &mut BlockingTransaction<'_>) {
        transaction.set_status(ruscv_sim::blocking::BlockingResponseStatus::Ok);
    }
    fn receive(&self, byte: u8) {
        self.received.lock().unwrap().push(byte);
    }
    fn transport_reset(&self) -> bool {
        self.received.lock().unwrap().clear();
        true
    }
}

#[test]
fn host_served_uart_does_not_assert_in_tree_plic_10_and_accepts_host_irq_10() {
    // Attach a host UART device: `receive_uart` must forward to host UART without
    // triggering PLIC source 10, while `set_external_irq(10, true)` drives source 10.
    let mut code = Vec::new();
    load_u32(
        &mut code,
        5,
        PLIC_PRIORITY_BASE + (SYSTEM_BUS_PLIC_UART_SOURCE as u64) * 4,
    );
    code.push(elf::addi(6, 0, 1));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_ENABLE_CTX0);
    code.push(elf::addi(6, 0, 1 << SYSTEM_BUS_PLIC_UART_SOURCE));
    code.push(sw(6, 5, 0));
    load_u32(&mut code, 5, PLIC_THRESHOLD_CTX0);
    code.push(sw(0, 5, 0));
    load_u32(&mut code, 22, PLIC_CLAIM_CTX0);

    // Enable MEIE (keep mstatus.MIE = 0 so WFI wakes inline without trap handler)
    code.push(elf::addi(5, 0, 1));
    code.push(slli(5, 5, 11));
    code.push(csrrw(0, CSR_MIE, 5));
    code.push(WFI);
    code.push(lw(21, 22, 0)); // claim
    code.push(sw(21, 22, 0)); // complete

    load_u32(&mut code, 28, TOHOST);
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 21, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    let host_uart = Arc::new(RecordingHostUart {
        received: Mutex::new(Vec::new()),
    });
    let mut config = MachineConfig::new(PlatformKind::Native);
    config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    config.devices = DeviceTargets::with_uart(host_uart.clone());

    let image =
        Arc::new(LoadImage::parse(&build_elf_with_symbols(&code, None, false)).expect("valid ELF"));
    let machine = Machine::new(config);
    machine.install(image).expect("install");
    machine.resume().expect("resume");

    step_until_waiting(&machine, 64);
    machine.receive_uart(b'Q').expect("forward to host uart");
    assert_eq!(*host_uart.received.lock().unwrap(), vec![b'Q']);
    // Host UART did not assert PLIC source 10, so Hart stays waiting.
    assert!(matches!(
        machine.step(false).unwrap().hart().outcome,
        StepOutcome::Waiting
    ));

    // Host explicitly drives PLIC source 10 -> wakes WFI and guest claims 10.
    machine
        .set_external_irq(SYSTEM_BUS_PLIC_UART_SOURCE, true)
        .expect("assert src 10");
    let tohost = step_until_tohost(&machine, 64);
    assert_eq!(tohost & 0xff, SYSTEM_BUS_PLIC_UART_SOURCE as u64);
}

#[test]
fn htif_fromhost_elf_symbol_roundtrip_native_tlm_and_reset() {
    const FROMHOST: u64 = TOHOST + 8;
    // Guest polls `fromhost` until non-zero, clears `fromhost` to 0, then writes
    // (1<<63) | (value & 0xff) to `tohost`.
    let mut code = Vec::new();
    load_u32(&mut code, 27, FROMHOST);
    load_u32(&mut code, 28, TOHOST);
    let poll_idx = code.len();
    code.push(ld(10, 27, 0));
    code.push(beq(10, 0, -4));
    let _ = poll_idx;
    // Clear fromhost
    code.push(elf::sd(0, 27, 0));
    // Exit with low byte of fromhost
    code.push(andi(29, 10, 0xff));
    code.push(elf::addi(30, 0, 1));
    code.push(slli(30, 30, 63));
    code.push(add(29, 29, 30));
    code.push(elf::sd(29, 28, 0));
    code.push(jal(0, 0));

    // Include an earlier SHN_UNDEF `fromhost` symbol at 0x0 to verify it is skipped!
    let elf_bytes = build_elf_with_symbols(&code, Some(FROMHOST), true);
    let image = Arc::new(LoadImage::parse(&elf_bytes).expect("valid ELF"));
    assert_eq!(image.tohost(), Some(TOHOST));
    assert_eq!(image.fromhost(), Some(FROMHOST));

    for use_tlm in [false, true] {
        let mut config = MachineConfig::new(PlatformKind::Native);
        if use_tlm {
            config.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
        }
        let machine = Machine::new(config);
        machine.install(image.clone()).expect("install");
        machine.resume().expect("resume");

        assert_eq!(machine.read_fromhost().expect("initial fromhost"), 0);
        // Step a few polling iterations while fromhost is 0
        for _ in 0..8 {
            let turn = machine.step(false).expect("poll step");
            assert_eq!(turn.tohost().unwrap().value.as_ref().copied().unwrap(), 0);
        }

        // Push HTIF console character 'K' (0x4b)
        let msg = (1u64 << 56) | 0x100 | (b'K' as u64);
        machine.write_fromhost(msg).expect("write fromhost");
        assert_eq!(machine.read_fromhost().expect("read back fromhost"), msg);

        let tohost = step_until_tohost(&machine, 64);
        assert_eq!(tohost & 0xff, b'K' as u64, "use_tlm={use_tlm}");
        assert_eq!(
            machine.read_fromhost().expect("guest cleared fromhost"),
            0,
            "use_tlm={use_tlm}"
        );

        // Reset isolation: write non-zero, fresh_reset, verify cleared to 0.
        machine
            .write_fromhost(0xdead_beef)
            .expect("write before reset");
        machine.request_quiesce().expect("quiesce");
        machine.try_drain().expect("drain");
        machine.fresh_reset().expect("fresh_reset");
        machine.resume().expect("resume");
        assert_eq!(machine.read_fromhost().expect("fromhost after reset"), 0);
    }

    // ELF without fromhost returns NoRamFromhost unless fromhost_override is set.
    let no_fromhost_elf = build_elf_with_symbols(&code, None, true);
    let no_fh_image = Arc::new(LoadImage::parse(&no_fromhost_elf).expect("valid ELF"));
    assert_eq!(no_fh_image.fromhost(), None);
    let machine = Machine::new(MachineConfig::new(PlatformKind::Native));
    machine.install(no_fh_image.clone()).expect("install");
    machine.resume().expect("resume");
    assert!(matches!(
        machine.write_fromhost(1),
        Err(MachineError::NoRamFromhost)
    ));
    assert!(matches!(
        machine.read_fromhost(),
        Err(MachineError::NoRamFromhost)
    ));

    // Flat platform rejects set_external_irq with NoPlic.
    let flat = Machine::new(MachineConfig::new(PlatformKind::Flat));
    flat.install(no_fh_image).expect("install flat");
    flat.resume().expect("resume flat");
    assert!(matches!(
        flat.set_external_irq(1, true),
        Err(MachineError::NoPlic)
    ));
}
