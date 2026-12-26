//! Stage 5 U2 timer-interrupt guest on the native CLI and the native library.
//!
//! Flat has no CLINT window (contract D9), so it is not a route for this guest.

mod common;

const GUEST: &str = "s5_timer";
const MAX_CYCLES: u64 = 100_000;

#[test]
fn s5_timer_passes_on_the_native_cli_and_library() {
    common::s5_guest::run_pass_test(GUEST, MAX_CYCLES);
}

#[test]
fn s5_timer_negative_mutation_fails_its_check() {
    // The guest expects MTIP, bit 7, after the compare write. Changing that
    // mask makes the same self-check fail.
    common::s5_guest::run_negative_mutation_test(
        GUEST,
        "    li      t2, 0x80\n    and     t1, t1, t2",
        "    li      t2, 0x40\n    and     t1, t1, t2",
        MAX_CYCLES,
    );
}
