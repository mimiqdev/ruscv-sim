//! Milestone 10-B part 2 device-tree contract and Linux validator negative controls.
//!
//! The real 4-Hart Linux boots run through `scripts/verify_linux_smp.sh --aia`;
//! these tests compile both AIA device trees warning-free and exercise the
//! strict `--validate-log` / `--validate-trace` validator against synthetic
//! passing logs plus wrong-mode, wrong-IRQ-chip and MMIO-trace failures.

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run_validator(args: &[&str]) -> std::process::Output {
    Command::new("bash")
        .arg(repo_root().join("scripts/verify_linux_smp.sh"))
        .args(args)
        .current_dir(repo_root())
        .output()
        .expect("run verify_linux_smp.sh validator")
}

fn irq_row(
    id: &str,
    counts: [u32; 4],
    chip: &str,
    hwirq: u32,
    extra: &str,
    action: &str,
) -> String {
    format!(
        "{id}: {} {} {} {} {chip} {hwirq} Level {extra}{action}",
        counts[0], counts[1], counts[2], counts[3]
    )
}

fn synthetic_log(mode: &str) -> String {
    let chip = match mode {
        "aplic" => "APLIC-DIRECT",
        "aplic-imsic" => "APLIC-MSI-d000000.interrupt-controller",
        _ => "SiFive PLIC",
    };
    let extra = if mode == "aplic-imsic" {
        "-fasteoi "
    } else {
        ""
    };
    let mut out = String::new();
    out.push_str("Boot HART ID                : 1\n");
    if mode == "aplic" {
        out.push_str("[    0.000000] riscv-intc: 64 local interrupts mapped using AIA\n");
        out.push_str("[    0.010000] riscv: providing IPIs using SBI IPI extension\n");
        out.push_str(
            "[    0.251307] riscv-aplic d000000.interrupt-controller: 31 interrupts directly connected to 4 CPUs\n",
        );
    } else if mode == "aplic-imsic" {
        out.push_str("[    0.000000] riscv-intc: 64 local interrupts mapped using AIA\n");
        out.push_str(
            "[    0.000000] riscv-imsic: interrupt-controller@28000000: providing IPIs using interrupt 1\n",
        );
        out.push_str(
            "[    0.250684] riscv-imsic: interrupt-controller@28000000:  hart-index-bits: 2,  guest-index-bits: 3\n",
        );
        out.push_str(
            "[    0.250716] riscv-imsic: interrupt-controller@28000000: per-CPU IDs 255 at base address 0x0000000028000000\n",
        );
        out.push_str(
            "[    0.304294] riscv-aplic d000000.interrupt-controller: 31 interrupts forwarded to MSI base 0x0000000028000000\n",
        );
    } else {
        out.push_str("[    0.232847] riscv-plic: plic@c000000: mapped 31 interrupts with 4 handlers for 8 contexts.\n");
    }
    out.push_str("=== RUSCV-SMP-READY ===\n");
    out.push_str("=== CPUINFO-BEGIN ===\n");
    for cpu in 0..4 {
        out.push_str(&format!("processor\t: {cpu}\nmmu\t\t: sv57\n"));
    }
    out.push_str("=== CPUINFO-END ===\n");
    out.push_str("EXT4_MOUNT_VERIFIED=ext4\n");
    out.push_str("EXT4_CPU1_VERIFY=PASS\n");
    out.push_str("EXT4_CPU2_VERIFY=PASS\n");
    out.push_str("CONCURRENT_EXT4=PASS\n");
    out.push_str("EXT4_UMOUNT=PASS\n");
    for i in 0..4 {
        out.push_str(&format!("WORKER_{i}_SUM=820\n"));
    }
    out.push_str("FUTEX_PASS:rounds=16:final=32:parent_cpu=0:child_cpu=2:waited=33:woke=32\n");
    for cpu in 1..4 {
        out.push_str(&format!("CPU{cpu}_OFFLINE=0\nCPU{cpu}_ONLINE=1\n"));
    }
    out.push_str("PARALLEL_RC=0:0:0:0:0:0:0:0\n");
    out.push_str("Status:     SUCCESS\n");

    let timer = irq_row(
        "10",
        [100, 100, 100, 100],
        "RISC-V INTC",
        5,
        "",
        "riscv-timer",
    );
    let uart = irq_row("12", [5, 0, 0, 0], chip, 10, extra, "ttyS0");
    let ipis =
        "IPI0: 10 10 10 10  Rescheduling interrupts\nIPI1: 20 20 20 20  Function call interrupts\n";

    out.push_str("=== IRQ-BEFORE ===\n");
    out.push_str(&timer);
    out.push('\n');
    out.push_str(&uart);
    out.push('\n');
    out.push_str(&irq_row("14", [10, 0, 0, 0], chip, 8, extra, "virtio0"));
    out.push('\n');
    out.push_str(ipis);
    out.push_str("VBLK_IRQ=14\n");

    out.push_str("=== IRQ-AFTER-CPU1 ===\n");
    out.push_str(&timer);
    out.push('\n');
    out.push_str(&uart);
    out.push('\n');
    out.push_str(&irq_row("14", [10, 6, 0, 0], chip, 8, extra, "virtio0"));
    out.push('\n');
    out.push_str(ipis);
    out.push_str("SMP_AFFINITY_CPU2=4\n");

    out.push_str("=== IRQ-AFTER-CPU2 ===\n");
    out.push_str(&timer);
    out.push('\n');
    out.push_str(&uart);
    out.push('\n');
    out.push_str(&irq_row("14", [10, 6, 7, 0], chip, 8, extra, "virtio0"));
    out.push('\n');
    out.push_str(ipis);
    out.push_str("EXT4_CPU2_VERIFY=PASS\n");

    for idx in 1..=2 {
        let cpu = if idx == 1 { 1 } else { 3 };
        out.push_str(&format!("=== RVV_WORKER_{idx}_START ===\n"));
        out.push_str(&format!("WORKER_CPU={cpu}\n"));
        out.push_str(
            "VLENB=16\nCOMPUTE=PASS INT=138 FP=42300000\nCTX_SWITCH=PASS:4\nSIG_RVV=PASS\n",
        );
        out.push_str(&format!("=== RVV_WORKER_{idx}_END ===\n"));
    }

    out.push_str("=== IRQ-FINAL ===\n");
    out.push_str(&timer);
    out.push('\n');
    out.push_str(&uart);
    out.push('\n');
    out.push_str(&irq_row("14", [10, 6, 8, 0], chip, 8, extra, "virtio0"));
    out.push('\n');
    out.push_str(ipis);
    out.push_str("=== RUSCV-SMP-DONE ===\n");
    out
}

fn trace_record(
    hart: Option<u32>,
    pc: Option<&str>,
    privilege: Option<&str>,
    device: &str,
    paddr: &str,
    offset: &str,
    value: &str,
) -> Value {
    json!({
        "seq": 0,
        "virtual_time": 1000,
        "mtime": 1000,
        "hart_id": hart,
        "pc": pc,
        "privilege": privilege,
        "device": device,
        "paddr": paddr,
        "offset": offset,
        "access": "Write",
        "width": 4,
        "value": value,
        "old_value": null,
        "status": "Ok",
    })
}

fn push_trace(recs: &mut Vec<Value>, mut rec: Value) {
    let seq = recs.len() as u64;
    rec["seq"] = json!(seq);
    rec["virtual_time"] = json!(1000 + seq);
    rec["mtime"] = json!(1000 + seq);
    recs.push(rec);
}

fn synthetic_trace_records() -> Vec<Value> {
    let mut recs: Vec<Value> = Vec::new();

    // Pre-boot secondary-Hart HSM start (allowed, M-mode OpenSBI).
    push_trace(
        &mut recs,
        trace_record(
            Some(1),
            Some("0x0000000080027d00"),
            Some("Machine"),
            "clint",
            "0x0000000002000000",
            "0x0",
            "0x1",
        ),
    );
    push_trace(
        &mut recs,
        trace_record(
            Some(0),
            Some("0x0000000080027d3a"),
            Some("Machine"),
            "clint",
            "0x0000000002000000",
            "0x0",
            "0x0",
        ),
    );

    // UART console marker: defines the validator's post-boot boundary.
    for byte in b"=== RUSCV-SMP-READY ===" {
        let mut rec = trace_record(
            Some(1),
            Some("0xffffffff804e4d8e"),
            Some("Supervisor"),
            "uart16550",
            "0x0000000010000000",
            "0x0",
            &format!("0x{byte:x}"),
        );
        rec["width"] = json!(1);
        push_trace(&mut recs, rec);
    }

    // Hotplug cycle for each non-boot Hart: offline clear, HSM start
    // broadcast, wake clear; all M-mode OpenSBI firmware.
    for target in [0u32, 2, 3] {
        let off = format!("0x{:x}", target * 4);
        let paddr = format!("0x{:016x}", 0x0200_0000 + target * 4);
        push_trace(
            &mut recs,
            trace_record(
                Some(target),
                Some("0x0000000080027d3a"),
                Some("Machine"),
                "clint",
                &paddr,
                &off,
                "0x0",
            ),
        );
        push_trace(
            &mut recs,
            trace_record(
                Some(1),
                Some("0x0000000080027d00"),
                Some("Machine"),
                "clint",
                &paddr,
                &off,
                "0x1",
            ),
        );
        push_trace(
            &mut recs,
            trace_record(
                Some(target),
                Some("0x0000000080027d3a"),
                Some("Machine"),
                "clint",
                &paddr,
                &off,
                "0x0",
            ),
        );
    }

    // S-mode IPI doorbells (IMSIC_IPI_ID = 1) to all four S-level pages.
    for hart in 0..4u32 {
        let paddr = format!("0x{:016x}", 0x2800_0000 + hart * 0x8000);
        push_trace(
            &mut recs,
            trace_record(
                Some(hart),
                Some("0xffffffff80450658"),
                Some("Supervisor"),
                "imsic-s",
                &paddr,
                "0x0",
                "0x1",
            ),
        );
    }

    // Platform-origin APLIC-forwarded wired MSI to an S-level IMSIC page.
    push_trace(
        &mut recs,
        trace_record(
            None,
            None,
            None,
            "imsic-s",
            "0x0000000028008000",
            "0x0",
            "0x2",
        ),
    );
    recs
}

fn write_trace(path: &std::path::Path, recs: &[Value]) {
    let mut out = String::new();
    for rec in recs {
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    fs::write(path, out).unwrap();
}

fn write_file(dir: &TempDir, name: &str, content: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, content).unwrap();
    path
}

fn validate(dir: &TempDir, mode: &str, log: &str, trace: Option<&[Value]>) -> std::process::Output {
    let log_path = write_file(dir, "guest.log", log);
    let mut args = vec!["--aia", mode, "--validate-log"];
    let log_s = log_path.to_str().unwrap();
    args.push(log_s);
    let trace_path;
    if let Some(recs) = trace {
        trace_path = dir.path().join("trace.jsonl");
        write_trace(&trace_path, recs);
        args.push("--validate-trace");
        args.push(trace_path.to_str().unwrap());
    }
    run_validator(&args)
}

#[test]
fn aia_4cpu_device_trees_compile_without_warnings_and_meet_contract() {
    // Only the compile step needs `dtc`; the contract checks always run.
    let has_dtc = Command::new("dtc").arg("--version").output().is_ok();
    if !has_dtc {
        eprintln!("SKIPPED: dtc not found, device trees are not compiled");
    }
    let tmp = TempDir::new().unwrap();
    let direct_path = repo_root().join("docs/platforms/ruscv-virt-4cpu-aplic.dts");
    let msi_path = repo_root().join("docs/platforms/ruscv-virt-4cpu-aplic-imsic.dts");
    for (path, expected_model) in [
        (&direct_path, "ruscv-sim,virt-rva23s64-4cpu-aplic"),
        (&msi_path, "ruscv-sim,virt-rva23s64-4cpu-aplic-imsic"),
    ] {
        if has_dtc {
            let out = tmp.path().join("out.dtb");
            let output = Command::new("dtc")
                .args(["-I", "dts", "-O", "dtb", "-o"])
                .arg(&out)
                .arg(path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "dtc failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.stderr.is_empty(),
                "dtc emitted warnings for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains(expected_model), "{} model", path.display());
        assert_eq!(
            text.matches("riscv,num-sources = <31>;").count(),
            2,
            "{} must declare num-sources=31 on both APLIC domains",
            path.display()
        );
        assert_eq!(
            text.matches("interrupt-parent = <&aplic_s>;").count(),
            2,
            "{} UART and virtio must route to the S-level APLIC domain",
            path.display()
        );
        assert_eq!(
            text.matches("interrupts = <10 4>;").count(),
            1,
            "{} UART APLIC specifier",
            path.display()
        );
        assert_eq!(
            text.matches("interrupts = <8 4>;").count(),
            1,
            "{} virtio APLIC specifier",
            path.display()
        );
        assert!(
            !text.contains("sifive,plic")
                && !text.contains("riscv,plic")
                && !text.contains("plic@"),
            "{} must not contain a PLIC node",
            path.display()
        );
        for cpu in 0..4 {
            let start = text
                .find(&format!("cpu{cpu}: cpu@{cpu} {{"))
                .unwrap_or_else(|| panic!("{} missing cpu{cpu}", path.display()));
            let end = text[start..].find("};").unwrap() + start;
            let block = &text[start..end];
            assert!(
                block.contains("\"smaia\"") && block.contains("\"ssaia\""),
                "{} cpu{cpu} must add smaia and ssaia",
                path.display()
            );
        }
        let is_msi = path == &msi_path;
        if is_msi {
            assert_eq!(
                text.matches("riscv,num-ids = <255>;").count(),
                2,
                "{} both IMSIC nodes declare num-ids=255",
                path.display()
            );
            assert!(
                text.contains("reg = <0x0 0x24000000 0x0 0x4000>;"),
                "{} M-level IMSIC base/stride",
                path.display()
            );
            assert!(
                text.contains("reg = <0x0 0x28000000 0x0 0x20000>;"),
                "{} S-level IMSIC base/stride",
                path.display()
            );
            assert_eq!(
                text.matches("riscv,guest-index-bits = <3>;").count(),
                1,
                "{} S-level guest-index-bits",
                path.display()
            );
            assert!(text.contains("msi-parent = <&imsic_m>;"));
            assert!(text.contains("msi-parent = <&imsic_s>;"));
            assert_eq!(
                text.matches("riscv,children = <&aplic_s>;").count(),
                1,
                "{} root children",
                path.display()
            );
            assert_eq!(
                text.matches("riscv,delegation = <&aplic_s 1 31>;").count(),
                1,
                "{} root delegation 1..31",
                path.display()
            );
        } else {
            assert!(text.contains("riscv,children = <&aplic_s>;"));
            assert!(text.contains("riscv,delegation = <&aplic_s 1 31>;"));
            assert!(!text.contains("msi-parent"));
            assert_eq!(
                text.matches("interrupts-extended =").count(),
                3,
                "{} CLINT plus both APLIC domains use interrupts-extended",
                path.display()
            );
            assert!(text.contains("<&cpu0_intc 11>"));
            assert!(text.contains("<&cpu0_intc 9>"));
        }
    }
}

#[test]
fn validator_accepts_synthetic_logs_per_mode() {
    let tmp = TempDir::new().unwrap();
    for mode in ["none", "aplic", "aplic-imsic"] {
        let log = synthetic_log(mode);
        let trace = (mode == "aplic-imsic").then(synthetic_trace_records);
        let out = validate(&tmp, mode, &log, trace.as_deref());
        assert!(
            out.status.success(),
            "mode {mode} validator rejected synthetic valid log:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn validator_rejects_wrong_mode_irq_chip_and_plic_logs() {
    let tmp = TempDir::new().unwrap();
    let trace = synthetic_trace_records();

    // PLIC-tree log (the default no-option scenario) must fail under both AIA modes.
    let plic_log = synthetic_log("none");
    for mode in ["aplic", "aplic-imsic"] {
        let t = (mode == "aplic-imsic").then_some(trace.as_slice());
        let out = validate(&tmp, mode, &plic_log, t);
        assert!(
            !out.status.success(),
            "PLIC log must be rejected in {mode} mode; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Direct-mode log must fail as MSI, and MSI-mode log must fail as direct.
    let direct_log = synthetic_log("aplic");
    let out = validate(&tmp, "aplic-imsic", &direct_log, Some(&trace));
    assert!(!out.status.success(), "direct log accepted as aplic-imsic");
    let msi_log = synthetic_log("aplic-imsic");
    let out = validate(&tmp, "aplic", &msi_log, None);
    assert!(!out.status.success(), "msi log accepted as aplic");

    // Wrong chip name on either the UART or virtio row must be rejected.
    for (action, mode) in [("ttyS0", "aplic"), ("virtio0", "aplic")] {
        let mut wrong = direct_log.clone();
        let mut changed = false;
        let lines: Vec<String> = wrong
            .lines()
            .map(|line| {
                if line.contains(action) && line.contains("APLIC-DIRECT") {
                    changed = true;
                    line.replace("APLIC-DIRECT", "APLIC-DIRECT-WRONG")
                } else {
                    line.to_string()
                }
            })
            .collect();
        assert!(changed, "test mutation did not find {action} row");
        wrong = lines.join("\n") + "\n";
        let out = validate(&tmp, mode, &wrong, None);
        assert!(
            !out.status.success(),
            "wrong chip on {action} row was accepted"
        );
    }
    let mut wrong_msi = msi_log.clone();
    let mut changed = false;
    let lines: Vec<String> = wrong_msi
        .lines()
        .map(|line| {
            if line.contains("virtio0") && line.contains("APLIC-MSI-") {
                changed = true;
                line.replace("APLIC-MSI-d000000.interrupt-controller", "APLIC-MSI-wrong")
            } else {
                line.to_string()
            }
        })
        .collect();
    assert!(changed);
    wrong_msi = lines.join("\n") + "\n";
    let out = validate(&tmp, "aplic-imsic", &wrong_msi, Some(&trace));
    assert!(!out.status.success(), "wrong MSI chip accepted");
}

#[test]
fn validator_rejects_bad_msi_traces() {
    let tmp = TempDir::new().unwrap();
    let log = synthetic_log("aplic-imsic");
    let base = synthetic_trace_records();

    // Missing trace entirely.
    let out = validate(&tmp, "aplic-imsic", &log, None);
    assert!(
        !out.status.success(),
        "aplic-imsic log accepted without trace"
    );

    // S-mode (Linux) CLINT msip write must be rejected.
    let mut bad = base.clone();
    let rec = trace_record(
        Some(2),
        Some("0xffffffff80800000"),
        Some("Supervisor"),
        "clint",
        "0x0000000002000008",
        "0x8",
        "0x1",
    );
    push_trace(&mut bad, rec);
    let out = validate(&tmp, "aplic-imsic", &log, Some(&bad));
    assert!(!out.status.success(), "S-mode CLINT msip write accepted");

    // Extra post-boot Machine/OpenSBI msip write (not one of the 3 hotplug starts) fails.
    let mut bad = base.clone();
    let rec = trace_record(
        Some(1),
        Some("0x0000000080027d00"),
        Some("Machine"),
        "clint",
        "0x0000000002000000",
        "0x0",
        "0x1",
    );
    push_trace(&mut bad, rec);
    let out = validate(&tmp, "aplic-imsic", &log, Some(&bad));
    assert!(
        !out.status.success(),
        "extra post-boot CLINT msip start accepted"
    );

    // Missing one Hart's S-level IMSIC IPI doorbell write fails.
    let mut bad = base.clone();
    let without_hart3: Vec<Value> = bad
        .drain(..)
        .filter(|r| {
            !(r["device"] == "imsic-s"
                && r["privilege"] == "Supervisor"
                && r["paddr"] == "0x0000000028018000")
        })
        .collect();
    let out = validate(&tmp, "aplic-imsic", &log, Some(&without_hart3));
    assert!(
        !out.status.success(),
        "missing S-level IMSIC IPI page accepted"
    );

    // Missing APLIC-forwarded Platform-origin MSI doorbell write fails.
    let without_platform_msi: Vec<Value> = base
        .iter()
        .filter(|r| !(r["device"] == "imsic-s" && r["hart_id"].is_null()))
        .cloned()
        .collect();
    let out = validate(&tmp, "aplic-imsic", &log, Some(&without_platform_msi));
    assert!(
        !out.status.success(),
        "missing APLIC MSI doorbell trace accepted"
    );

    // Missing IMSIC IPI ownership line in the Linux log fails.
    let no_imsic_ipi = log.replace(
        "riscv-imsic: interrupt-controller@28000000: providing IPIs using interrupt 1",
        "riscv: providing IPIs using SBI IPI extension",
    );
    let out = validate(&tmp, "aplic-imsic", &no_imsic_ipi, Some(&base));
    assert!(
        !out.status.success(),
        "SBI IPI fallback log accepted as IMSIC mode"
    );
}
