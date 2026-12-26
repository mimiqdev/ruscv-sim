//! Stage 5 U1 guest on the native CLI and the native library.
//!
//! Flat has no CLINT window (contract D9), so it is not a route for this guest.

mod common;

const GUEST: &str = "s5_counters";
const MAX_CYCLES: u64 = 100_000;

#[test]
fn s5_counters_passes_on_the_native_cli_and_library() {
    common::s5_guest::run_pass_test(GUEST, MAX_CYCLES);
}

#[test]
fn s5_counters_negative_mutation_fails_its_check() {
    // Contract §7.1. The guest's mtimecmp reset check expects all-ones.
    // Changing that expected value makes the same self-check fail.
    common::s5_guest::run_negative_mutation_test(
        GUEST,
        "    li      t2, -1\n    bne     t1, t2, fail",
        "    li      t2, 0\n    bne     t1, t2, fail",
        MAX_CYCLES,
    );
}
