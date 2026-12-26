use ruscv_sim::load_and_run;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn compile_add_elf(out_dir: &std::path::Path) -> std::io::Result<PathBuf> {
    let asm_path = PathBuf::from("tests/bare-metal-riscv-test/rv64i/add.S");
    let obj_path = out_dir.join("add.o");
    let elf_path = out_dir.join("add.elf");

    let riscv_prefix =
        std::env::var("RISCV_PREFIX").unwrap_or_else(|_| "riscv64-unknown-elf-".to_string());
    let assembler = format!("{riscv_prefix}as");
    let linker = format!("{riscv_prefix}ld");
    for tool in [&assembler, &linker] {
        if Command::new(tool).arg("--version").output().is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("missing toolchain binary {tool}"),
            ));
        }
    }

    let as_status = Command::new(&assembler)
        .args(["-march=rv64ima_zicsr", "-mabi=lp64"])
        .arg(&asm_path)
        .arg("-o")
        .arg(&obj_path)
        .status()?;
    if !as_status.success() {
        return Err(std::io::Error::other("Failed to assemble add.S"));
    }

    let ld_status = Command::new(&linker)
        .args(["-Ttests/bare-metal-riscv-test/linker.ld"])
        .arg(&obj_path)
        .arg("-o")
        .arg(&elf_path)
        .status()?;
    if !ld_status.success() {
        return Err(std::io::Error::other("Failed to link add.elf"));
    }

    Ok(elf_path)
}

#[test]
fn test_add_program() {
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
    let unique = format!(
        "ruscv-test-add-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let temp_dir = target_dir.join(unique);
    std::fs::create_dir_all(&temp_dir).unwrap();
    let _guard = TempDirGuard(temp_dir.clone());

    let elf_path = match compile_add_elf(&temp_dir) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping test_add_program: {e}");
            return;
        }
        Err(e) => panic!("Failed to compile add.elf: {e}"),
    };

    let elf_data = std::fs::read(&elf_path).unwrap();
    let result = load_and_run(&elf_data, Some(1000), None, None, false)
        .unwrap_or_else(|e| panic!("ELF execution failed: {e}"));

    assert!(
        !result.timed_out && result.error.is_none(),
        "add.elf did not retire cleanly: {result:?}"
    );
    assert_eq!(result.exit_code, 0);
}
