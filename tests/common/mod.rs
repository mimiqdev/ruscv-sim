#[allow(dead_code)]
pub mod public_elf;

/// Shared RV64 scalar instruction encoders and label-fixup assembler for tests.
#[allow(dead_code)]
pub mod rv64 {
    use std::collections::HashMap;

    pub fn enc_r(funct7: u32, rs2: u32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
        (funct7 << 25) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    pub fn enc_i(imm: i32, rs1: u32, funct3: u32, rd: u32, opcode: u32) -> u32 {
        (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
    }

    pub fn enc_s(imm: i32, rs2: u32, rs1: u32, funct3: u32, opcode: u32) -> u32 {
        let u = (imm as u32) & 0xFFF;
        (((u >> 5) & 0x7F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (funct3 << 12)
            | ((u & 0x1F) << 7)
            | opcode
    }

    pub fn enc_b(off: i32, rs2: u32, rs1: u32, funct3: u32) -> u32 {
        assert!(off % 2 == 0, "branch offset {off} is not 2-byte aligned");
        assert!(
            (-4096..=4094).contains(&off),
            "branch offset {off} out of range (-4096..=4094)"
        );
        let u = (off as u32) & 0x1FFF;
        (((u >> 12) & 1) << 31)
            | (((u >> 5) & 0x3F) << 25)
            | (rs2 << 20)
            | (rs1 << 15)
            | (funct3 << 12)
            | (((u >> 1) & 0xF) << 8)
            | (((u >> 11) & 1) << 7)
            | 0x63
    }

    pub fn enc_j(off: i32, rd: u32) -> u32 {
        assert!(off % 2 == 0, "jal offset {off} is not 2-byte aligned");
        assert!(
            (-1_048_576..=1_048_574).contains(&off),
            "jal offset {off} out of range (-1048576..=1048574)"
        );
        let u = (off as u32) & 0x1F_FFFF;
        (((u >> 20) & 1) << 31)
            | (((u >> 1) & 0x3FF) << 21)
            | (((u >> 11) & 1) << 20)
            | (((u >> 12) & 0xFF) << 12)
            | (rd << 7)
            | 0x6F
    }

    pub fn enc_csr(csr: u16, rs1: u32, funct3: u32, rd: u32) -> u32 {
        ((u32::from(csr) & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x73
    }

    pub fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 0, rd, 0x13)
    }

    pub fn addiw(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 0, rd, 0x1B)
    }

    pub fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
        enc_r(0, rs2, rs1, 0, rd, 0x33)
    }

    pub fn sub(rd: u32, rs1: u32, rs2: u32) -> u32 {
        enc_r(0x20, rs2, rs1, 0, rd, 0x33)
    }

    pub fn or(rd: u32, rs1: u32, rs2: u32) -> u32 {
        enc_r(0, rs2, rs1, 6, rd, 0x33)
    }

    pub fn ori(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 6, rd, 0x13)
    }

    pub fn and(rd: u32, rs1: u32, rs2: u32) -> u32 {
        enc_r(0, rs2, rs1, 7, rd, 0x33)
    }

    pub fn slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
        ((shamt & 0x3F) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x13
    }

    pub fn srli(rd: u32, rs1: u32, shamt: u32) -> u32 {
        ((shamt & 0x3F) << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x13
    }

    pub fn lui(rd: u32, imm20: u32) -> u32 {
        ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x37
    }

    pub fn auipc(rd: u32, imm20: u32) -> u32 {
        ((imm20 & 0xF_FFFF) << 12) | (rd << 7) | 0x17
    }

    pub fn lw(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 2, rd, 0x03)
    }

    pub fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 3, rd, 0x03)
    }

    pub fn lwu(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 6, rd, 0x03)
    }

    pub fn lhu(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 5, rd, 0x03)
    }

    pub fn lbu(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 4, rd, 0x03)
    }

    pub fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
        enc_s(imm, rs2, rs1, 2, 0x23)
    }

    pub fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
        enc_s(imm, rs2, rs1, 3, 0x23)
    }

    pub fn sh(rs2: u32, rs1: u32, imm: i32) -> u32 {
        enc_s(imm, rs2, rs1, 1, 0x23)
    }

    pub fn sb(rs2: u32, rs1: u32, imm: i32) -> u32 {
        enc_s(imm, rs2, rs1, 0, 0x23)
    }

    pub fn beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
        enc_b(imm, rs2, rs1, 0)
    }

    pub fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
        enc_b(imm, rs2, rs1, 1)
    }

    pub fn jal(rd: u32, imm: i32) -> u32 {
        enc_j(imm, rd)
    }

    pub fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
        enc_i(imm, rs1, 0, rd, 0x67)
    }

    pub fn csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
        enc_csr(csr, rs1, 1, rd)
    }

    pub fn csrrs(rd: u32, csr: u16, rs1: u32) -> u32 {
        enc_csr(csr, rs1, 2, rd)
    }

    pub fn csrrc(rd: u32, csr: u16, rs1: u32) -> u32 {
        enc_csr(csr, rs1, 3, rd)
    }

    pub fn csrrwi(rd: u32, csr: u16, zimm: u32) -> u32 {
        enc_csr(csr, zimm, 5, rd)
    }

    pub fn csrrsi(rd: u32, csr: u16, zimm: u32) -> u32 {
        enc_csr(csr, zimm, 6, rd)
    }

    pub fn csrrci(rd: u32, csr: u16, zimm: u32) -> u32 {
        enc_csr(csr, zimm, 7, rd)
    }

    pub fn csrr(rd: u32, csr: u16) -> u32 {
        csrrs(rd, csr, 0)
    }

    pub fn csrw(csr: u16, rs1: u32) -> u32 {
        csrrw(0, csr, rs1)
    }

    pub fn csrs(csr: u16, rs1: u32) -> u32 {
        csrrs(0, csr, rs1)
    }

    pub fn csrc(csr: u16, rs1: u32) -> u32 {
        csrrc(0, csr, rs1)
    }

    pub fn fence() -> u32 {
        0x0FF0_000F
    }

    pub fn mret() -> u32 {
        0x3020_0073
    }

    pub fn sret() -> u32 {
        0x1020_0073
    }

    pub fn sfence_vma() -> u32 {
        0x1200_0073
    }

    pub fn wfi() -> u32 {
        0x1050_0073
    }

    pub fn ecall() -> u32 {
        0x0000_0073
    }

    pub fn nop() -> u32 {
        0x0000_0013
    }

    pub fn lr_d(rd: u32, rs1: u32) -> u32 {
        enc_r(0b00010 << 2, 0, rs1, 3, rd, 0x2F)
    }

    pub fn sc_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
        enc_r(0b00011 << 2, rs2, rs1, 3, rd, 0x2F)
    }

    pub fn fadd_d(rd: u32, rs1: u32, rs2: u32) -> u32 {
        enc_r(0x01, rs2, rs1, 7, rd, 0x53)
    }

    pub fn fmv_d_x(rd: u32, rs1: u32) -> u32 {
        enc_r(0x79, 0, rs1, 0, rd, 0x53)
    }

    /// Materialize any 64-bit immediate into `rd` without using a scratch register.
    pub fn push_li64(code: &mut Vec<u32>, rd: u32, val: u64) {
        if val == 0 {
            code.push(addi(rd, 0, 0));
            return;
        }
        let mut chunks = Vec::new();
        let mut tmp = val;
        while tmp != 0 {
            chunks.push((tmp & 0x7FF) as i32);
            tmp >>= 11;
        }
        code.push(addi(rd, 0, *chunks.last().unwrap()));
        for &c in chunks[..chunks.len() - 1].iter().rev() {
            code.push(slli(rd, rd, 11));
            if c != 0 {
                code.push(addi(rd, rd, c));
            }
        }
    }

    enum Fixup {
        Branch {
            idx: usize,
            is_bne: bool,
            rs1: u32,
            rs2: u32,
            label: String,
        },
        Jal {
            idx: usize,
            rd: u32,
            label: String,
        },
        La {
            idx: usize,
            rd: u32,
            label: String,
        },
    }

    /// Minimal RV64 assembler with label fixups.
    pub struct Asm {
        code: Vec<u32>,
        labels: HashMap<String, usize>,
        fixups: Vec<Fixup>,
    }

    impl Default for Asm {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Asm {
        pub fn new() -> Self {
            Self {
                code: Vec::new(),
                labels: HashMap::new(),
                fixups: Vec::new(),
            }
        }

        pub fn emit(&mut self, word: u32) -> usize {
            let idx = self.code.len();
            self.code.push(word);
            idx
        }

        pub fn label(&mut self, name: &str) {
            assert!(
                self.labels
                    .insert(name.to_string(), self.code.len())
                    .is_none(),
                "duplicate label {name}"
            );
        }

        pub fn label_index(&self, name: &str) -> usize {
            *self
                .labels
                .get(name)
                .unwrap_or_else(|| panic!("undefined label {name}"))
        }

        pub fn li(&mut self, rd: u32, value: u64) {
            let sval = value as i64;
            if (-2048..=2047).contains(&sval) {
                self.emit(addi(rd, 0, sval as i32));
                return;
            }
            if i64::from(value as i32) == sval {
                let lo32 = value as i32;
                let hi20 = ((lo32.wrapping_add(0x800) >> 12) as u32) & 0xF_FFFF;
                let lo12 = (lo32 << 20) >> 20;
                self.emit(lui(rd, hi20));
                if lo12 != 0 {
                    // Use ADDIW so values in 0x7fff_f800..=0x7fff_ffff remain zero-extended
                    // after LUI sign-extends 0x8000_0000 in RV64.
                    self.emit(addiw(rd, rd, lo12));
                }
                return;
            }
            let hi32 = (value >> 32) as u32;
            let hi20 = (hi32.wrapping_add(0x800) >> 12) & 0xF_FFFF;
            let lo12 = ((hi32 as i32) << 20) >> 20;
            self.emit(lui(rd, hi20));
            if lo12 != 0 {
                self.emit(addi(rd, rd, lo12));
            }
            let lo32 = value as u32;
            self.emit(slli(rd, rd, 11));
            self.emit(ori(rd, rd, ((lo32 >> 21) & 0x7FF) as i32));
            self.emit(slli(rd, rd, 11));
            self.emit(ori(rd, rd, ((lo32 >> 10) & 0x7FF) as i32));
            self.emit(slli(rd, rd, 10));
            self.emit(ori(rd, rd, (lo32 & 0x3FF) as i32));
        }

        pub fn beq(&mut self, rs1: u32, rs2: u32, label: &str) {
            let idx = self.emit(0);
            self.fixups.push(Fixup::Branch {
                idx,
                is_bne: false,
                rs1,
                rs2,
                label: label.into(),
            });
        }

        pub fn bne(&mut self, rs1: u32, rs2: u32, label: &str) {
            let idx = self.emit(0);
            self.fixups.push(Fixup::Branch {
                idx,
                is_bne: true,
                rs1,
                rs2,
                label: label.into(),
            });
        }

        pub fn jal(&mut self, rd: u32, label: &str) {
            let idx = self.emit(0);
            self.fixups.push(Fixup::Jal {
                idx,
                rd,
                label: label.into(),
            });
        }

        pub fn la(&mut self, rd: u32, label: &str) {
            let idx = self.emit(auipc(rd, 0));
            self.emit(addi(rd, rd, 0));
            self.fixups.push(Fixup::La {
                idx,
                rd,
                label: label.into(),
            });
        }

        pub fn write_mmio(&mut self, addr: u64, value: u64) {
            self.li(10, addr);
            self.li(11, value);
            self.emit(sw(11, 10, 0));
        }

        pub fn exit_with_code(&mut self, tohost: u64, code: u64) {
            self.li(28, tohost);
            self.li(29, (code << 1) | 1);
            self.emit(sd(29, 28, 0));
            self.emit(jal(0, 0));
        }

        pub fn finish(mut self) -> Vec<u32> {
            let labels = self.labels;
            let checked_offset = |idx: usize, target: usize, label: &str| -> i32 {
                let delta = (target as i128 - idx as i128) * 4;
                i32::try_from(delta)
                    .unwrap_or_else(|_| panic!("offset {delta} for label {label} overflows i32"))
            };
            for fixup in self.fixups {
                match fixup {
                    Fixup::Branch {
                        idx,
                        is_bne,
                        rs1,
                        rs2,
                        label,
                    } => {
                        let target = *labels
                            .get(&label)
                            .unwrap_or_else(|| panic!("undefined label {label}"));
                        let off = checked_offset(idx, target, &label);
                        self.code[idx] = if is_bne {
                            bne(rs1, rs2, off)
                        } else {
                            beq(rs1, rs2, off)
                        };
                    }
                    Fixup::Jal { idx, rd, label } => {
                        let target = *labels
                            .get(&label)
                            .unwrap_or_else(|| panic!("undefined label {label}"));
                        let off = checked_offset(idx, target, &label);
                        self.code[idx] = jal(rd, off);
                    }
                    Fixup::La { idx, rd, label } => {
                        let target = *labels
                            .get(&label)
                            .unwrap_or_else(|| panic!("undefined label {label}"));
                        let off = checked_offset(idx, target, &label);
                        let hi = ((i64::from(off) + 0x800) >> 12) as u32 & 0xF_FFFF;
                        let lo = (i64::from(off) - (i64::from(hi) << 12)) as i32;
                        self.code[idx] = auipc(rd, hi);
                        self.code[idx + 1] = addi(rd, rd, lo);
                    }
                }
            }
            self.code
        }
    }
}

/// Minimal valid ELF64/RISC-V executable builder for test fixtures.
#[allow(dead_code)]
pub mod elf64 {
    pub struct Segment<'a> {
        pub vaddr: u64,
        pub data: &'a [u8],
        pub mem_size: u64,
    }

    pub fn words_to_bytes(code: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(code.len() * 4);
        for &word in code {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    pub fn build(entry: u64, segments: &[Segment<'_>]) -> Vec<u8> {
        assert!(!segments.is_empty(), "ELF requires at least one segment");
        const PAGE_ALIGN: usize = 0x1000;
        let ehdr_size = 64usize;
        let phdr_size = 56usize;
        let headers_end = ehdr_size + segments.len() * phdr_size;
        let mut offsets = Vec::with_capacity(segments.len());
        let mut cursor = align_up(headers_end, PAGE_ALIGN);
        for seg in segments {
            assert!(
                seg.mem_size >= seg.data.len() as u64,
                "segment mem_size ({}) < file size ({})",
                seg.mem_size,
                seg.data.len()
            );
            let align_rem = (seg.vaddr as usize) % PAGE_ALIGN;
            let offset = align_up_congruent(cursor, PAGE_ALIGN, align_rem);
            assert_eq!(offset % PAGE_ALIGN, align_rem);
            offsets.push(offset);
            cursor = offset
                .checked_add(seg.data.len())
                .expect("segment offset overflow");
        }
        let total_size = offsets.last().unwrap() + segments.last().unwrap().data.len();
        let mut elf = vec![0u8; total_size];

        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&243u16.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&entry.to_le_bytes());
        elf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes());
        elf[52..54].copy_from_slice(&(ehdr_size as u16).to_le_bytes());
        elf[54..56].copy_from_slice(&(phdr_size as u16).to_le_bytes());
        elf[56..58].copy_from_slice(&(segments.len() as u16).to_le_bytes());

        for (i, (seg, &offset)) in segments.iter().zip(&offsets).enumerate() {
            let ph = ehdr_size + i * phdr_size;
            elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
            elf[ph + 4..ph + 8].copy_from_slice(&7u32.to_le_bytes());
            elf[ph + 8..ph + 16].copy_from_slice(&(offset as u64).to_le_bytes());
            elf[ph + 16..ph + 24].copy_from_slice(&seg.vaddr.to_le_bytes());
            elf[ph + 24..ph + 32].copy_from_slice(&seg.vaddr.to_le_bytes());
            elf[ph + 32..ph + 40].copy_from_slice(&(seg.data.len() as u64).to_le_bytes());
            elf[ph + 40..ph + 48].copy_from_slice(&seg.mem_size.to_le_bytes());
            elf[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
            elf[offset..offset + seg.data.len()].copy_from_slice(seg.data);
        }

        elf
    }

    pub fn build_code(entry: u64, code: &[u32], mem_size: u64) -> Vec<u8> {
        let bytes = words_to_bytes(code);
        build(
            entry,
            &[Segment {
                vaddr: entry,
                data: &bytes,
                mem_size,
            }],
        )
    }

    fn align_up(value: usize, alignment: usize) -> usize {
        (value + alignment - 1) & !(alignment - 1)
    }

    fn align_up_congruent(value: usize, alignment: usize, remainder: usize) -> usize {
        let rem = value % alignment;
        let delta = (remainder + alignment - rem) % alignment;
        value.checked_add(delta).expect("alignment overflow")
    }
}

/// Shared build/run harness for Stage 5 bare-metal guests (`s5_*`).
#[allow(dead_code)]
pub mod s5_guest {
    use ruscv_sim::executor::{load_and_run, ExecutionResult};
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use tempfile::TempDir;

    const LINKER_SCRIPT: &str = "linker-s4.ld";

    fn command_available(command: &str) -> bool {
        Command::new(command)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn required_toolchain() -> Option<(String, String)> {
        let prefix =
            env::var("RISCV_PREFIX").unwrap_or_else(|_| "riscv64-unknown-elf-".to_string());
        let assembler = format!("{prefix}as");
        let linker = format!("{prefix}ld");
        if command_available(&assembler) && command_available(&linker) {
            Some((assembler, linker))
        } else {
            None
        }
    }

    fn skip_without_toolchain(guest: &str) -> bool {
        if required_toolchain().is_some() {
            return false;
        }
        let message = format!("riscv64-unknown-elf-as/ld unavailable; {guest} skipped");
        if env::var_os("RISCV_REQUIRE_RISCV_TOOLCHAIN").is_some() {
            panic!("{message}; CI requested a real guest run");
        }
        eprintln!("[SKIP] {message}");
        true
    }

    fn build_elf(guest: &str, source: &Path) -> (TempDir, PathBuf) {
        let (assembler, linker) = required_toolchain().expect("toolchain checked by the caller");
        let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let linker_script = repository
            .join("tests/bare-metal-riscv-test")
            .join(LINKER_SCRIPT);
        let temp = TempDir::new().expect("temporary s5 guest build directory");
        let object = temp.path().join(format!("{guest}.o"));
        let elf = temp.path().join(format!("{guest}.elf"));
        let assembled = Command::new(&assembler)
            .args(["-march=rv64ima_zicsr", "-mabi=lp64"])
            .arg(source)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap_or_else(|error| panic!("failed to invoke {assembler}: {error}"));
        assert!(
            assembled.status.success(),
            "assembling {} failed:\n{}",
            source.display(),
            String::from_utf8_lossy(&assembled.stderr)
        );
        let linked = Command::new(&linker)
            .arg(format!("-T{}", linker_script.display()))
            .arg(&object)
            .arg("-o")
            .arg(&elf)
            .output()
            .unwrap_or_else(|error| panic!("failed to invoke {linker}: {error}"));
        assert!(
            linked.status.success(),
            "linking {} failed:\n{}",
            Path::new(LINKER_SCRIPT).display(),
            String::from_utf8_lossy(&linked.stderr)
        );
        (temp, elf)
    }

    fn run_elf(elf: &Path, max_cycles: u64) -> (Output, ExecutionResult) {
        let cli = PathBuf::from(env!("CARGO_BIN_EXE_ruscv-sim"));
        let cli_result = Command::new(&cli)
            .args(["run", elf.to_str().expect("UTF-8 guest path")])
            .args(["--max-cycles", &max_cycles.to_string()])
            .output()
            .unwrap_or_else(|error| panic!("failed to run CLI: {error}"));
        let elf_data = std::fs::read(elf).expect("fresh guest ELF");
        let library = load_and_run(&elf_data, Some(max_cycles), None, None, false)
            .unwrap_or_else(|error| panic!("load_and_run failed: {error}"));
        (cli_result, library)
    }

    pub fn run_pass_test(guest: &str, max_cycles: u64) {
        if skip_without_toolchain(guest) {
            return;
        }
        let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let source = repository
            .join("tests/bare-metal-riscv-test/rv64i")
            .join(format!("{guest}.S"));
        let (_temp, elf) = build_elf(guest, &source);
        let (cli_result, library) = run_elf(&elf, max_cycles);
        assert!(
            cli_result.status.success(),
            "CLI {guest} failed with {}:\nstdout:\n{}\nstderr:\n{}",
            cli_result.status,
            String::from_utf8_lossy(&cli_result.stdout),
            String::from_utf8_lossy(&cli_result.stderr)
        );
        assert_eq!(library.exit_code, 0);
        assert!(!library.timed_out);
        assert!(library.error.is_none(), "{:?}", library.error);
    }

    pub fn run_negative_mutation_test(guest: &str, needle: &str, mutated: &str, max_cycles: u64) {
        if skip_without_toolchain(guest) {
            return;
        }
        let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let original = std::fs::read_to_string(
            repository
                .join("tests/bare-metal-riscv-test/rv64i")
                .join(format!("{guest}.S")),
        )
        .unwrap_or_else(|error| panic!("{guest} source: {error}"));
        assert_eq!(original.matches(needle).count(), 1);
        let source_text = original.replacen(needle, mutated, 1);
        let temp = TempDir::new().expect("mutated s5 source directory");
        let source = temp.path().join(format!("{guest}.S"));
        std::fs::write(&source, source_text).expect("write mutated source");
        let (_build, elf) = build_elf(guest, &source);
        let (cli_result, library) = run_elf(&elf, max_cycles);
        assert!(
            !cli_result.status.success(),
            "mutated {guest} passed the CLI:\n{}",
            String::from_utf8_lossy(&cli_result.stdout)
        );
        assert_ne!(library.exit_code, 0);
        assert!(!library.timed_out);
        assert!(library.error.is_none(), "{:?}", library.error);
    }
}
