//! Milestone 10-C part 1 KVM hardware guest-file validator controls.
//!
//! Exercises `scripts/verify_kvm_guest.sh` strict AIA validation against
//! synthetic logs and MMIO traces. These checks do not need `dtc` or any
//! optional host tool: the script's `--verify-log` path runs only Python.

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
        .arg(repo_root().join("scripts/verify_kvm_guest.sh"))
        .args(args)
        .current_dir(repo_root())
        .output()
        .expect("run verify_kvm_guest.sh validator")
}

const GUEST_ISA: &str = "rv64imafdc_zicbom_zicboz_zicntr_zicond_zicsr_zifencei_zihintntl_zihintpause_zihpm_zimop_zawrs_zfa_zfhmin_zca_zcb_zcd_zcmop_zba_zbb_zbs_zvbb_zvfhmin_zvkb_smstateen_ssaia_sscofpmf_sstc_svinval_svnapot_svpbmt";

fn synthetic_aia_log(guest_file_count: u32) -> String {
    let mut lines: Vec<String> = Vec::new();
    let push = |lines: &mut Vec<String>, line: &str| lines.push(line.to_string());
    push(&mut lines, "OpenSBI v1.9");
    push(&mut lines, "Boot HART Base ISA          : rv64imafdcvh");
    push(&mut lines, "Linux version 6.12.120 (host) #1");
    push(&mut lines, "SBI implementation ID=0x1 Version=0x10009");
    push(
        &mut lines,
        "riscv-imsic: interrupt-controller@28000000:  hart-index-bits: 0,  guest-index-bits: 3",
    );
    push(
        &mut lines,
        "riscv-aplic d000000.interrupt-controller: 31 interrupts forwarded to MSI base 0x0000000028000000",
    );
    push(&mut lines, "kvm [1]: hypervisor extension available");
    push(
        &mut lines,
        "kvm [1]: using Sv57x4 G-stage page table format",
    );
    push(&mut lines, "kvm [1]: VMID 14 bits available");
    push(
        &mut lines,
        &format!("kvm [1]: AIA available with {guest_file_count} guest external interrupts"),
    );
    push(&mut lines, "=== RUSCV-KVM-HOST-READY ===");
    push(&mut lines, "HOST-DEV-KVM:OK");
    push(&mut lines, "=== LAUNCHING-LKVM ===");
    push(
        &mut lines,
        "  Info: # lkvm run -k /guest/Image -m 64 -c 1 --name ruscv-guest",
    );
    push(&mut lines, "Linux version 6.12.120 (guest) #1");
    push(&mut lines, "SBI implementation ID=0x3 Version=0x60c78");
    push(&mut lines, "kvm [1]: hypervisor extension not available");
    push(
        &mut lines,
        "riscv-intc: 64 local interrupts mapped using AIA",
    );
    push(
        &mut lines,
        "riscv-imsic: imsics@08000000:  hart-index-bits: 0,  guest-index-bits: 0",
    );
    push(
        &mut lines,
        "riscv-imsic: imsics@08000000: per-CPU IDs 255 at base address 0x0000000008000000",
    );
    push(
        &mut lines,
        "riscv-aplic 8001000.aplic: 4 interrupts forwarded to MSI base 0x0000000008000000",
    );
    push(&mut lines, "=== RUSCV-KVM-GUEST-READY ===");
    push(&mut lines, "=== GUEST-CPUINFO-BEGIN ===");
    push(&mut lines, "processor\t: 0");
    push(&mut lines, "hart\t\t: 0");
    push(&mut lines, &format!("isa\t\t: {GUEST_ISA}"));
    push(&mut lines, "mmu\t\t: sv57");
    push(&mut lines, &format!("hart isa\t: {GUEST_ISA}"));
    push(&mut lines, "=== GUEST-CPUINFO-END ===");
    push(&mut lines, "reboot: Power down");
    push(&mut lines, "  Info: KVM session ended normally.");
    push(&mut lines, "LKVM-EXIT-RC:0");
    push(&mut lines, "=== RUSCV-KVM-HOST-AFTER-GUEST ===");
    push(&mut lines, "reboot: Power down");
    push(&mut lines, "Exit Code:  0");
    push(&mut lines, "Cycles:     123456");
    push(&mut lines, "Status:     SUCCESS");
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn uart_record(seq: u64, byte: u8) -> Value {
    json!({
        "seq": seq,
        "virtual_time": 1000 + seq,
        "mtime": 1000 + seq,
        "hart_id": 0,
        "pc": "0xffffffff801149ba",
        "privilege": "Supervisor",
        "device": "uart16550",
        "paddr": "0x0000000010000000",
        "offset": "0x0",
        "access": "Write",
        "width": 1,
        "value": format!("0x{byte:x}"),
        "old_value": null,
        "status": "Ok",
    })
}

fn guest_file_write(seq: u64, hart: u32, guest_file: u32, value: u32, pc: &str) -> Value {
    let paddr = 0x2800_0000u64 + u64::from(hart) * 0x8000 + u64::from(guest_file) * 0x1000;
    json!({
        "seq": seq,
        "virtual_time": 1000 + seq,
        "mtime": 1000 + seq,
        "hart_id": 0,
        "pc": pc,
        "privilege": "Supervisor",
        "device": "imsic-s",
        "paddr": format!("0x{paddr:016x}"),
        "offset": "0x0",
        "access": "Write",
        "width": 4,
        "value": format!("0x{value:x}"),
        "old_value": null,
        "status": "Ok",
    })
}

fn push_marker(recs: &mut Vec<Value>, seq: &mut u64, marker: &[u8]) {
    for &byte in marker {
        recs.push(uart_record(*seq, byte));
        *seq += 1;
    }
}

const LAUNCH: &[u8] = b"=== LAUNCHING-LKVM ===";
const READY: &[u8] = b"=== RUSCV-KVM-GUEST-READY ===";
const EXIT: &[u8] = b"LKVM-EXIT-RC:";

fn write_trace(dir: &TempDir, recs: &[Value]) -> PathBuf {
    let path = dir.path().join("trace.jsonl");
    let mut out = String::new();
    for (idx, rec) in recs.iter().enumerate() {
        let mut rec = rec.clone();
        rec["seq"] = json!(idx as u64 + 1);
        out.push_str(&rec.to_string());
        out.push('\n');
    }
    fs::write(&path, out).unwrap();
    path
}

fn validate(
    dir: &TempDir,
    guests: &str,
    log: &str,
    trace: Option<&[Value]>,
) -> std::process::Output {
    let log_path = dir.path().join("kvm.log");
    fs::write(&log_path, log).unwrap();
    let mut args = vec![
        "--aia",
        "aplic-imsic",
        "--aia-guests",
        guests,
        "--verify-log",
        log_path.to_str().unwrap(),
    ];
    let trace_path;
    if let Some(recs) = trace {
        trace_path = write_trace(dir, recs);
        args.push("--validate-trace");
        args.push(trace_path.to_str().unwrap());
    }
    run_validator(&args)
}

fn valid_trace_for_guests(guests: u32) -> Vec<Value> {
    // Compute actual marker sequence positions deterministically: launch marker
    // occupies seqs 1.., S-page write one, ready marker follows; then guest file
    // writes for g in 2..=guests (or g=guests when >1), then exit marker.
    let mut recs = Vec::new();
    let mut seq = 1u64;
    push_marker(&mut recs, &mut seq, LAUNCH);
    recs.push(guest_file_write(seq, 0, 0, 1, "0xffffffff800fb35a"));
    seq += 1;
    push_marker(&mut recs, &mut seq, READY);
    let guest_file = guests.max(1);
    recs.push(guest_file_write(
        seq,
        0,
        guest_file,
        7,
        "0xffffffff8001a67c",
    ));
    seq += 1;
    for &byte in EXIT {
        recs.push(uart_record(seq, byte));
        seq += 1;
    }
    recs
}

#[test]
fn validator_accepts_hardware_guest_file_aia_log_and_trace() {
    let dir = TempDir::new().unwrap();
    let log = synthetic_aia_log(2);
    let trace = valid_trace_for_guests(2);
    let out = validate(&dir, "2", &log, Some(&trace));
    assert!(
        out.status.success(),
        "valid AIA log/trace rejected:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("AIA guest-page MSI trace:"), "{stdout}");
    assert!(stdout.contains("successful guest-file writes"), "{stdout}");
}

#[test]
fn validator_rejects_zero_and_mismatched_guest_file_counts() {
    let dir = TempDir::new().unwrap();
    let log_two = synthetic_aia_log(2);
    let trace_two = valid_trace_for_guests(2);

    // KVM software/swfile fallback (GEILEN=0) must fail even with otherwise
    // valid log/trace; the same validator rejects expected --aia-guests 0.
    let log_zero = synthetic_aia_log(0);
    let out = validate(&dir, "0", &log_zero, Some(&valid_trace_for_guests(0)));
    assert!(
        !out.status.success(),
        "software fallback guest-file count 0 was accepted"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("reports 0 hardware guest external interrupts"),
        "{stderr}"
    );

    // Host reports a different hardware count than requested.
    let out = validate(&dir, "1", &log_two, Some(&trace_two));
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("reports 2 hardware guest external interrupts, expected --aia-guests 1"),
        "{stderr}"
    );

    // A hardware count above GEILEN must not be accepted.
    let log_bad = synthetic_aia_log(8);
    let out = validate(&dir, "8", &log_bad, Some(&trace_two));
    assert!(!out.status.success());
}

#[test]
fn validator_rejects_trace_without_successful_implemented_guest_file_msi() {
    let dir = TempDir::new().unwrap();
    let log = synthetic_aia_log(1);

    // Trace with only the S-level supervisor IMSIC page (no guest file page).
    let mut recs = Vec::new();
    let mut seq = 1u64;
    push_marker(&mut recs, &mut seq, LAUNCH);
    recs.push(guest_file_write(seq, 0, 0, 1, "0xffffffff800fb35a"));
    seq += 1;
    push_marker(&mut recs, &mut seq, READY);
    for &byte in EXIT {
        recs.push(uart_record(seq, byte));
        seq += 1;
    }
    let out = validate(&dir, "1", &log, Some(&recs));
    assert!(
        !out.status.success(),
        "S-level page write counted as guest file MSI"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no successful MSI writes to an implemented guest"),
        "{stderr}"
    );

    // Failed status must not count.
    let trace_fault = {
        let mut r = valid_trace_for_guests(1);
        for rec in &mut r {
            if rec["device"] == "imsic-s" && rec["offset"] == "0x0" {
                let p = rec["paddr"].as_str().unwrap();
                if p.ends_with("1000") {
                    rec["status"] = json!("Fault(Unmapped)");
                }
            }
        }
        r
    };
    let out = validate(&dir, "1", &log, Some(&trace_fault));
    assert!(
        !out.status.success(),
        "faulted guest file page write accepted"
    );

    // Write to guest page g > GEILEN must not satisfy the check.
    let trace_unimplemented = valid_trace_for_guests(2);
    let out = validate(&dir, "1", &log, Some(&trace_unimplemented));
    assert!(!out.status.success(), "g=2 write accepted for GEILEN=1");

    // Identity 0 and identity 256 are not implemented MSI identities.
    for bad_value in [0u32, 256] {
        let trace_bad_id = {
            let mut r = valid_trace_for_guests(1);
            for rec in &mut r {
                if rec["device"] == "imsic-s" && rec["paddr"].as_str().unwrap().ends_with("1000") {
                    rec["value"] = json!(format!("0x{bad_value:x}"));
                }
            }
            r
        };
        let out = validate(&dir, "1", &log, Some(&trace_bad_id));
        assert!(!out.status.success(), "bad identity {bad_value} accepted");
    }
}

#[test]
fn validator_rejects_guest_file_writes_outside_guest_run() {
    let dir = TempDir::new().unwrap();
    let log = synthetic_aia_log(1);

    // Pre-launch guest file write.
    let mut recs = vec![guest_file_write(1, 0, 1, 2, "0xffffffff8001a67c")];
    let mut seq = 2u64;
    push_marker(&mut recs, &mut seq, LAUNCH);
    push_marker(&mut recs, &mut seq, READY);
    recs.push(guest_file_write(seq, 0, 1, 2, "0xffffffff8001a67c"));
    seq += 1;
    for &byte in EXIT {
        recs.push(uart_record(seq, byte));
        seq += 1;
    }
    let out = validate(&dir, "1", &log, Some(&recs));
    assert!(!out.status.success(), "pre-launch guest file MSI accepted");

    // Post-exit guest file write.
    let mut recs = Vec::new();
    let mut seq = 1u64;
    push_marker(&mut recs, &mut seq, LAUNCH);
    push_marker(&mut recs, &mut seq, READY);
    recs.push(guest_file_write(seq, 0, 1, 2, "0xffffffff8001a67c"));
    seq += 1;
    for &byte in EXIT {
        recs.push(uart_record(seq, byte));
        seq += 1;
    }
    recs.push(guest_file_write(seq, 0, 1, 2, "0xffffffff8001a67c"));
    let out = validate(&dir, "1", &log, Some(&recs));
    assert!(!out.status.success(), "post-exit guest file MSI accepted");
}

#[test]
fn validator_rejects_missing_kvm_aia_guest_drivers_or_saia_or_plic_fallback() {
    let dir = TempDir::new().unwrap();
    let log = synthetic_aia_log(1);
    let trace = valid_trace_for_guests(1);

    let drop_line = |needle: &str| -> String {
        log.lines()
            .filter(|line| !line.contains(needle))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };

    for (label, needle) in [
        ("missing guest IMSIC node", "imsics@08000000"),
        (
            "missing guest APLIC MSI forwarding",
            "riscv-aplic 8001000.aplic",
        ),
        (
            "missing guest local AIA INTC",
            "riscv-intc: 64 local interrupts mapped using AIA",
        ),
        (
            "missing host S-level IMSIC",
            "riscv-imsic: interrupt-controller@28000000:",
        ),
    ] {
        let mutated = drop_line(needle);
        let out = validate(&dir, "1", &mutated, Some(&trace));
        assert!(!out.status.success(), "{label} was accepted");
    }

    // Guest ISA without Ssaia (as in AIA-off guests) must fail.
    let no_ssaia = log.replace("_ssaia_sscofpmf", "_sscofpmf");
    let out = validate(&dir, "1", &no_ssaia, Some(&trace));
    assert!(!out.status.success(), "guest ISA without ssaia accepted");

    // Adding a PLIC fallback line must fail.
    let plic_log = log.replace(
        "SBI implementation ID=0x1 Version=0x10009",
        "SBI implementation ID=0x1 Version=0x10009\nriscv-plic: plic@c000000: mapped 31 interrupts with 4 handlers for 8 contexts.",
    );
    let out = validate(&dir, "1", &plic_log, Some(&trace));
    assert!(!out.status.success(), "PLIC fallback line accepted");

    // Missing trace in AIA mode must fail.
    let out = validate(&dir, "1", &log, None);
    assert!(!out.status.success(), "AIA log accepted without trace");
}

#[test]
fn validator_marker_lookup_works_when_trace_is_empty() {
    let dir = TempDir::new().unwrap();
    let log = synthetic_aia_log(1);
    // This is a negative control for empty traces; kept independent from
    // optional host tools such as dtc.
    let out = validate(&dir, "1", &log, Some(&[]));
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("trace is empty"), "{stderr}");
}
