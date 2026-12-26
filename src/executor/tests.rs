use super::*;
use crate::core::commits::CommitLogger;
use crate::elf::SignatureInfo;
use crate::image::AddressForm;
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
use crate::peripherals::Uart16550;
use std::sync::{Arc, Mutex};

struct FailingLog {
    completed_lines: usize,
    fail_after: usize,
}
impl std::io::Write for FailingLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.contains(&b'\n') {
            if self.completed_lines == self.fail_after {
                return Err(std::io::Error::other("injected sink failure"));
            }
            self.completed_lines += 1;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// D9 and D12. A completed single-step on the native run still reaches the
/// Stage 5 tohost check, so the guest exit is 0.
#[test]
fn stepped_guest_exit_on_the_native_run_exits_zero() {
    let fixture = observation_fixture::elf_with_code(
        &[
            observation_fixture::auipc(5, 1),
            observation_fixture::addi(6, 0, 1),
            observation_fixture::slli(6, 6, 63),
            observation_fixture::sd(6, 5, 0),
        ],
        0,
        true,
        false,
        0x4000,
    );
    let result = run_native_inner(
        &fixture,
        Some(4),
        None,
        None,
        false,
        None,
        NativeHooks {
            prepare: Some(Box::new(|machine| {
                for _ in 0..3 {
                    machine.step(false).expect("setup");
                }
                machine.write_dcsr(machine.dcsr() | (1 << 2));
            })),
            ..NativeHooks::default()
        },
    )
    .expect("native run");
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert!(result.error.is_none(), "{result:?}");
    assert!(!result.timed_out);
}

#[test]
fn t1_reporting_failure_preserves_retired_exit_and_final_slot_causal_facts() {
    let fixture = observation_fixture::elf_with_code(
        &[
            observation_fixture::auipc(1, 1),
            observation_fixture::addi(2, 0, 7),
            observation_fixture::sd(2, 1, 0),
        ],
        0,
        true,
        false,
        0x4000,
    );
    let sink = CommitLogger::for_test(Box::new(FailingLog {
        completed_lines: 0,
        fail_after: 2,
    }));
    let result = run_native(&fixture, Some(3), None, None, false, Some(sink)).unwrap();
    assert_eq!(result.cycles, 3);
    assert_eq!(result.final_pc, observation_fixture::BASE + 12);
    assert_eq!(result.exit_code, 3);
    assert!(!result.timed_out);
    let error = result.error.unwrap();
    assert!(error.contains("Commit log reporting failure"));
    assert!(error.contains("guest exit code 3 retained"));
}

#[test]
fn t1_reporting_failure_preserves_zero_guest_exit_after_completed_nop() {
    let mut fixture =
        observation_fixture::elf_with_code(&[observation_fixture::nop()], 0, true, false, 0x4000);
    let offset =
        observation_fixture::LOAD_OFFSET + observation_fixture::TOHOST_SEGMENT_OFFSET as usize;
    fixture[offset..offset + 8].copy_from_slice(&1u64.to_le_bytes());
    let sink = CommitLogger::for_test(Box::new(FailingLog {
        completed_lines: 0,
        fail_after: 0,
    }));
    let result = run_native(&fixture, Some(1), None, None, false, Some(sink)).unwrap();
    assert_eq!(
        result.exit_code, 0,
        "reporting error must not overwrite guest success"
    );
    assert_eq!(result.cycles, 1);
    assert_eq!(result.final_pc, observation_fixture::BASE + 4);
    assert!(!result.timed_out);
    let error = result.error.unwrap();
    assert!(error.contains("Commit log reporting failure"));
    assert!(error.contains("guest exit code 0 retained"));
}

#[test]
fn t1_reporting_failure_is_not_a_failed_hart_turn_or_timeout() {
    let fixture =
        observation_fixture::elf_with_code(&[observation_fixture::nop()], 0, false, false, 0x4000);
    let sink = CommitLogger::for_test(Box::new(FailingLog {
        completed_lines: 0,
        fail_after: 0,
    }));
    let result = run_native(&fixture, Some(1), None, None, false, Some(sink)).unwrap();
    assert_eq!(result.cycles, 1);
    assert_eq!(result.final_pc, observation_fixture::BASE + 4);
    assert!(!result.timed_out);
    let error = result.error.unwrap();
    assert!(error.contains("Commit log reporting failure"));
    assert!(error.contains("execution budget exhausted"));
}

#[test]
fn test_htif_exit_code_extraction() {
    // HTIF standard format: exit code 0
    let val =
        (HTIF_DEVICE_SYSCALL << HTIF_DEVICE_SHIFT) | (HTIF_CMD_SYSCALL << HTIF_CMD_SHIFT) | 1u64;
    assert_eq!(try_extract_exit_code(val), Some(0));

    // HTIF standard format: exit code 1
    let val =
        (HTIF_DEVICE_SYSCALL << HTIF_DEVICE_SHIFT) | (HTIF_CMD_SYSCALL << HTIF_CMD_SHIFT) | 3u64;
    assert_eq!(try_extract_exit_code(val), Some(1));

    // Alternative format
    let val = (1u64 << 63) | 42;
    assert_eq!(try_extract_exit_code(val), Some(42));
}

#[test]
fn test_simulator_creation() {
    let sim = RiscVSimulator::new(0x10000);
    assert_eq!(sim.state().pc, 0);
}

#[test]
fn test_load_and_run_simple() {
    // Create a minimal ELF-like program that exits immediately
    // For now, just verify the function signature works
    let result = load_and_run(&[], Some(100), None, None, false);
    // Should fail due to invalid ELF
    assert!(result.is_err());
}

#[test]
fn test_system_bus_routing() {
    let ram_size = 0x1000;
    let ram_base = 0x80000000;
    let uart_base = 0x10000000;

    let ram = Arc::new(Mutex::new(SimpleMemory::new(ram_size)));
    let uart = Arc::new(Mutex::new(Uart16550::new(uart_base)));

    let mut bus = SystemBus::new(ram.clone(), uart.clone(), ram_base, ram_size);

    // Test RAM access
    let ram_addr = ram_base + 0x100;
    bus.write_word(ram_addr, 0x12345678).unwrap();
    assert_eq!(bus.read_word(ram_addr).unwrap(), 0x12345678);
    assert_eq!(ram.lock().unwrap().read_word(0x100).unwrap(), 0x12345678);

    // Test UART access
    // Uart IER register is at base + 1
    let uart_addr = uart_base + 1;
    bus.write_byte(uart_addr, 0x01).unwrap();
    assert_eq!(bus.read_byte(uart_addr).unwrap(), 0x01);
    assert_eq!(uart.lock().unwrap().read_reg(1), 0x01);

    // Test unmapped access
    let unmapped_addr = 0x20000000;
    assert!(bus.read_word(unmapped_addr).is_err());
}

#[test]
fn test_simulator_load_elf_reinit() {
    let mut sim = RiscVSimulator::new(0x1000);

    let dummy_elf = vec![0; 100]; // Invalid ELF

    // First load attempt
    let _ = sim.load_elf(&dummy_elf);

    // Second load attempt - this should not panic or deadlock
    let _ = sim.load_elf(&dummy_elf);

    // Verify we can still access the simulator
    assert_eq!(sim.state().pc, 0);
}

const PLACEMENT_BASE: u64 = 0x8000_0000;

fn signature(vaddr: u64, size: u64) -> SignatureInfo {
    SignatureInfo {
        vaddr,
        size,
        file_offset: 0,
    }
}

#[test]
fn test_placement_resolves_both_address_forms() {
    let placement = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1_0000,
        Some(PLACEMENT_BASE + 0x1000),
        Some(signature(PLACEMENT_BASE + 0x2000, 8)),
    );

    // The bus configuration maps RAM at the image base, so the guest
    // address is the address it polls and reads.
    assert_eq!(
        placement.tohost(AddressForm::Bus).unwrap(),
        Some(PLACEMENT_BASE + 0x1000)
    );
    assert_eq!(
        placement
            .signature_address(placement.signature_info().unwrap(), AddressForm::Bus)
            .unwrap(),
        PLACEMENT_BASE + 0x2000
    );

    // The flat configuration addresses the same metadata as offsets.
    assert_eq!(
        placement.tohost(placement.address_form()).unwrap(),
        Some(0x1000)
    );
    assert_eq!(
        placement
            .signature_address(
                placement.signature_info().unwrap(),
                placement.address_form()
            )
            .unwrap(),
        0x2000
    );
    assert_eq!(
        placement.signature_info().map(|info| info.vaddr),
        Some(PLACEMENT_BASE + 0x2000),
        "the reported signature address stays the guest metadata address"
    );
}

#[test]
fn test_placement_base_zero_uses_raw_offsets() {
    let placement = ImagePlacement::new(0, 0x1_0000, Some(0x1000), None);

    assert_eq!(
        placement.tohost(placement.address_form()).unwrap(),
        Some(0x1000)
    );
    assert_eq!(
        placement.tohost(AddressForm::Bus).unwrap(),
        Some(0x1000),
        "both forms coincide at base zero"
    );
}

#[test]
fn test_placement_rejects_unaddressable_flat_ranges() {
    let below_base = ImagePlacement::new(PLACEMENT_BASE, 0x1_0000, Some(PLACEMENT_BASE - 8), None);
    assert!(below_base.tohost(below_base.address_form()).is_err());

    let beyond_image = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1_0000,
        Some(PLACEMENT_BASE + 0x1_0000),
        None,
    );
    assert!(
        beyond_image.tohost(beyond_image.address_form()).is_err(),
        "the eight-byte dword must fit inside the image memory"
    );

    let overflowing = ImagePlacement::new(0, 0x1_0000, Some(u64::MAX - 7), None);
    assert!(overflowing.tohost(overflowing.address_form()).is_err());

    // The bus form performs no conversion, so it neither wraps nor invents
    // an address: the configuration's own device map decides what exists.
    assert_eq!(
        overflowing.tohost(AddressForm::Bus).unwrap(),
        Some(u64::MAX - 7)
    );
}

#[test]
fn test_placement_absent_metadata_is_none() {
    let placement = ImagePlacement::new(PLACEMENT_BASE, 0x1_0000, None, None);

    assert_eq!(placement.tohost(AddressForm::Bus).unwrap(), None);
    assert_eq!(placement.tohost(placement.address_form()).unwrap(), None);
    assert!(placement.signature_info().is_none());
}

#[test]
fn test_placement_signature_range_boundaries() {
    // The last byte of the image is addressable; one past it is not.
    let ends_at_limit = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1000,
        None,
        Some(signature(PLACEMENT_BASE + 0x800, 0x800)),
    );
    assert_eq!(
        ends_at_limit
            .signature_address(
                ends_at_limit.signature_info().unwrap(),
                ends_at_limit.address_form()
            )
            .unwrap(),
        0x800
    );

    let one_past = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1000,
        None,
        Some(signature(PLACEMENT_BASE + 0x800, 0x801)),
    );
    assert!(one_past
        .signature_address(one_past.signature_info().unwrap(), one_past.address_form())
        .is_err());

    // An empty range needs no bytes; the library's empty-artifact rule
    // short-circuits before this call, and the conversion still refuses an
    // offset that leaves the image memory entirely.
    let empty_at_limit = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1000,
        None,
        Some(signature(PLACEMENT_BASE + 0x1000, 0)),
    );
    assert_eq!(
        empty_at_limit
            .signature_address(
                empty_at_limit.signature_info().unwrap(),
                empty_at_limit.address_form()
            )
            .unwrap(),
        0x1000
    );

    let empty_beyond = ImagePlacement::new(
        PLACEMENT_BASE,
        0x1000,
        None,
        Some(signature(PLACEMENT_BASE + 0x1001, 0)),
    );
    assert!(empty_beyond
        .signature_address(
            empty_beyond.signature_info().unwrap(),
            empty_beyond.address_form()
        )
        .is_err());
}

fn inputs<'a>(
    error: Option<String>,
    signature: Option<&'a SignatureInfo>,
    artifact_policy: ArtifactPolicy,
) -> ResultInputs<'a> {
    ResultInputs::new(7, 42, 0x8000_1000, false, error, signature, artifact_policy)
}

#[test]
fn test_result_inputs_assembles_observed_facts() {
    let info = signature(0x8000_2000, 8);
    let result = inputs(None, Some(&info), ArtifactPolicy::Report)
        .build(ArtifactOutcome::Read(vec![1, 2, 3]));

    assert_eq!(result.exit_code, 7);
    assert_eq!(result.cycles, 42);
    assert_eq!(result.final_pc, 0x8000_1000);
    assert!(!result.timed_out);
    assert!(result.error.is_none());
    assert_eq!(result.signature_addr, Some(0x8000_2000));
    assert_eq!(result.signature_data, Some(vec![1, 2, 3]));
}

#[test]
fn test_result_inputs_reports_or_suppresses_artifact_failures() {
    let info = signature(0x8000_2000, 8);
    let failure = "Signature artifact unavailable: outside the image";

    let reported = inputs(None, Some(&info), ArtifactPolicy::Report)
        .build(ArtifactOutcome::Failed(failure.to_string()));
    assert_eq!(reported.error.as_deref(), Some(failure));
    assert_eq!(reported.signature_data, None);
    assert_eq!(reported.signature_addr, Some(0x8000_2000));
    assert_eq!(reported.exit_code, 7);

    let suppressed = inputs(None, Some(&info), ArtifactPolicy::Suppress)
        .build(ArtifactOutcome::Failed(failure.to_string()));
    assert!(
        suppressed.error.is_none(),
        "the CLI policy keeps its documented silent absence"
    );
    assert_eq!(suppressed.signature_data, None);
    assert_eq!(suppressed.signature_addr, Some(0x8000_2000));
}

#[test]
fn test_result_inputs_preserves_a_primary_failure() {
    let info = signature(0x8000_2000, 8);
    let result = inputs(
        Some("Timeout after 6 cycles".to_string()),
        Some(&info),
        ArtifactPolicy::Report,
    )
    .build(ArtifactOutcome::Failed(
        "Signature artifact unavailable".to_string(),
    ));

    assert_eq!(
        result.error.as_deref(),
        Some("Timeout after 6 cycles; Signature artifact unavailable"),
        "the primary failure comes first and survives"
    );
    assert_eq!(result.exit_code, 7);
    assert_eq!(result.cycles, 42);
    assert_eq!(result.final_pc, 0x8000_1000);

    let suppressed = inputs(
        Some("Timeout after 6 cycles".to_string()),
        Some(&info),
        ArtifactPolicy::Suppress,
    )
    .build(ArtifactOutcome::Failed(
        "Signature artifact unavailable".to_string(),
    ));
    assert_eq!(suppressed.error.as_deref(), Some("Timeout after 6 cycles"));
}

#[test]
fn test_result_inputs_absent_and_empty_artifacts() {
    let absent = inputs(None, None, ArtifactPolicy::Report).build(ArtifactOutcome::Absent);
    assert_eq!(absent.signature_addr, None);
    assert_eq!(absent.signature_data, None);
    assert!(absent.error.is_none());

    let info = signature(0x8000_2000, 0);
    let empty = inputs(None, Some(&info), ArtifactPolicy::Report).build(ArtifactOutcome::Empty);
    assert_eq!(empty.signature_addr, Some(0x8000_2000));
    assert_eq!(empty.signature_data, Some(Vec::new()));
    assert!(
        empty.error.is_none(),
        "an empty declared region is not a failure"
    );
}

#[test]
fn test_result_inputs_timeout_shape_is_caller_supplied() {
    let result = ResultInputs::new(
        1,
        0,
        0x8000_0000,
        true,
        Some("Timeout after 0 cycles".to_string()),
        None,
        ArtifactPolicy::Report,
    )
    .build(ArtifactOutcome::Absent);

    assert!(result.timed_out);
    assert_eq!(result.cycles, 0);
    assert_eq!(result.final_pc, 0x8000_0000);
    assert_eq!(result.error.as_deref(), Some("Timeout after 0 cycles"));
}

#[test]
fn test_run_control_counts_only_retired_instructions() {
    let mut control = RunControl::new(3);
    assert!(control.may_execute());
    assert_eq!(control.cycles(), 0);

    for expected in 1..=3 {
        control.retire();
        assert_eq!(control.cycles(), expected);
    }

    assert!(
        !control.may_execute(),
        "the budget is exhausted after the permitted instructions"
    );
    assert_eq!(control.timeout_message(), "Timeout after 3 cycles");
}

#[test]
fn test_run_control_zero_budget_executes_nothing() {
    let control = RunControl::new(0);

    assert!(!control.may_execute());
    assert_eq!(control.cycles(), 0);
    assert_eq!(control.timeout_message(), "Timeout after 0 cycles");
}

#[test]
fn test_run_control_retains_the_exit_before_clearing_the_signal() {
    let mut cleared = 0u32;

    // Standard HTIF payload for exit code 1.
    let (code, failure) = RunControl::take_ram_exit(3, || {
        cleared += 1;
        Ok(())
    });
    assert_eq!(code, Some(1));
    assert!(failure.is_none());
    assert_eq!(cleared, 1, "the decoded exit is retained, then cleared");

    // A value without the exit command leaves the signal untouched.
    let (none, failure) = RunControl::take_ram_exit(0, || {
        cleared += 1;
        Ok(())
    });
    assert_eq!(none, None);
    assert!(failure.is_none());
    assert_eq!(cleared, 1, "a non-exit value must not clear the signal");

    // An alternative high-bit encoding is decoded the same way.
    let (alternative, failure) = RunControl::take_ram_exit((1u64 << 63) | 42, || {
        cleared += 1;
        Ok(())
    });
    assert_eq!(alternative, Some(42));
    assert!(failure.is_none());
    assert_eq!(cleared, 2);

    // A host failure while clearing is reported, and the guest code is
    // retained (dev-plan D6: never guest-visible).
    let (code, failure) =
        RunControl::take_ram_exit(3, || Err(MemoryError::Backend("clear failed".into())));
    assert_eq!(code, Some(1));
    assert!(matches!(failure, Some(MemoryError::Backend(_))));
}

#[test]
fn test_run_decision_zero_budget_never_steps_or_observes() {
    let mut control = RunControl::new(0);
    let mut decision = control.start::<&str>();
    let mut steps = 0;
    while matches!(decision, RunDecision::Continue) {
        steps += 1;
        decision = control.after_step(
            Ok(()),
            &mut [&mut |_| panic!("zero budget must not observe a signal")],
        );
    }
    assert_eq!(decision, RunDecision::Timeout);
    assert_eq!(steps, 0);
    assert_eq!(control.cycles(), 0);
}

#[test]
fn test_run_decision_continue_then_exhaustion() {
    let mut control = RunControl::new(2);
    assert_eq!(control.start::<&str>(), RunDecision::Continue);
    let mut observed = Vec::new();
    let mut observe = |cycles| {
        observed.push(cycles);
        None
    };
    assert_eq!(
        control.after_step::<&str>(Ok(()), &mut [&mut observe]),
        RunDecision::Continue
    );
    assert_eq!(
        control.after_step::<&str>(Ok(()), &mut [&mut observe]),
        RunDecision::Timeout
    );
    assert_eq!(observed, [1, 2]);
    assert_eq!(control.cycles(), 2);
    assert_eq!(control.timeout_message(), "Timeout after 2 cycles");
}

#[test]
fn test_run_decision_error_does_not_retire_or_observe() {
    let mut control = RunControl::new(2);
    assert_eq!(
        control.after_step::<&str>(Ok(()), &mut []),
        RunDecision::Continue
    );
    assert_eq!(
        control.after_step(
            Err("step failed"),
            &mut [&mut |_| { panic!("a failing step must not consume even a pending exit") }]
        ),
        RunDecision::ExecutionError("step failed")
    );
    assert_eq!(control.cycles(), 1);
}

#[test]
fn test_run_decision_first_exit_skips_lower_priority_observer_on_final_slot() {
    let mut control = RunControl::new(1);
    assert_eq!(
        control.after_step::<&str>(
            Ok(()),
            &mut [
                &mut |cycles| {
                    assert_eq!(cycles, 1);
                    Some(42)
                },
                &mut |_| panic!("lower-priority RAM must not be observed after HTIF exit"),
            ],
        ),
        RunDecision::GuestExit(42)
    );
    assert_eq!(control.cycles(), 1);
}

#[test]
fn test_run_decision_observes_in_order_and_retains_ram_exit_on_final_slot() {
    let observations = std::cell::RefCell::new(Vec::new());
    let signal = std::cell::Cell::new(3);
    let mut control = RunControl::new(1);
    let decision = control.after_step::<&str>(
        Ok(()),
        &mut [
            &mut |_| {
                observations.borrow_mut().push("htif");
                None
            },
            &mut |_| {
                observations.borrow_mut().push("ram");
                let (code, _failure) = RunControl::take_ram_exit(signal.get(), || {
                    observations.borrow_mut().push("clear");
                    signal.set(0);
                    Ok(())
                });
                code
            },
        ],
    );
    assert_eq!(*observations.borrow(), ["htif", "ram", "clear"]);
    assert_eq!(signal.get(), 0);
    assert_eq!(decision, RunDecision::GuestExit(1));
    assert_eq!(control.cycles(), 1);
}

/// ADDI x5, x0, 7 - one retirable instruction for installation tests.
const ADDI_X5_7: u32 = 0x0070_0293;

#[test]
fn test_install_image_loads_the_program_and_resets_to_the_entry_point() {
    let base = 0x8000_0000u64;
    let program = ADDI_X5_7.to_le_bytes();
    let mut seen_by_backend = None;

    let (core, memory) = install_image(
        &program,
        base,
        base,
        AddressForm::Flat {
            base_addr: base,
            memory_size: program.len() as u64,
        },
        false,
        |ram| {
            // The backend receives the RAM with the program already loaded.
            seen_by_backend = Some(ram.lock().unwrap().read_word(0).unwrap());
            let flat: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram;
            flat
        },
    );

    assert_eq!(seen_by_backend, Some(ADDI_X5_7));
    assert_eq!(core.state().pc, base);
    assert_eq!(memory.lock().unwrap().read_word(0).unwrap(), ADDI_X5_7);
}

#[test]
fn test_install_image_flat_form_subtracts_the_image_base() {
    let base = 0x8000_1000u64;
    let program = ADDI_X5_7.to_le_bytes();

    let (mut core, _memory) = install_image(
        &program,
        base,
        base,
        AddressForm::Flat {
            base_addr: base,
            memory_size: program.len() as u64,
        },
        false,
        |ram| {
            let flat: Arc<Mutex<dyn MemoryInterface + Send + Sync>> = ram;
            flat
        },
    );

    // The fetch at the guest entry point resolves to storage offset zero.
    core.step().expect("the flat form must translate the fetch");
    assert_eq!(core.state().regs[5], 7);
    assert_eq!(core.state().pc, base + 4);
}

#[test]
fn test_install_image_bus_form_passes_guest_addresses_through() {
    let base = 0x8000_2000u64;
    let program = ADDI_X5_7.to_le_bytes();

    let (mut core, _memory) = install_image(&program, base, base, AddressForm::Bus, false, |ram| {
        // The bus configuration composes its devices around the RAM
        // and maps guest addresses itself.
        let uart = Arc::new(Mutex::new(Uart16550::new(0x1000_0000)));
        let bus: Arc<Mutex<dyn MemoryInterface + Send + Sync>> =
            Arc::new(Mutex::new(SystemBus::new(ram, uart, base, 4)));
        bus
    });

    // The core passes the guest address through; the bus maps it to RAM.
    core.step()
        .expect("the bus form must map the fetch at the guest address");
    assert_eq!(core.state().regs[5], 7);
    assert_eq!(core.state().pc, base + 4);
}

#[test]
fn write_mem_rejects_u64_wrap_without_mutating_memory() {
    let sim = RiscVSimulator::new(0x1000);
    let err = sim
        .write_mem(u64::MAX, &[0xAA, 0xBB])
        .expect_err("wrapping write_mem must fail");
    assert!(
        err.to_string().contains("overflows the address space"),
        "expected overflow error, got: {err}"
    );
    assert_eq!(sim.read_mem(0, 1).unwrap(), vec![0]);
}

struct HighAddrMemory {
    last_byte: u8,
}

impl MemoryInterface for HighAddrMemory {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        if addr == u64::MAX {
            Ok(self.last_byte)
        } else {
            Err(MemoryError::InvalidAddress(addr))
        }
    }
    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.read_byte(addr).map(u64::from)
    }
    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.read_byte(addr).map(|b| i64::from(b as i8) as u64)
    }
    fn write_dword(&mut self, addr: u64, _value: u64) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_word(&mut self, addr: u64, _value: u32) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_half(&mut self, addr: u64, _value: u16) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_byte(&mut self, addr: u64, _value: u8) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn size(&self) -> usize {
        0
    }
}

#[test]
fn dump_signature_handles_u64_max_boundary_and_rejects_overflow() {
    let mem: Arc<Mutex<dyn MemoryInterface + Send + Sync>> =
        Arc::new(Mutex::new(HighAddrMemory { last_byte: 0x5A }));
    let exact_last = SignatureInfo {
        vaddr: u64::MAX,
        size: 1,
        file_offset: 0,
    };
    assert_eq!(
        dump_signature(&mem, Some(&exact_last)).unwrap(),
        Some(vec![0x5A])
    );

    let overflow = SignatureInfo {
        vaddr: u64::MAX,
        size: 2,
        file_offset: 0,
    };
    assert!(dump_signature(&mem, Some(&overflow)).is_err());

    let overflow_aligned = SignatureInfo {
        vaddr: u64::MAX - 7,
        size: 16,
        file_offset: 0,
    };
    assert!(dump_signature(&mem, Some(&overflow_aligned)).is_err());

    let over_isize = SignatureInfo {
        vaddr: 0,
        size: (isize::MAX as u64) + 1,
        file_offset: 0,
    };
    assert!(dump_signature(&mem, Some(&over_isize)).is_err());
}
