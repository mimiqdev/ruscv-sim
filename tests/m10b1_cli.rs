//! Milestone 10-B part 1 CLI fail-closed and diagnostics proofs.

use std::path::PathBuf;
use std::process::Command;

fn elf_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/m9_golden/add.elf")
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ruscv-sim"))
}

fn run(args: &[&str]) -> std::process::Output {
    cli().args(args).output().expect("run ruscv-sim")
}

fn utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn aia_cli_modes_succeed_and_restore_rejects_configuration_flags() {
    let elf = elf_fixture();
    let elf_s = elf.to_str().unwrap();
    for extra in [
        vec!["--aia", "none"],
        vec!["--aia", "aplic"],
        vec!["--aia", "aplic", "--aia-guests", "0"],
        vec![
            "--aia",
            "aplic-imsic",
            "--aia-guests",
            "1",
            "--isa",
            "rva23s64",
        ],
    ] {
        let mut args = vec!["run", elf_s, "--max-cycles", "100000"];
        args.extend(extra.iter().copied());
        let out = run(&args);
        assert!(
            out.status.success(),
            "args={args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            utf8(&out.stdout),
            utf8(&out.stderr)
        );
    }

    let ckpt =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/m9_golden/checkpoint.bin");
    for extra in [
        vec!["--aia", "aplic"],
        vec!["--aia-guests", "1"],
        vec!["--aia", "none", "--aia-guests", "0"],
    ] {
        let mut args = vec!["run", "--restore", ckpt.to_str().unwrap()];
        args.extend(extra.iter().copied());
        let out = run(&args);
        assert!(
            !out.status.success(),
            "restore with {extra:?} must be rejected"
        );
        let stderr = utf8(&out.stderr);
        assert!(
            stderr.contains("--restore does not accept --aia or --aia-guests"),
            "unexpected restore rejection: {stderr}"
        );
    }
}

#[test]
fn aia_cli_fail_closed_rules_section9() {
    let elf = elf_fixture();
    let elf_s = elf.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let bootrom = tmp.path().join("bootrom.bin");
    std::fs::write(&bootrom, [0u8; 4]).unwrap();

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["run", elf_s, "--aia", "bogus"], "invalid --aia mode"),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic",
                "--transport",
                "tlm",
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic",
                "--board",
                "ruscv-ref-soc",
                "--bootrom",
                bootrom.to_str().unwrap(),
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "none",
                "--aia-guests",
                "1",
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic",
                "--aia-guests",
                "1",
                "--hypervisor=true",
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic-imsic",
                "--aia-guests",
                "1",
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic-imsic",
                "--aia-guests",
                "1",
                "--isa",
                "rva23s64",
                "--hypervisor=false",
                "--max-cycles",
                "10",
            ],
            "unsupported AIA configuration",
        ),
        (
            vec![
                "run",
                elf_s,
                "--aia",
                "aplic-imsic",
                "--aia-guests",
                "8",
                "--isa",
                "rva23s64",
                "--max-cycles",
                "10",
            ],
            "outside the supported range 0..=7",
        ),
    ];
    for (args, needle) in cases {
        let out = run(&args);
        let stderr = utf8(&out.stderr);
        assert!(
            !out.status.success(),
            "args={args:?} must fail closed; stdout={}",
            utf8(&out.stdout)
        );
        assert!(
            stderr.contains(needle),
            "args={args:?}: expected {needle:?} in stderr:\n{stderr}"
        );
    }
}

fn li(code: &mut Vec<u32>, rd: u32, value: u64) {
    let lo32 = value as u32;
    let hi20 = (lo32.wrapping_add(0x800) >> 12) & 0xF_FFFF;
    let lo12 = ((lo32 << 20) >> 20) as i32;
    let lui = (hi20 << 12) | (rd << 7) | 0x37;
    code.push(lui);
    if lo12 != 0 {
        let addi = (((lo12 as u32) & 0xFFF) << 20) | (rd << 15) | (rd << 7) | 0x13;
        code.push(addi);
    }
    if value > u64::from(i32::MAX as u32) {
        let slli = (32 << 20) | (rd << 15) | (1 << 12) | (rd << 7) | 0x13;
        let srli = (32 << 20) | (rd << 15) | (5 << 12) | (rd << 7) | 0x13;
        code.push(slli);
        code.push(srli);
    }
}

fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1F) << 7) | 0x23
}

fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let u = (imm as u32) & 0xFFF;
    ((u >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1F) << 7) | 0x23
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

fn write_mmio(code: &mut Vec<u32>, addr: u64, value: u64) {
    li(code, 10, addr);
    li(code, 11, value);
    code.push(sw(11, 10, 0));
}

fn dropped_msi_program() -> Vec<u8> {
    let root = 0x0C00_0000u64;
    let mut code = Vec::new();
    // M MSI base PPN 0x00024000, LHXW = 0 (single hart).
    write_mmio(&mut code, root + 0x1BC0, 0x0002_4000);
    write_mmio(&mut code, root + 0x1BC4, 0);
    // Source 5 detached, EIID 7, enabled, IE=1, setipnum -> forwarded Ok.
    write_mmio(&mut code, root + 0x0004 + 4 * 4, 1);
    write_mmio(&mut code, root + 0x3000 + 5 * 4, 7);
    write_mmio(&mut code, root + 0x1EDC, 5);
    write_mmio(&mut code, root, 1 << 8);
    write_mmio(&mut code, root + 0x1CDC, 5);
    // Source 6 with EIID 0 is dropped (invalid identity).
    write_mmio(&mut code, root + 0x0004 + 5 * 4, 1);
    write_mmio(&mut code, root + 0x3000 + 6 * 4, 0);
    write_mmio(&mut code, root + 0x1EDC, 6);
    write_mmio(&mut code, root + 0x1CDC, 6);
    // Exit success via tohost.
    li(&mut code, 28, 0x8000_1000);
    li(&mut code, 29, 1);
    code.push(sd(29, 28, 0));
    code.push(jal(0, 0));
    code.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn cli_trace_and_warn_mmio_report_aplic_forwarded_and_dropped_msi() {
    let tmp = tempfile::tempdir().unwrap();
    let raw = tmp.path().join("aplic_msi.bin");
    let trace = tmp.path().join("trace.jsonl");
    std::fs::write(&raw, dropped_msi_program()).unwrap();
    let out = run(&[
        "run",
        raw.to_str().unwrap(),
        "--raw",
        "--load-addr",
        "0x80000000",
        "--tohost",
        "0x80001000",
        "--ram-size",
        "1M",
        "--max-cycles",
        "10000",
        "--aia",
        "aplic-imsic",
        "--trace-mmio",
        trace.to_str().unwrap(),
        "--trace-mmio-filter",
        "imsic-m",
        "--warn-mmio",
    ]);
    assert!(
        out.status.success(),
        "CLI MSI raw program failed:\nstdout:\n{}\nstderr:\n{}",
        utf8(&out.stdout),
        utf8(&out.stderr)
    );
    let stderr = utf8(&out.stderr);
    assert!(
        stderr.contains("[WARN][mmio] hart=none")
            && stderr.contains("paddr=0x0000000024000000")
            && stderr.contains("reason=PermissionDenied"),
        "expected dropped-MSI warning, got:\n{stderr}"
    );
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "expected two APLIC MSI trace records: {lines:?}"
    );
    for rec in &lines {
        assert_eq!(rec["device"], "imsic-m");
        assert!(rec["hart_id"].is_null());
        assert!(rec["pc"].is_null());
        assert!(rec["privilege"].is_null());
        assert_eq!(rec["access"], "Write");
        assert_eq!(rec["width"], 4);
        assert_eq!(rec["paddr"], "0x0000000024000000");
    }
    assert_eq!(lines[0]["value"], "0x7");
    assert_eq!(lines[0]["status"], "Ok");
    assert_eq!(lines[1]["value"], "0x0");
    assert_eq!(lines[1]["status"], "Fault(PermissionDenied)");
}
