//! CLI Integration Tests
//!
//! Tests for the complete CLI execution flow.
//! Tests the main.rs code paths for CLI execution.

use assert_cmd::cargo::cargo_bin_cmd;
use std::fs::File;
use std::io::Write;
use tempfile::TempDir;

/// Test: CLI help command
#[test]
fn test_cli_help() {
    let output = cargo_bin_cmd!("ruscv-sim").arg("--help").output().unwrap();
    assert!(output.status.success());
}

/// Test: CLI run command with --help
#[test]
fn test_cli_run_help() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// Test: CLI run with missing ELF file (should error)
#[test]
fn test_cli_run_missing_elf() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg("/nonexistent/path/test.elf")
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// Test: CLI run with invalid ELF (should error gracefully)
#[test]
fn test_cli_run_invalid_elf() {
    let temp_dir = TempDir::new().unwrap();
    let invalid_elf = temp_dir.path().join("invalid.elf");

    // Write invalid ELF content
    let mut file = File::create(&invalid_elf).unwrap();
    file.write_all(b"not an elf file").unwrap();

    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&invalid_elf)
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// Test: CLI run with verbose flag (should not panic)
#[test]
fn test_cli_run_verbose_flag() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    // Create minimal valid ELF
    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    // Just run with verbose - should not panic even if execution fails
    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--verbose")
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run with max_cycles flag
#[test]
fn test_cli_run_with_max_cycles() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run with tohost address
#[test]
fn test_cli_run_with_tohost() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--tohost")
        .arg("0x40008000")
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run with log-commits flag
#[test]
fn test_cli_run_with_log_commits() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");
    let log_file = temp_dir.path().join("commits.log");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--log-commits")
        .arg(&log_file)
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run with all flags combined
#[test]
fn test_cli_run_all_flags() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");
    let log_file = temp_dir.path().join("commits.log");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--max-cycles")
        .arg("1000")
        .arg("--tohost")
        .arg("0x40008000")
        .arg("--verbose")
        .arg("--log-commits")
        .arg(&log_file)
        .output();
}

/// Test: CLI with invalid subcommand
#[test]
fn test_cli_invalid_subcommand() {
    let output = cargo_bin_cmd!("ruscv-sim").arg("invalid").output().unwrap();
    assert!(!output.status.success());
}

/// Test: CLI with unknown flag
#[test]
fn test_cli_unknown_flag() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("--unknown-flag")
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// Test: CLI version command
#[test]
fn test_cli_version() {
    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// Test: CLI run with hex tohost address
#[test]
fn test_cli_run_hex_tohost() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--tohost")
        .arg("0xffffffff40008000")
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run with decimal tohost address
#[test]
fn test_cli_run_decimal_tohost() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let _ = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--tohost")
        .arg("1076917864448")
        .arg("--max-cycles")
        .arg("100")
        .output();
}

/// Test: CLI run processes the command
#[test]
fn test_cli_run_processes_command() {
    let temp_dir = TempDir::new().unwrap();
    let elf_file = temp_dir.path().join("test.elf");

    let minimal_elf = create_minimal_elf();
    let mut file = File::create(&elf_file).unwrap();
    file.write_all(&minimal_elf).unwrap();

    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_file)
        .arg("--max-cycles")
        .arg("100")
        .output()
        .unwrap();

    // Should have output (either success or execution error)
    assert!(!output.stdout.is_empty() || !output.stderr.is_empty());
}

/// Helper function to create a minimal ELF file for testing
fn create_minimal_elf() -> Vec<u8> {
    let mut elf = Vec::new();

    // ELF Header
    elf.extend_from_slice(&[0x7f, 0x45, 0x4c, 0x46]); // Magic
    elf.extend_from_slice(&[0x02, 0x01, 0x01, 0x00]); // 64-bit, little endian
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // Padding
    elf.extend_from_slice(&[0x02, 0x00]); // ET_EXEC
    elf.extend_from_slice(&[0xF3, 0x00]); // EM_RISCV (243)
    elf.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // EV_CURRENT
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // entry = 0
    elf.extend_from_slice(&[0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // phoff = 0x40
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // shoff = 0
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // RISC-V flags
    elf.extend_from_slice(&[0x40, 0x00]); // ehsize = 64
    elf.extend_from_slice(&[0x38, 0x00]); // phentsize = 56
    elf.extend_from_slice(&[0x01, 0x00]); // phnum = 1
    elf.extend_from_slice(&[0x00, 0x00]); // shentsize = 0
    elf.extend_from_slice(&[0x00, 0x00]); // shnum = 0
    elf.extend_from_slice(&[0x00, 0x00]); // shstrndx = 0

    // Program Header
    elf.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // PT_LOAD
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // p_flags
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // offset
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // vaddr
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // paddr
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // filesz
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // memsz
    elf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // align

    elf
}

// ---------------------------------------------------------------------------
// Milestone 9-B checkpoint/restore CLI
// ---------------------------------------------------------------------------

#[allow(dead_code)]
mod common;

use common::public_elf as elf;

fn addi(rd: u8, rs1: u8, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (u32::from(rs1) << 15) | (u32::from(rd) << 7) | 0x13
}
fn lui(rd: u8, imm20: u32) -> u32 {
    ((imm20 & 0xF_FFFF) << 12) | (u32::from(rd) << 7) | 0x37
}
fn sb(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (u32::from(rs2) << 20) | (u32::from(rs1) << 15) | ((u & 0x1F) << 7) | 0x23
}
fn sw(rs2: u8, rs1: u8, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25)
        | (u32::from(rs2) << 20)
        | (u32::from(rs1) << 15)
        | (2 << 12)
        | ((u & 0x1F) << 7)
        | 0x23
}
fn jal(rd: u32, imm: i32) -> u32 {
    let u = imm as u32;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3FF) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xFF) << 12)
        | (rd << 7)
        | 0x6F
}

/// Writes `OK\n` to the UART, then powers off through the test syscon.
fn uart_ok_elf() -> Vec<u8> {
    let code = [
        lui(10, 0x1_0000),
        addi(11, 0, i32::from(b'O')),
        sb(11, 10, 0),
        addi(11, 0, i32::from(b'K')),
        sb(11, 10, 0),
        addi(11, 0, i32::from(b'\n')),
        sb(11, 10, 0),
        lui(10, 0x100),
        lui(11, 0x5),
        addi(11, 11, 0x555),
        sw(11, 10, 0),
        jal(0, 0),
    ];
    elf::elf_with_code(&code, 0, true, false, 0x1_0000)
}

fn write_uart_ok_elf(dir: &TempDir) -> std::path::PathBuf {
    let elf = dir.path().join("uart_ok.elf");
    std::fs::write(&elf, uart_ok_elf()).unwrap();
    elf
}

fn parse_checkpoint_header(path: &std::path::Path) -> serde_json::Value {
    let bytes = std::fs::read(path).unwrap();
    assert!(bytes.starts_with(b"RSCVCKP1"));
    let header_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&bytes[16..16 + header_len]).unwrap()
}

fn run_cmd(args: &[&str]) -> std::process::Output {
    let mut cmd = cargo_bin_cmd!("ruscv-sim");
    cmd.args(args);
    cmd.output().unwrap()
}

#[test]
fn test_cli_checkpoint_on_uart_then_restore_continues() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("prompt.ckpt");
    let elf_arg = elf.to_str().unwrap();
    let ckpt_arg = checkpoint.to_str().unwrap();

    // Uninterrupted baseline.
    let baseline = run_cmd(&["run", elf_arg, "--max-cycles", "100000"]);
    assert!(baseline.status.success(), "{:?}", baseline);
    let baseline_stdout = String::from_utf8_lossy(&baseline.stdout);
    assert!(baseline_stdout.contains("OK\n"), "{baseline_stdout}");
    assert!(
        baseline_stdout.contains("Status:     SUCCESS"),
        "{baseline_stdout}"
    );

    // Checkpoint at the committed UART pattern and stop by default.
    let stopped = run_cmd(&[
        "run",
        elf_arg,
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        ckpt_arg,
        "--checkpoint-on-uart",
        "OK\\n",
    ]);
    assert!(stopped.status.success(), "{:?}", stopped);
    let stopped_stdout = String::from_utf8_lossy(&stopped.stdout);
    assert!(stopped_stdout.contains("OK\n"), "{stopped_stdout}");
    assert!(
        stopped_stdout.contains("Checkpoint written:"),
        "{stopped_stdout}"
    );
    assert!(stopped_stdout.contains("virtual_time="), "{stopped_stdout}");
    assert!(
        stopped_stdout.contains("deferral_steps="),
        "{stopped_stdout}"
    );
    assert!(
        stopped_stdout.contains("Status:     SUCCESS"),
        "{stopped_stdout}"
    );
    assert!(checkpoint.is_file(), "checkpoint file was not written");
    let header = parse_checkpoint_header(&checkpoint);
    assert_eq!(header["trigger"]["kind"], "uart_pattern");
    assert_eq!(header["boundary"]["deferral_steps"], 0);
    let checkpoint_vtime = header["boundary"]["virtual_time"].as_u64().unwrap();
    assert!(checkpoint_vtime > 0);

    // Restore and continue; UART output after the checkpoint must complete the
    // uninterrupted output and the guest must exit cleanly.
    let restored = run_cmd(&["run", "--restore", ckpt_arg, "--max-cycles", "100000"]);
    assert!(restored.status.success(), "{:?}", restored);
    let restored_stdout = String::from_utf8_lossy(&restored.stdout);
    assert!(
        restored_stdout.contains("Status:     SUCCESS"),
        "{restored_stdout}"
    );
    assert!(
        restored_stdout.contains("Restore start:"),
        "{restored_stdout}"
    );
    assert!(
        restored_stdout.contains("Restore final:"),
        "{restored_stdout}"
    );
    assert!(
        restored_stdout.contains(&format!("start_virtual_time={checkpoint_vtime}"))
            || restored_stdout.contains(&format!("virtual_time={checkpoint_vtime}")),
        "{restored_stdout}"
    );
    // The restored run must not re-emit bytes already delivered before the checkpoint.
    let restored_uart_prefix = restored_stdout
        .split("\n========== Execution Result ==========")
        .next()
        .unwrap();
    assert!(!restored_uart_prefix.contains("OK\n"), "{restored_stdout}");
}

#[test]
fn test_cli_checkpoint_at_vtime_and_restore_preserve_exit_code() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("vtime.ckpt");
    let elf_arg = elf.to_str().unwrap();
    let ckpt_arg = checkpoint.to_str().unwrap();

    let stopped = run_cmd(&[
        "run",
        elf_arg,
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        ckpt_arg,
        "--checkpoint-at-vtime",
        "3",
    ]);
    assert!(stopped.status.success(), "{:?}", stopped);
    let stdout = String::from_utf8_lossy(&stopped.stdout);
    assert!(stdout.contains("Checkpoint written:"), "{stdout}");
    let header = parse_checkpoint_header(&checkpoint);
    assert_eq!(header["trigger"]["kind"], "virtual_time");
    assert!(header["boundary"]["virtual_time"].as_u64().unwrap() >= 3);
    assert_eq!(header["boundary"]["deferral_steps"], 0);

    let restored = run_cmd(&["run", "--restore", ckpt_arg, "--max-cycles", "100000"]);
    assert!(restored.status.success(), "{:?}", restored);
    let restored_stdout = String::from_utf8_lossy(&restored.stdout);
    assert!(
        restored_stdout.contains("Status:     SUCCESS"),
        "{restored_stdout}"
    );
}

#[test]
fn test_cli_checkpoint_trigger_validation_errors() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let elf_arg = elf.to_str().unwrap();
    let ckpt = dir.path().join("x.ckpt");
    let ckpt_arg = ckpt.to_str().unwrap();

    for (args, needle) in [
        (
            vec!["run", elf_arg, "--checkpoint-out", ckpt_arg],
            "exactly one",
        ),
        (
            vec![
                "run",
                elf_arg,
                "--checkpoint-out",
                ckpt_arg,
                "--checkpoint-at-vtime",
                "1",
                "--checkpoint-on-uart",
                "OK",
            ],
            "cannot be used together",
        ),
        (
            vec!["run", elf_arg, "--checkpoint-at-vtime", "1"],
            "require --checkpoint-out",
        ),
        (
            vec![
                "run",
                elf_arg,
                "--checkpoint-out",
                ckpt_arg,
                "--checkpoint-at-vtime",
                "1",
                "--record-inputs",
                "r.jsonl",
            ],
            "--record-inputs",
        ),
        (
            vec![
                "run",
                elf_arg,
                "--checkpoint-out",
                ckpt_arg,
                "--checkpoint-at-vtime",
                "1",
                "--rbb-port",
                "9999",
            ],
            "--rbb-port",
        ),
        (
            vec![
                "run",
                elf_arg,
                "--checkpoint-out",
                ckpt_arg,
                "--checkpoint-at-vtime",
                "1",
                "--transport",
                "tlm",
            ],
            "--transport tlm",
        ),
    ] {
        let output = run_cmd(&args);
        assert!(!output.status.success(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(needle), "args={args:?} stderr={stderr}");
        assert!(!ckpt.exists(), "invalid invocation wrote checkpoint");
    }
}

#[test]
fn test_cli_checkpoint_not_taken_fails_without_file() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("never.ckpt");
    let output = run_cmd(&[
        "run",
        elf.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        checkpoint.to_str().unwrap(),
        "--checkpoint-on-uart",
        "NEVER-APPEARS",
    ]);
    assert!(!output.status.success(), "{:?}", output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(combined.contains("checkpoint"), "{combined}");
    assert!(combined.contains("not taken"), "{combined}");
    assert!(
        !checkpoint.exists(),
        "failed request must not create a checkpoint"
    );
}

#[test]
fn test_cli_restore_rejects_architectural_and_excluded_flags() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("restore.ckpt");
    let stopped = run_cmd(&[
        "run",
        elf.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        checkpoint.to_str().unwrap(),
        "--checkpoint-at-vtime",
        "3",
    ]);
    assert!(stopped.status.success(), "{:?}", stopped);
    let ckpt = checkpoint.to_str().unwrap();
    let elf_arg = elf.to_str().unwrap();

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["run", "--restore", ckpt, elf_arg], "positional ELF"),
        (vec!["run", "--restore", ckpt, "--isa", "rva23u64"], "--isa"),
        (
            vec!["run", "--restore", ckpt, "--board", "ruscv-virt"],
            "--board",
        ),
        (vec!["run", "--restore", ckpt, "--cpus", "2"], "--cpus"),
        (
            vec!["run", "--restore", ckpt, "--ram-size", "128M"],
            "--ram-size",
        ),
        (
            vec!["run", "--restore", ckpt, "--transport", "tlm"],
            "--transport tlm",
        ),
        (
            vec!["run", "--restore", ckpt, "--record-inputs", "r.jsonl"],
            "--record-inputs",
        ),
        (
            vec!["run", "--restore", ckpt, "--replay-inputs", "r.jsonl"],
            "--replay-inputs",
        ),
        (
            vec!["run", "--restore", ckpt, "--rbb-port", "9999"],
            "--rbb-port",
        ),
        (vec!["run", "--restore", ckpt, "--halted"], "--halted"),
        (
            vec!["run", "--restore", ckpt, "--disk", "disk.img"],
            "--disk",
        ),
        (
            vec![
                "run",
                "--restore",
                ckpt,
                "--checkpoint-out",
                "x",
                "--checkpoint-at-vtime",
                "1",
            ],
            "checkpoint",
        ),
    ];
    for (args, needle) in cases {
        let output = run_cmd(&args);
        assert!(!output.status.success(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(needle), "args={args:?} stderr={stderr}");
    }
}

#[test]
fn test_cli_restore_accepts_host_binding_flags() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("host.ckpt");
    let stats = dir.path().join("stats.json");
    let trace = dir.path().join("trace.jsonl");
    let log = dir.path().join("commits.log");
    let stopped = run_cmd(&[
        "run",
        elf.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        checkpoint.to_str().unwrap(),
        "--checkpoint-at-vtime",
        "3",
    ]);
    assert!(stopped.status.success(), "{:?}", stopped);

    let restored = run_cmd(&[
        "run",
        "--restore",
        checkpoint.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--console",
        "--warn-mmio",
        "--fast-path-stats",
        stats.to_str().unwrap(),
        "--trace-mmio",
        trace.to_str().unwrap(),
        "--log-commits",
        log.to_str().unwrap(),
    ]);
    assert!(restored.status.success(), "{:?}", restored);
    assert!(stats.is_file(), "fast-path stats not written");
    assert!(trace.is_file(), "trace not written");
    assert!(log.is_file(), "commit log not written");
    let stdout = String::from_utf8_lossy(&restored.stdout);
    assert!(stdout.contains("Status:     SUCCESS"), "{stdout}");
}

#[test]
fn test_cli_checkpoint_output_alias_is_rejected() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let before = std::fs::read(&elf).unwrap();
    let output = run_cmd(&[
        "run",
        elf.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        elf.to_str().unwrap(),
        "--checkpoint-at-vtime",
        "3",
    ]);
    assert!(!output.status.success(), "{:?}", output);
    let after = std::fs::read(&elf).unwrap();
    assert_eq!(
        before, after,
        "aliased checkpoint output modified the input ELF"
    );
}

#[test]
fn test_cli_restore_trace_alias_is_rejected() {
    let dir = TempDir::new().unwrap();
    let elf = write_uart_ok_elf(&dir);
    let checkpoint = dir.path().join("alias.ckpt");
    let stopped = run_cmd(&[
        "run",
        elf.to_str().unwrap(),
        "--max-cycles",
        "100000",
        "--checkpoint-out",
        checkpoint.to_str().unwrap(),
        "--checkpoint-at-vtime",
        "3",
    ]);
    assert!(stopped.status.success(), "{:?}", stopped);
    let before = std::fs::read(&checkpoint).unwrap();
    let output = run_cmd(&[
        "run",
        "--restore",
        checkpoint.to_str().unwrap(),
        "--trace-mmio",
        checkpoint.to_str().unwrap(),
    ]);
    assert!(!output.status.success(), "{:?}", output);
    assert_eq!(before, std::fs::read(&checkpoint).unwrap());
}

#[test]
fn test_cli_checkpoint_help_documents_flags() {
    let output = run_cmd(&["run", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--checkpoint-out",
        "--checkpoint-at-vtime",
        "--checkpoint-on-uart",
        "--restore",
    ] {
        assert!(help.contains(flag), "help missing {flag}:\n{help}");
    }
}

#[cfg(unix)]
#[test]
fn test_cli_run_non_utf8_elf_path_executes_cleanly() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = TempDir::new().unwrap();
    let elf_path = dir
        .path()
        .join(OsString::from_vec(b"non_utf8_\xff.elf".to_vec()));
    std::fs::write(&elf_path, uart_ok_elf()).unwrap();

    let output = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&elf_path)
        .arg("--max-cycles")
        .arg("100000")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains("OK\n"), "stdout={stdout}");
    assert!(stdout.contains("Status:     SUCCESS"), "stdout={stdout}");
}

#[cfg(unix)]
#[test]
fn test_cli_non_utf8_and_utf8_error_diagnostics_match() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = TempDir::new().unwrap();

    // Missing ELF
    let utf8_missing = dir.path().join("missing.elf");
    let non_utf8_missing = dir
        .path()
        .join(OsString::from_vec(b"missing_\xff.elf".to_vec()));
    let u_miss = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&utf8_missing)
        .output()
        .unwrap();
    let n_miss = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&non_utf8_missing)
        .output()
        .unwrap();
    assert_eq!(u_miss.status, n_miss.status);
    assert!(!u_miss.status.success());
    let u_miss_err = String::from_utf8_lossy(&u_miss.stderr);
    let n_miss_err = String::from_utf8_lossy(&n_miss.stderr);
    assert!(
        u_miss_err.contains("Execution failed: ELF loading failed:"),
        "{u_miss_err}"
    );
    assert_eq!(
        u_miss.stderr, n_miss.stderr,
        "stderr mismatch: utf8={u_miss_err:?} non_utf8={n_miss_err:?}"
    );

    // Invalid ELF
    let utf8_bad = dir.path().join("bad.elf");
    let non_utf8_bad = dir
        .path()
        .join(OsString::from_vec(b"bad_\xff.elf".to_vec()));
    std::fs::write(&utf8_bad, b"not an elf").unwrap();
    std::fs::write(&non_utf8_bad, b"not an elf").unwrap();
    let u_bad = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&utf8_bad)
        .output()
        .unwrap();
    let n_bad = cargo_bin_cmd!("ruscv-sim")
        .arg("run")
        .arg(&non_utf8_bad)
        .output()
        .unwrap();
    assert_eq!(u_bad.status, n_bad.status);
    assert!(!u_bad.status.success());
    let u_bad_err = String::from_utf8_lossy(&u_bad.stderr);
    let n_bad_err = String::from_utf8_lossy(&n_bad.stderr);
    assert!(
        u_bad_err.contains("Execution failed: ELF loading failed:"),
        "{u_bad_err}"
    );
    assert_eq!(
        u_bad.stderr, n_bad.stderr,
        "stderr mismatch: utf8={u_bad_err:?} non_utf8={n_bad_err:?}"
    );
}
