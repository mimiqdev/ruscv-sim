//! Integration and CLI tests for RVV 1.0 Milestone V5:
//! Optional CLI (`--rvv`, `--vlen`) and `MachineConfig` (`with_rvv`, `with_rvv_128`)
//! enablement, Native/TLM parity, multi-VLEN (`128`/`256`), ISA profile composition,
//! and cross-compiled full-stack RVV 1.0 ELF64 execution across V1–V4 layers.

#[allow(dead_code)]
mod common;

use ruscv_sim::elf::LoadImage;
use ruscv_sim::executor::load_and_run_image_with_config_and_rx;
use ruscv_sim::ext::ExtensionConfigError;
use ruscv_sim::machine::{IsaProfile, MachineConfig, PlatformKind};
use ruscv_sim::{Transport, ZeroDelayRam};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), id));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Runs an external command. Returns `Ok(true)` on exit 0, `Ok(false)` ONLY when the executable
/// is not found (`ErrorKind::NotFound`), and panics with captured stderr if an installed tool
/// fails.
fn run_tool_or_missing(cmd: &mut Command, label: &str) -> bool {
    match cmd.output() {
        Ok(out) => {
            assert!(
                out.status.success(),
                "{label} failed with {:?}\nstdout: {}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("failed to spawn {label}: {e}"),
    }
}

/// Assembles an RVV 1.0 assembly source into a minimal ELF64 guest with `.tohost` at
/// `0x8000_1000` using `${RISCV_PREFIX}as` + `ld` + `objcopy` or `llvm-mc` + `llvm-objcopy`.
/// Disables compressed instructions (`-march=rv64imafdv` / `-c`) so guests run identically on
/// `rv64ima` and `rv64imafdc`, and links GNU objects at `BASE` (`0x8000_0000`) to resolve
/// PC-relative relocations before extracting `.text`.
/// Returns `None` only outside `CI` when neither assembler toolchain is installed.
fn assemble_rvv_elf(asm_src: &str) -> Option<Vec<u8>> {
    let tmp = TempDirGuard::new("ruscv_sim_rvv_v5");
    let src_path = tmp.path.join("guest.S");
    let obj_path = tmp.path.join("guest.o");
    let linked_path = tmp.path.join("guest.linked.elf");
    let bin_path = tmp.path.join("guest.bin");
    std::fs::write(&src_path, asm_src).unwrap();

    let prefix = std::env::var("RISCV_PREFIX").unwrap_or_else(|_| "riscv64-unknown-elf-".into());
    let gnu_as = format!("{prefix}as");
    let gnu_ld = format!("{prefix}ld");
    let gnu_objcopy = format!("{prefix}objcopy");

    let gnu_ok = run_tool_or_missing(
        Command::new(&gnu_as)
            .args(["-march=rv64imafdv", "-mabi=lp64d", "-mno-relax"])
            .arg(&src_path)
            .arg("-o")
            .arg(&obj_path),
        &gnu_as,
    ) && run_tool_or_missing(
        Command::new(&gnu_ld)
            .args(["-Ttext=0x80000000", "-e", "_start", "--no-relax"])
            .arg(&obj_path)
            .arg("-o")
            .arg(&linked_path),
        &gnu_ld,
    ) && run_tool_or_missing(
        Command::new(&gnu_objcopy)
            .args(["-O", "binary", "-j", ".text"])
            .arg(&linked_path)
            .arg(&bin_path),
        &gnu_objcopy,
    );

    let assembled = gnu_ok
        || (run_tool_or_missing(
            Command::new("llvm-mc")
                .args([
                    "--triple=riscv64",
                    "--mattr=+v,+m,+f,+d,-c",
                    "--filetype=obj",
                ])
                .arg(&src_path)
                .arg("-o")
                .arg(&obj_path),
            "llvm-mc",
        ) && run_tool_or_missing(
            Command::new("llvm-objcopy")
                .args(["-O", "binary", "-j", ".text"])
                .arg(&obj_path)
                .arg(&bin_path),
            "llvm-objcopy",
        ));

    if !assembled {
        if std::env::var_os("CI").is_some() {
            panic!("neither {prefix}as+ld+objcopy nor llvm-mc+llvm-objcopy available in CI");
        }
        return None;
    }

    let text_bytes = std::fs::read(&bin_path).unwrap();
    assert!(
        !text_bytes.is_empty() && text_bytes.len().is_multiple_of(4),
        "assembled RVV guest .text must be non-empty 32-bit instructions"
    );
    let words: Vec<u32> = text_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();

    Some(common::public_elf::elf_with_signature(
        &words,
        0,
        common::public_elf::BASE,
        Some(common::public_elf::TOHOST),
        None,
        0x8000,
    ))
}

/// Full-stack RVV 1.0 assembly guest exercising V1, V2, V3, and V4 together while adapting to
/// `vlenb` (`VLEN = 128` -> `vl = 4` or `VLEN = 256` -> `vl = 8`). Installs `mtvec = fail` so any
/// unexpected trap (such as running without `--rvv` or vector FP on `rv64ima`) immediately writes
/// `3` to `tohost`.
const FULL_STACK_RVV_ASM: &str = r#"
.text
.globl _start
_start:
    la t0, fail
    csrw mtvec, t0

    # Enable mstatus.FS (0x2000) and mstatus.VS (0x0200).
    li t0, 0x2200
    csrs mstatus, t0

    # V1: read vlenb and verify power-of-two >= 16 (VLEN >= 128).
    csrr s0, vlenb
    li t0, 16
    bltu s0, t0, fail
    addi t1, s0, -1
    and t1, s0, t1
    bnez t1, fail

    # V1: vsetivli exercise (vl = 4 at e32, m1).
    vsetivli t0, 4, e32, m1, ta, ma
    li t1, 4
    bne t0, t1, fail

    # V1: vsetvli sets vl = VLMAX = vlenb / 4 (4 for VLEN=128, 8 for VLEN=256).
    vsetvli s1, zero, e32, m1, ta, ma
    slli t0, s1, 2
    bne t0, s0, fail

    # V3: integer ALU (vid.v, vadd.vv, vmul.vx).
    vid.v v1                          # [0, 1, 2, ..., vl-1]
    vadd.vv v2, v1, v1                # [0, 2, 4, ..., 2*(vl-1)]
    li t0, 3
    vmul.vx v3, v1, t0                # [0, 3, 6, ..., 3*(vl-1)]
    vadd.vv v4, v2, v3                # [0, 5, 10, ..., 5*(vl-1)]

    # V2: unit-stride store/load (vse32.v, vle32.v), strided store/load (vsse32.v, vlse32.v),
    # and fault-only-first load (vle32ff.v).
    li t1, 0x80002000
    vse32.v v4, (t1)
    vle32.v v20, (t1)
    vmsne.vv v0, v20, v4
    vcpop.m t5, v0
    bnez t5, fail

    li t2, 0x80002100
    li t3, 8
    vsse32.v v3, (t2), t3
    vlse32.v v5, (t2), t3             # [0, 3, 6, ..., 3*(vl-1)]
    vle32ff.v v6, (t1)                # [0, 5, 10, ..., 5*(vl-1)]
    csrr t4, vl
    bne t4, s1, fail

    # V3: slide, reduction, scalar extract (vslide1up.vx, vredsum.vs, vmv.x.s).
    li t0, 10
    vslide1up.vx v7, v5, t0           # [10, 0, 3, 6, ..., 3*(vl-2)]
    vmv.s.x v8, zero
    vredsum.vs v9, v7, v8
    vmv.x.s a0, v9
    addi t0, s1, -1
    addi t1, s1, -2
    mul t2, t0, t1
    srli t2, t2, 1
    li t3, 3
    mul t2, t2, t3
    addi t2, t2, 10                   # expected = 10 + 3 * (vl-1)*(vl-2)/2
    bne a0, t2, fail

    # V3: mask population count (vcpop.m) on elements > 9 in v6 -> vl - 2 lanes.
    vmsgtu.vi v0, v6, 9
    vcpop.m a1, v0
    addi t0, s1, -2
    bne a1, t0, fail

    # V3: fixed-point saturation (vsaddu.vi + vxsat CSR).
    csrw vxsat, zero
    vmv.v.i v10, -1                   # 0xFFFF_FFFF per 32-bit lane
    vsaddu.vi v11, v10, 5             # saturates to 0xFFFF_FFFF, sets vxsat=1
    csrr t0, vxsat
    li t1, 1
    bne t0, t1, fail
    vmv.x.s t0, v11
    li t1, -1
    bne t0, t1, fail

    # V4: vector floating-point (vfmv.v.f, vfsqrt.v, vfadd.vv, vfmacc.vv,
    # vfredosum.vs, vfcvt.x.f.v, vfmv.f.s, and fflags).
    li t0, 0x40800000                 # 4.0f32
    fmv.w.x ft0, t0
    vfmv.v.f v12, ft0                 # [4.0; vl]
    vfsqrt.v v13, v12                 # [2.0; vl]
    li t0, 0x3F800000                 # 1.0f32
    fmv.w.x ft1, t0
    vfmv.v.f v14, ft1                 # [1.0; vl]
    vfadd.vv v15, v13, v14            # [3.0; vl]
    vfmacc.vv v14, v13, v15           # [2.0 * 3.0 + 1.0 = 7.0; vl]

    csrw fflags, zero
    fmv.w.x ft2, zero
    vfmv.s.f v16, ft2                 # 0.0f32
    vfredosum.vs v17, v14, v16        # 7.0 * vl
    csrr t0, fflags
    bnez t0, fail

    vfcvt.x.f.v v18, v17
    vmv.x.s a2, v18
    li t0, 7
    mul t0, t0, s1                    # expected = 7 * vl (28 for VLEN=128, 56 for VLEN=256)
    bne a2, t0, fail

    vfmv.f.s ft3, v17
    fcvt.w.s a3, ft3
    bne a3, t0, fail

    # Verify sticky NX accrual in fflags via vfdiv.vf (7.0 / 3.0 is inexact).
    li t0, 0x40400000                 # 3.0f32
    fmv.w.x ft4, t0
    vfdiv.vf v19, v14, ft4
    csrr t1, fflags
    andi t1, t1, 1
    beqz t1, fail

    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
2:  j 2b

fail:
    li t2, 0x80001000
    li t3, 3
    sd t3, 0(t2)
3:  j 3b
"#;

/// Explicit VLEN=256 assembly guest asserting `vlenb == 32` and exact lane results across
/// all 8 x 32-bit elements.
const VLEN256_EXPLICIT_ASM: &str = r#"
.text
.globl _start
_start:
    la t0, fail
    csrw mtvec, t0

    li t0, 0x0200                     # enable mstatus.VS
    csrs mstatus, t0

    csrr s0, vlenb
    li t0, 32
    bne s0, t0, fail

    vsetvli s1, zero, e32, m1, ta, ma
    li t0, 8
    bne s1, t0, fail

    vid.v v1                          # [0, 1, 2, 3, 4, 5, 6, 7]
    vadd.vi v2, v1, 10                # [10, 11, 12, 13, 14, 15, 16, 17]
    li t1, 0x80002200
    vse32.v v2, (t1)

    # Verify all 8 x 32-bit lanes in memory and via vector reduction.
    lw t2, 0(t1)
    li t3, 10
    bne t2, t3, fail
    lw t2, 28(t1)
    li t3, 17
    bne t2, t3, fail

    vmv.s.x v3, zero
    vredsum.vs v4, v2, v3
    vmv.x.s a0, v4
    li t0, 108                        # sum(10..=17) = 108
    bne a0, t0, fail

    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
2:  j 2b

fail:
    li t2, 0x80001000
    li t3, 3
    sd t3, 0(t2)
3:  j 3b
"#;

/// Integer + memory RVV 1.0 guest (no floating-point instructions) to verify `--rvv`
/// composes cleanly with non-FP profiles `--isa rv64ima` and `--isa rv64imac`.
const INT_ONLY_RVV_ASM: &str = r#"
.text
.globl _start
_start:
    la t0, fail
    csrw mtvec, t0

    li t0, 0x0200                     # enable mstatus.VS only
    csrs mstatus, t0

    vsetivli t0, 4, e32, m1, ta, ma
    li t1, 4
    bne t0, t1, fail

    vid.v v1                          # [0, 1, 2, 3]
    vadd.vi v2, v1, 5                 # [5, 6, 7, 8]
    li t2, 0x80002000
    vse32.v v2, (t2)
    vle32.v v3, (t2)
    vmv.s.x v4, zero
    vredsum.vs v5, v3, v4
    vmv.x.s a0, v5
    li t3, 26                         # 5+6+7+8 = 26
    bne a0, t3, fail

    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
2:  j 2b

fail:
    li t2, 0x80001000
    li t3, 3
    sd t3, 0(t2)
3:  j 3b
"#;

#[test]
fn machine_config_with_rvv_builder_validates_vlen_and_appends_extension() {
    let cfg128 = MachineConfig::new(PlatformKind::Native).with_rvv_128();
    assert_eq!(cfg128.extensions.len(), 1);
    assert_eq!(cfg128.extensions[0].descriptor().id.name, "rvv");

    let cfg256 = MachineConfig::new(PlatformKind::Native)
        .with_rvv(256)
        .expect("VLEN=256 is valid");
    assert_eq!(cfg256.extensions.len(), 1);
    assert_eq!(cfg256.extensions[0].descriptor().id.name, "rvv");

    for invalid in [0u32, 64, 192, 131_072] {
        let err = match MachineConfig::new(PlatformKind::Native).with_rvv(invalid) {
            Ok(_) => panic!("VLEN={invalid} must fail validation"),
            Err(err) => err,
        };
        assert!(
            matches!(err, ExtensionConfigError::InvalidVlen { vlen, .. } if vlen == invalid),
            "expected InvalidVlen for {invalid}, got {err:?}"
        );
    }
}

#[test]
fn full_stack_rvv_elf_native_and_tlm_route_parity_and_vlen256() {
    let Some(full_elf) = assemble_rvv_elf(FULL_STACK_RVV_ASM) else {
        return;
    };
    let full_image = Arc::new(LoadImage::parse(&full_elf).unwrap());

    // 1. UnboundedNative route with VLEN=128 via MachineConfig::with_rvv_128()
    let mut unbounded_cfg = MachineConfig::new(PlatformKind::Native).with_rvv_128();
    unbounded_cfg.allow_unbounded_native_extensions = true;
    let unbounded_res = load_and_run_image_with_config_and_rx(
        full_image.clone(),
        unbounded_cfg,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !unbounded_res.timed_out && unbounded_res.error.is_none() && unbounded_res.exit_code == 0,
        "UnboundedNative RVV VLEN=128 run failed: {unbounded_res:?}"
    );

    // 2. Bounded Native route with VLEN=128 (default CompositionRoute::Bounded)
    let native_bounded_cfg = MachineConfig::new(PlatformKind::Native).with_rvv_128();
    let native_bounded_res = load_and_run_image_with_config_and_rx(
        full_image.clone(),
        native_bounded_cfg,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !native_bounded_res.timed_out
            && native_bounded_res.error.is_none()
            && native_bounded_res.exit_code == 0,
        "Bounded Native RVV VLEN=128 run failed: {native_bounded_res:?}"
    );

    // 3. Bounded TLM route with VLEN=128: exact cycle/PC parity with Bounded Native,
    //    and architectural parity (exit_code + final_pc) with UnboundedNative (which completes
    //    multi-element vector memory ops in fewer turns without `InstructionInProgress` slicing).
    let mut tlm_cfg = MachineConfig::new(PlatformKind::Native).with_rvv_128();
    tlm_cfg.transport = Transport::tlm(Arc::new(ZeroDelayRam::new()));
    let tlm_res = load_and_run_image_with_config_and_rx(
        full_image.clone(),
        tlm_cfg,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !tlm_res.timed_out && tlm_res.error.is_none() && tlm_res.exit_code == 0,
        "TLM RVV VLEN=128 run failed: {tlm_res:?}"
    );
    assert_eq!(
        tlm_res.cycles, native_bounded_res.cycles,
        "Bounded Native and Bounded TLM RVV runs must retire in identical turn counts"
    );
    assert!(
        unbounded_res.cycles < tlm_res.cycles,
        "UnboundedNative ({}) must execute multi-element vector mem ops in fewer turns than Bounded TLM ({})",
        unbounded_res.cycles,
        tlm_res.cycles
    );
    assert_eq!(
        tlm_res.final_pc, unbounded_res.final_pc,
        "UnboundedNative and Bounded TLM RVV runs must finish at identical PC"
    );
    assert_eq!(
        tlm_res.final_pc, native_bounded_res.final_pc,
        "Bounded Native and Bounded TLM RVV runs must finish at identical PC"
    );

    // 3. Rva23Scalar + RVV composition on UnboundedNative route
    let mut rva23_native = MachineConfig::new(PlatformKind::Native).with_rvv_128();
    rva23_native.isa = IsaProfile::Rva23Scalar;
    rva23_native.allow_unbounded_native_extensions = true;
    let rva23_res = load_and_run_image_with_config_and_rx(
        full_image.clone(),
        rva23_native,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert_eq!(rva23_res.exit_code, 0);
    assert!(!rva23_res.timed_out && rva23_res.error.is_none());

    // 4. Full-stack guest also adapts dynamically to VLEN=256 via vlenb
    let cfg_full_256 = MachineConfig::new(PlatformKind::Native)
        .with_rvv(256)
        .unwrap();
    let res_full_256 = load_and_run_image_with_config_and_rx(
        full_image,
        cfg_full_256,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !res_full_256.timed_out && res_full_256.error.is_none() && res_full_256.exit_code == 0,
        "Full-stack RVV VLEN=256 run failed: {res_full_256:?}"
    );

    // 5. Explicit vlenb == 32 & 8 x 32-bit lane check with MachineConfig::with_rvv(256)
    let v256_elf = assemble_rvv_elf(VLEN256_EXPLICIT_ASM).unwrap();
    let v256_image = Arc::new(LoadImage::parse(&v256_elf).unwrap());
    let cfg_256 = MachineConfig::new(PlatformKind::Native)
        .with_rvv(256)
        .unwrap();
    let res_256 = load_and_run_image_with_config_and_rx(
        v256_image,
        cfg_256,
        Some(5_000),
        None,
        None,
        false,
        None,
        None,
    )
    .unwrap();
    assert!(
        !res_256.timed_out && res_256.error.is_none() && res_256.exit_code == 0,
        "Explicit VLEN=256 guest failed: {res_256:?}"
    );
}

#[test]
fn cli_rvv_and_vlen_end_to_end_and_negative_validation() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let Some(full_elf) = assemble_rvv_elf(FULL_STACK_RVV_ASM) else {
        return;
    };
    let v256_elf = assemble_rvv_elf(VLEN256_EXPLICIT_ASM).unwrap();
    let int_elf = assemble_rvv_elf(INT_ONLY_RVV_ASM).unwrap();

    let tmp = TempDirGuard::new("ruscv_sim_rvv_v5_cli");
    let full_path = tmp.path.join("rvv_full.elf");
    let v256_path = tmp.path.join("rvv_256.elf");
    let int_path = tmp.path.join("rvv_int.elf");
    let log_path = tmp.path.join("commits.log");
    std::fs::write(&full_path, &full_elf).unwrap();
    std::fs::write(&v256_path, &v256_elf).unwrap();
    std::fs::write(&int_path, &int_elf).unwrap();

    // 1. `ruscv-sim run <rvv.elf> --rvv` -> exits 0
    let out = Command::new(bin)
        .arg("run")
        .arg(&full_path)
        .arg("--rvv")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected `--rvv` to exit 0, got {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. `ruscv-sim run <rvv.elf> --rvv --transport tlm` and with `--dmi --quantum 64` -> exits 0
    for extra in [
        &["--rvv", "--transport", "tlm"][..],
        &["--rvv", "--transport", "tlm", "--dmi", "--quantum", "64"][..],
        &["--rvv", "--rbb-port", "0"][..],
    ] {
        let out = Command::new(bin)
            .arg("run")
            .arg(&full_path)
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "expected `{extra:?}` to exit 0, got {:?}\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 3. `ruscv-sim run <rvv.elf> --rvv --isa rva23-scalar --log-commits <file> --tohost 0x80001000`
    let out = Command::new(bin)
        .arg("run")
        .arg(&full_path)
        .args(["--rvv", "--isa", "rva23-scalar", "--tohost", "0x80001000"])
        .arg("--log-commits")
        .arg(&log_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected `--rvv --isa rva23-scalar --log-commits` to exit 0, got {:?}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let commit_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(!commit_log.is_empty(), "commit log must be non-empty");

    // 4. `ruscv-sim run <rvv256.elf> --rvv --vlen 256` -> exits 0
    let out = Command::new(bin)
        .arg("run")
        .arg(&v256_path)
        .args(["--rvv", "--vlen", "256"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected `--rvv --vlen 256` to exit 0, got {:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 5. Integer/memory RVV works on non-FP profiles `rv64ima` and `rv64imac`, while vector FP
    //    traps on `rv64ima` because `has_fp()` is false.
    for isa in ["rv64ima", "rv64imac"] {
        let out = Command::new(bin)
            .arg("run")
            .arg(&int_path)
            .args(["--rvv", "--isa", isa])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "expected integer RVV guest with `--rvv --isa {isa}` to exit 0, got {:?}\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // 5b. Dedicated vector-FP-on-rv64ima negative guest: enables BOTH mstatus.FS and mstatus.VS
    // (`0x2600`), executes `vsetivli`, then executes `vfadd.vv` (no prior scalar FP op!).
    // - Under `--rvv --isa rv64ima`: `vfadd.vv` traps with `mcause == 2` and `mepc == fault_site` -> 0x56.
    // - Positive control under `--rvv --isa rv64imafdc`: same ELF retires `vfadd.vv` -> exit 0!
    const IMA_VEC_FP_TRAP_ASM: &str = r#"
.section .text
.globl _start
_start:
    la t0, trap_handler
    csrw mtvec, t0

    # Enable BOTH mstatus.FS = Initial (0x2000) and mstatus.VS = Initial (0x0600)
    csrr t0, mstatus
    li t1, 0x2600
    or t0, t0, t1
    csrw mstatus, t0

    # Legal RVV config instruction under `--rvv --isa rv64ima` and `rv64imafdc`
    vsetivli t0, 4, e32, m1, ta, ma

fault_site:
    vfadd.vv v3, v1, v2

    # Reached when FP is enabled (`--rvv --isa rv64imafdc`) -> exit code 0
    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
1:  j 1b

trap_handler:
    csrr t0, mcause
    li t1, 2
    bne t0, t1, bad_trap
    csrr t0, mepc
    la t1, fault_site
    bne t0, t1, bad_trap
    li t2, 0x80001000
    li t3, 0xAD          # (0x56 << 1) | 1 -> exit code 0x56 (86)
    sd t3, 0(t2)
2:  j 2b

bad_trap:
    li t2, 0x80001000
    li t3, 0xEF          # (0x77 << 1) | 1 -> exit code 0x77
    sd t3, 0(t2)
3:  j 3b
"#;
    let ima_fp_elf = assemble_rvv_elf(IMA_VEC_FP_TRAP_ASM).unwrap();
    let ima_fp_path = tmp.path.join("ima_vec_fp_trap.elf");
    std::fs::write(&ima_fp_path, &ima_fp_elf).unwrap();
    let out_ima_fp = Command::new(bin)
        .arg("run")
        .arg(&ima_fp_path)
        .args(["--rvv", "--isa", "rv64ima", "--max-cycles", "200"])
        .output()
        .unwrap();
    assert_eq!(
        out_ima_fp.status.code(),
        Some(0x56),
        "expected `vfadd.vv` under `--rvv --isa rv64ima` to trap with mcause=2 at fault_site (code 0x56), got {:?}\nstdout: {}\nstderr: {}",
        out_ima_fp.status,
        String::from_utf8_lossy(&out_ima_fp.stdout),
        String::from_utf8_lossy(&out_ima_fp.stderr),
    );
    let out_imafdc_fp = Command::new(bin)
        .arg("run")
        .arg(&ima_fp_path)
        .args(["--rvv", "--isa", "rv64imafdc", "--max-cycles", "200"])
        .output()
        .unwrap();
    assert_eq!(
        out_imafdc_fp.status.code(),
        Some(0),
        "positive control: same ELF under `--rvv --isa rv64imafdc` must retire `vfadd.vv` and exit 0, got {:?}\nstdout: {}\nstderr: {}",
        out_imafdc_fp.status,
        String::from_utf8_lossy(&out_imafdc_fp.stdout),
        String::from_utf8_lossy(&out_imafdc_fp.stderr),
    );

    // 6. Dedicated no-RVV negative guest: enables mstatus.VS = Initial (`0x600`), then executes
    // `vsetivli`.
    // - WITHOUT `--rvv`: `vsetivli` traps with `mcause == 2` and `mepc == fault_site` -> 0x55.
    // - Positive control WITH `--rvv`: same ELF retires `vsetivli` -> exit 0!
    const NO_RVV_TRAP_ASM: &str = r#"
.section .text
.globl _start
_start:
    la t0, trap_handler
    csrw mtvec, t0

    # Enable mstatus.VS = Initial (0x600) so only RVV presence distinguishes trap vs retire
    csrr t0, mstatus
    li t1, 0x600
    or t0, t0, t1
    csrw mstatus, t0

fault_site:
    vsetivli t0, 4, e32, m1, ta, ma

    # Reached when `--rvv` is enabled -> exit code 0
    li t2, 0x80001000
    li t3, 1
    sd t3, 0(t2)
1:  j 1b

trap_handler:
    csrr t0, mcause
    li t1, 2
    bne t0, t1, bad_trap
    csrr t0, mepc
    la t1, fault_site
    bne t0, t1, bad_trap
    li t2, 0x80001000
    li t3, 0xAB          # (0x55 << 1) | 1 -> exit code 0x55 (85)
    sd t3, 0(t2)
2:  j 2b

bad_trap:
    li t2, 0x80001000
    li t3, 0xEF
    sd t3, 0(t2)
3:  j 3b
"#;
    let no_rvv_elf = assemble_rvv_elf(NO_RVV_TRAP_ASM).unwrap();
    let no_rvv_path = tmp.path.join("no_rvv_trap.elf");
    std::fs::write(&no_rvv_path, &no_rvv_elf).unwrap();
    let out_no_rvv = Command::new(bin)
        .arg("run")
        .arg(&no_rvv_path)
        .args(["--max-cycles", "200"])
        .output()
        .unwrap();
    assert_eq!(
        out_no_rvv.status.code(),
        Some(0x55),
        "expected `vsetivli` WITHOUT `--rvv` to trap with mcause=2 at fault_site (code 0x55), got {:?}\nstdout: {}\nstderr: {}",
        out_no_rvv.status,
        String::from_utf8_lossy(&out_no_rvv.stdout),
        String::from_utf8_lossy(&out_no_rvv.stderr),
    );
    let out_with_rvv = Command::new(bin)
        .arg("run")
        .arg(&no_rvv_path)
        .args(["--rvv", "--max-cycles", "200"])
        .output()
        .unwrap();
    assert_eq!(
        out_with_rvv.status.code(),
        Some(0),
        "positive control: same ELF WITH `--rvv` must retire `vsetivli` and exit 0, got {:?}\nstdout: {}\nstderr: {}",
        out_with_rvv.status,
        String::from_utf8_lossy(&out_with_rvv.stdout),
        String::from_utf8_lossy(&out_with_rvv.stderr),
    );
}

#[test]
fn cli_rvv_and_vlen_negative_validation_needs_no_assembler() {
    let bin = env!("CARGO_BIN_EXE_ruscv-sim");
    let dummy_elf = "nonexistent_guest.elf";

    // `--vlen 128` without `--rvv` -> exit code 2
    let out_vlen_no_rvv = Command::new(bin)
        .arg("run")
        .arg(dummy_elf)
        .args(["--vlen", "128"])
        .output()
        .unwrap();
    assert_eq!(
        out_vlen_no_rvv.status.code(),
        Some(2),
        "expected exit code 2 for `--vlen 128` without `--rvv`, got {:?}",
        out_vlen_no_rvv.status
    );
    let stderr_no_rvv = String::from_utf8_lossy(&out_vlen_no_rvv.stderr);
    assert!(
        stderr_no_rvv.contains("--vlen requires --rvv"),
        "expected `--vlen requires --rvv`, got: {stderr_no_rvv}"
    );

    // Invalid VLENs (64, 192, 131072) -> exit code 2
    for bad_vlen in ["64", "192", "131072"] {
        let out_bad = Command::new(bin)
            .arg("run")
            .arg(dummy_elf)
            .args(["--rvv", "--vlen", bad_vlen])
            .output()
            .unwrap();
        assert_eq!(
            out_bad.status.code(),
            Some(2),
            "expected exit code 2 for `--rvv --vlen {bad_vlen}`, got {:?}",
            out_bad.status
        );
        let stderr_bad = String::from_utf8_lossy(&out_bad.stderr);
        assert!(
            stderr_bad.contains("invalid RVV VLEN") && stderr_bad.contains("128..=65536"),
            "expected descriptive VLEN error for {bad_vlen}, got: {stderr_bad}"
        );
    }
}
