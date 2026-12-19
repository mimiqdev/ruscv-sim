//! Milestone 8-B integration tests for `ruscv-ref-soc` Device Tree and BootFlash packer.

use ruscv_sim::platform::{BootFlashHeader, REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET};
use std::process::Command;
use tempfile::TempDir;

#[test]
fn ref_soc_4cpu_dts_compiles_without_warnings() {
    if Command::new("dtc").arg("--version").output().is_err() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let dts = "docs/platforms/ruscv-ref-soc-4cpu.dts";
    let out = tmp.path().join("ruscv-ref-soc-4cpu.dtb");
    let output = Command::new("dtc")
        .args(["-I", "dts", "-O", "dtb", "-o"])
        .arg(&out)
        .arg(dts)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "dtc failed for {dts}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "dtc emitted warnings for {dts}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn pack_bootflash_produces_valid_boot_flash_header() {
    let tmp = TempDir::new().unwrap();
    let opensbi = tmp.path().join("fw_dynamic.bin");
    let dtb = tmp.path().join("soc.dtb");
    let kernel = tmp.path().join("Image");
    let initrd = tmp.path().join("initrd.cpio.gz");
    let out = tmp.path().join("bootflash.bin");

    std::fs::write(&opensbi, vec![0x11u8; 100]).unwrap();
    std::fs::write(&dtb, vec![0x22u8; 70]).unwrap();
    std::fs::write(&kernel, vec![0x33u8; 130]).unwrap();
    std::fs::write(&initrd, vec![0x44u8; 15]).unwrap();

    let status = Command::new("python3")
        .arg("scripts/ref_soc/pack_bootflash.py")
        .arg("--opensbi")
        .arg(&opensbi)
        .arg("--dtb")
        .arg(&dtb)
        .arg("--kernel")
        .arg(&kernel)
        .arg("--initrd")
        .arg(&initrd)
        .arg("--output")
        .arg(&out)
        .status()
        .unwrap();
    assert!(status.success(), "pack_bootflash.py failed");

    let packed = std::fs::read(&out).unwrap();
    let hdr = BootFlashHeader::from_bytes(&packed).unwrap();
    assert_eq!(hdr.opensbi_size, 100);
    assert_eq!(hdr.dtb_size, 70);
    assert_eq!(hdr.kernel_size, 130);
    assert_eq!(hdr.initrd_size, 15);
    assert_eq!(hdr.kernel_load_offset, REF_SOC_DEFAULT_KERNEL_LOAD_OFFSET);
    assert_eq!(hdr.opensbi_offset % 64, 0);
    assert_eq!(hdr.dtb_offset % 64, 0);
    assert_eq!(hdr.kernel_offset % 64, 0);
    assert_eq!(hdr.initrd_offset % 64, 0);
    assert_eq!(
        &packed[hdr.opensbi_offset as usize..(hdr.opensbi_offset + hdr.opensbi_size) as usize],
        &vec![0x11u8; 100][..]
    );
    assert_eq!(
        &packed[hdr.initrd_offset as usize..(hdr.initrd_offset + hdr.initrd_size) as usize],
        &vec![0x44u8; 15][..]
    );
}

#[test]
fn pack_bootflash_rejects_invalid_dram_layouts_and_empty_required_payloads() {
    let tmp = TempDir::new().unwrap();
    let opensbi = tmp.path().join("fw_dynamic.bin");
    let dtb = tmp.path().join("soc.dtb");
    let kernel = tmp.path().join("Image");
    let initrd = tmp.path().join("initrd.cpio.gz");
    let empty = tmp.path().join("empty.bin");
    let out = tmp.path().join("bootflash.bin");

    std::fs::write(&opensbi, vec![0x11u8; 256]).unwrap();
    std::fs::write(&dtb, vec![0x22u8; 128]).unwrap();
    std::fs::write(&kernel, vec![0x33u8; 4096]).unwrap();
    std::fs::write(&initrd, vec![0x44u8; 512]).unwrap();
    std::fs::write(&empty, []).unwrap();

    for bad_offset in [
        "0x0",        // overlaps OpenSBI
        "0x1",        // unaligned & overlaps OpenSBI
        "0x05000000", // overlaps initrd
        "0x07100000", // overlaps fw_dynamic_info / handoff
        "0x08000000", // out of 128 MiB DRAM
    ] {
        let output = Command::new("python3")
            .arg("scripts/ref_soc/pack_bootflash.py")
            .args(["--opensbi"])
            .arg(&opensbi)
            .args(["--dtb"])
            .arg(&dtb)
            .args(["--kernel"])
            .arg(&kernel)
            .args(["--initrd"])
            .arg(&initrd)
            .args(["--kernel-load-offset", bad_offset])
            .args(["--output"])
            .arg(&out)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "pack_bootflash.py must reject invalid --kernel-load-offset {bad_offset}"
        );
    }

    // Empty required kernel payload must be rejected.
    let output = Command::new("python3")
        .arg("scripts/ref_soc/pack_bootflash.py")
        .args(["--opensbi"])
        .arg(&opensbi)
        .args(["--dtb"])
        .arg(&dtb)
        .args(["--kernel"])
        .arg(&empty)
        .args(["--output"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "pack_bootflash.py must reject empty required kernel payload"
    );
}

#[test]
fn trace_mmio_filter_cli_filters_to_crg_syscon_and_validates_args() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let tmp = TempDir::new().unwrap();
    let rom = tmp.path().join("rom.bin");
    // Read crg-syscon.CLK_PLL_STATUS (0x0010_0008), then power off via 0x0010_0000 = 0x5555.
    // Instructions (LE):
    //   0x001002b7: lui  t0, 0x00100
    //   0x0082a303: lw   t1, 8(t0)
    //   0x000053b7: lui  t2, 0x5
    //   0x55538393: addi t2, t2, 0x555
    //   0x0072a023: sw   t2, 0(t0)
    //   0x0000006f: j    0
    let mut code = Vec::new();
    code.extend_from_slice(&0x0010_02b7u32.to_le_bytes());
    code.extend_from_slice(&0x0082_a303u32.to_le_bytes());
    code.extend_from_slice(&0x0000_53b7u32.to_le_bytes());
    code.extend_from_slice(&0x5553_8393u32.to_le_bytes());
    code.extend_from_slice(&0x0072_a023u32.to_le_bytes());
    code.extend_from_slice(&0x0000_006fu32.to_le_bytes());
    std::fs::write(&rom, &code).unwrap();

    // --trace-mmio-filter without --trace-mmio must fail closed.
    let without_trace = Command::new(bin)
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom.to_str().unwrap(),
            "--trace-mmio-filter",
            "crg-syscon",
            "--max-cycles",
            "10",
        ])
        .output()
        .unwrap();
    assert!(
        !without_trace.status.success(),
        "--trace-mmio-filter without --trace-mmio must fail"
    );

    // Invalid filter spec must fail closed.
    let trace_path = tmp.path().join("filtered.jsonl");
    let bad_filter = Command::new(bin)
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom.to_str().unwrap(),
            "--trace-mmio",
            trace_path.to_str().unwrap(),
            "--trace-mmio-filter",
            "0x200..0x100",
            "--max-cycles",
            "10",
        ])
        .output()
        .unwrap();
    assert!(
        !bad_filter.status.success(),
        "invalid --trace-mmio-filter range must fail"
    );

    // Valid device filter records only crg-syscon accesses (no boot-rom Fetch records).
    let ok = Command::new(bin)
        .args([
            "run",
            "--board",
            "ruscv-ref-soc",
            "--bootrom",
            rom.to_str().unwrap(),
            "--trace-mmio",
            trace_path.to_str().unwrap(),
            "--trace-mmio-filter",
            "crg-syscon",
            "--max-cycles",
            "20",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "filtered trace run failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let content = std::fs::read_to_string(&trace_path).unwrap();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        !lines.is_empty(),
        "expected at least one crg-syscon trace record"
    );
    for line in lines {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["device"], "crg-syscon", "unexpected device record: {v}");
    }
}
