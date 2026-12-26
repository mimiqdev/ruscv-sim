//! Stage 5 U2 software-interrupt guest on the native CLI and the native library.
//!
//! Flat has no CLINT window (contract D9), so it is not a route for this guest.

mod common;

const GUEST: &str = "s5_software";
const MAX_CYCLES: u64 = 100_000;

#[test]
fn s5_software_passes_on_the_native_cli_and_library() {
    common::s5_guest::run_pass_test(GUEST, MAX_CYCLES);
}

#[test]
fn s5_software_negative_mutation_fails_its_check() {
    // The guest expects msip to read back 1. Changing that expected value
    // makes the same self-check fail.
    common::s5_guest::run_negative_mutation_test(
        GUEST,
        "    li      t2, 1\n    bne     t1, t2, fail",
        "    li      t2, 0\n    bne     t1, t2, fail",
        MAX_CYCLES,
    );
}
