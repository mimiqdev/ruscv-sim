//! Stage 5 U3 external-interrupt guest on the native CLI and the native library.
//!
//! Flat has no PLIC window (contract D9), so it is not a route for this guest.

mod common;

const GUEST: &str = "s5_external";
const MAX_CYCLES: u64 = 100_000;

#[test]
fn s5_external_passes_on_the_native_cli_and_library() {
    common::s5_guest::run_pass_test(GUEST, MAX_CYCLES);
}

#[test]
fn s5_external_negative_mutation_fails_its_check() {
    // The handler expects external cause 11. Changing that immediate makes
    // the same self-check fail.
    common::s5_guest::run_negative_mutation_test(
        GUEST,
        "    addi    t1, t1, 11",
        "    addi    t1, t1, 3",
        MAX_CYCLES,
    );
}
