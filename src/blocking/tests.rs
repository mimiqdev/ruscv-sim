//! Adapter parity and negative-control tests for the blocking RAM route.

use super::adapter::TlmRamAdapter;
use super::test_support::{Call, Mutation, ScriptTarget};
use super::*;
use crate::memory::{MemoryError, SimpleMemory};
use crate::physical::{
    AtomicAccess, AtomicAccessError, AtomicOrdering, AtomicProtocolError, AtomicRequest,
    PhysicalAccessError, PhysicalProtocolError, PhysicalRequest, PhysicalTargetRejectionReason,
    PhysicalWidth, ValidatedPhysicalAccess,
};
use crate::ram::RamSlot;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const BASE: u64 = 0x8000_0000;
const SIZE: usize = 0x400;

fn native_slot(size: usize) -> RamSlot {
    RamSlot::native(Arc::new(Mutex::new(SimpleMemory::new(size))), BASE, size)
}

fn tlm_slot(target: &Arc<ScriptTarget>, size: usize) -> RamSlot {
    RamSlot::tlm(
        target.clone(),
        BASE,
        size,
        TickPeriod::DEFAULT,
        false,
        false,
    )
    .unwrap()
}

#[test]
fn widths_and_raw_bytes_match_the_native_ram_route() {
    let mut native = ValidatedPhysicalAccess::new(native_slot(SIZE));
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let mut tlm = ValidatedPhysicalAccess::new(tlm_slot(&target, SIZE));

    for width in [1usize, 2, 4, 8] {
        let physical_width = PhysicalWidth::from_bytes(width).unwrap();
        for offset in [0u64, 8, 0x20] {
            let paddr = BASE + offset;
            let pattern: Vec<u8> = (0..width)
                .map(|index| {
                    0xa5u8
                        .wrapping_add((index * 17) as u8)
                        .wrapping_add(offset as u8)
                })
                .collect();

            let write = PhysicalRequest::data_write(paddr, physical_width, &pattern).unwrap();
            assert!(native.access(write).unwrap().is_write_acknowledgement());
            let write = PhysicalRequest::data_write(paddr, physical_width, &pattern).unwrap();
            assert!(tlm.access(write).unwrap().is_write_acknowledgement());

            let read = PhysicalRequest::data_read(paddr, physical_width).unwrap();
            let native_bytes = native.access(read).unwrap().read_bytes().unwrap().to_vec();
            let read = PhysicalRequest::data_read(paddr, physical_width).unwrap();
            let tlm_bytes = tlm.access(read).unwrap().read_bytes().unwrap().to_vec();

            assert_eq!(native_bytes, pattern, "width {width} at {offset:#x}");
            assert_eq!(
                tlm_bytes, native_bytes,
                "width {width} at {offset:#x}: raw bytes differ from native"
            );
        }
    }

    // Fetch is the same raw-byte mapping with the Fetch extension.
    let fetch = PhysicalRequest::fetch(BASE, PhysicalWidth::Word).unwrap();
    let native_bytes = native.access(fetch).unwrap().read_bytes().unwrap().to_vec();
    let fetch = PhysicalRequest::fetch(BASE, PhysicalWidth::Word).unwrap();
    let tlm_bytes = tlm.access(fetch).unwrap().read_bytes().unwrap().to_vec();
    assert_eq!(tlm_bytes, native_bytes);
    let calls = target.log();
    assert_eq!(calls.last().unwrap().access_kind, PhysicalAccessKind::Fetch);
}

#[test]
fn every_response_status_maps_to_the_contract_category() {
    let expected = [
        (BlockingResponseStatus::Ok, None),
        (BlockingResponseStatus::AddressError, Some("target")),
        (BlockingResponseStatus::CommandError, Some("target")),
        (BlockingResponseStatus::BurstError, Some("target")),
        (BlockingResponseStatus::ByteEnableError, Some("target")),
        (BlockingResponseStatus::GenericError, Some("host")),
    ];
    for (status, category) in expected {
        let target = Arc::new(ScriptTarget::new(BASE, SIZE));
        target.set_status(status);
        let mut port = ValidatedPhysicalAccess::new(tlm_slot(&target, SIZE));
        let request = PhysicalRequest::data_read(BASE + 8, PhysicalWidth::Word).unwrap();
        let result = port.access(request);
        match category {
            None => assert!(result.is_ok(), "{status:?} was not a completion"),
            Some("target") => {
                let error = result.unwrap_err();
                assert!(
                    matches!(
                        &error,
                        PhysicalAccessError::TargetRejected(rejection)
                            if rejection.reason == PhysicalTargetRejectionReason::TargetError
                    ),
                    "{status:?} was not a guest-visible target fault: {error:?}"
                );
                assert!(
                    error.to_string().contains(status.name()),
                    "{status:?} lost its IEEE name: {error}"
                );
            }
            Some("host") => {
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, PhysicalAccessError::BackendFailure(_)),
                    "{status:?} was not a host failure: {error:?}"
                );
                assert!(
                    error.to_string().contains(status.name()),
                    "{status:?} lost its IEEE name: {error}"
                );
            }
            Some(other) => panic!("unknown expected category {other}"),
        }
    }

    // A left-incomplete payload is a protocol failure, never a completion.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_status(BlockingResponseStatus::Incomplete);
    let mut port = ValidatedPhysicalAccess::new(tlm_slot(&target, SIZE));
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(
        matches!(
            port.access(request),
            Err(PhysicalAccessError::Protocol(
                PhysicalProtocolError::BackendProtocol { .. }
            ))
        ),
        "an incomplete payload was accepted as a completion"
    );
}

#[test]
fn an_incomplete_or_modified_payload_is_not_a_completion() {
    for mutation in [Mutation::Address, Mutation::Command, Mutation::Length] {
        let target = Arc::new(ScriptTarget::new(BASE, SIZE));
        target.set_mutation(mutation);
        let mut port = ValidatedPhysicalAccess::new(tlm_slot(&target, SIZE));
        let request =
            PhysicalRequest::data_write(BASE + 8, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
        let result = port.access(request);
        assert!(result.is_err(), "{mutation:?} was accepted: {result:?}");
        let error = result.unwrap_err();
        assert!(
            matches!(
                error,
                PhysicalAccessError::Protocol(PhysicalProtocolError::BackendProtocol { .. })
            ),
            "{mutation:?} was not a protocol failure: {error:?}"
        );
        assert!(
            error.to_string().contains("changed the request payload"),
            "{mutation:?} lost its protocol classification: {error}"
        );
    }
}

#[test]
fn one_access_issues_exactly_one_transaction() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let mut port = ValidatedPhysicalAccess::new(tlm_slot(&target, SIZE));
    let payload = [1u8, 2, 3, 4, 5, 6, 7, 8];
    let write = PhysicalRequest::data_write(BASE + 8, PhysicalWidth::Doubleword, &payload).unwrap();
    port.access(write).unwrap();
    let read = PhysicalRequest::data_read(BASE + 8, PhysicalWidth::Byte).unwrap();
    port.access(read).unwrap();
    let fetch = PhysicalRequest::fetch(BASE + 16, PhysicalWidth::Word).unwrap();
    port.access(fetch).unwrap();

    assert_eq!(
        target.log(),
        vec![
            Call {
                address: BASE + 8,
                command: BlockingCommand::Write,
                length: 8,
                access_kind: PhysicalAccessKind::DataWrite,
                initiator: BlockingInitiator::Hart,
                local_offset_fs: 0,
                may_suspend: false,
                atomic: false,
            },
            Call {
                address: BASE + 8,
                command: BlockingCommand::Read,
                length: 1,
                access_kind: PhysicalAccessKind::DataRead,
                initiator: BlockingInitiator::Hart,
                local_offset_fs: 0,
                may_suspend: false,
                atomic: false,
            },
            Call {
                address: BASE + 16,
                command: BlockingCommand::Read,
                length: 4,
                access_kind: PhysicalAccessKind::Fetch,
                initiator: BlockingInitiator::Hart,
                local_offset_fs: 0,
                may_suspend: false,
                atomic: false,
            },
        ],
        "one physical access must become exactly one blocking transaction"
    );
    assert_eq!(target.transactions.load(Ordering::SeqCst), 3);
}

#[test]
fn an_unknown_completion_blocks_further_access_until_reset() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    target.set_unknown(true);
    let request =
        PhysicalRequest::data_write(BASE + 8, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert_eq!(target.transactions.load(Ordering::SeqCst), 1);
    assert!(slot.poison_reason().is_some());

    // No access may reach the target again before an acknowledged reset.
    let request = PhysicalRequest::data_read(BASE + 8, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert_eq!(
        target.transactions.load(Ordering::SeqCst),
        1,
        "a poisoned transport issued another access"
    );

    // A refused reset cannot unpoison the transport.
    target.set_unknown(false);
    target.set_reset_ack(false);
    assert!(slot.begin_window().is_err());
    let request = PhysicalRequest::data_read(BASE + 8, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert_eq!(target.transactions.load(Ordering::SeqCst), 1);

    // An acknowledged reset unpoisons it; its debug zero-fill is not a
    // transaction.
    target.set_reset_ack(true);
    slot.begin_window().unwrap();
    assert_eq!(target.resets.load(Ordering::SeqCst), 2);
    assert_eq!(target.transactions.load(Ordering::SeqCst), 1);
    let request =
        PhysicalRequest::data_write(BASE + 8, PhysicalWidth::Word, &[9, 8, 7, 6]).unwrap();
    port.access(request).unwrap();
    assert_eq!(target.transactions.load(Ordering::SeqCst), 2);
    assert_eq!(target.bytes_at(BASE + 8, 4), [9, 8, 7, 6]);
}

#[test]
fn a_target_panic_is_an_unknown_completion() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    target.set_panic(true);
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert!(slot.poison_reason().is_some());
    target.set_panic(false);
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert_eq!(target.transactions.load(Ordering::SeqCst), 1);
    slot.begin_window().unwrap();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(port.access(request).is_ok());
}

#[test]
fn delay_conversion_is_exact_rounded_up_and_checked() {
    let period = TickPeriod::DEFAULT;
    assert_eq!(Femtoseconds::ZERO.to_platform_ticks(period), Ok(0));
    assert_eq!(
        Femtoseconds::new(2_000_000).to_platform_ticks(period),
        Ok(2)
    );
    assert_eq!(
        Femtoseconds::new(1_500_000).to_platform_ticks(period),
        Ok(2),
        "a positive remainder must round up"
    );
    assert_eq!(
        Femtoseconds::new(1).to_platform_ticks(period),
        Ok(1),
        "a positive sub-tick delay must not disappear"
    );
    assert_eq!(Femtoseconds::new(999_999).to_platform_ticks(period), Ok(1));
    assert_eq!(
        Femtoseconds::new(7).to_platform_ticks(TickPeriod::new(Femtoseconds::ZERO)),
        Err(DelayConversionError::Malformed),
        "a zero tick period is malformed, not an infinite tick count"
    );

    let bound = TurnCompletionBound::new(Femtoseconds::new(2_000_000), period).unwrap();
    assert_eq!(bound.ticks_per_transaction(), 2);
    assert_eq!(bound.transactions(), MAX_GUEST_TRANSACTIONS_PER_TURN);
    assert_eq!(bound.ticks(), 2 * MAX_GUEST_TRANSACTIONS_PER_TURN);
    // A sub-tick declared maximum still reserves one whole tick per
    // transaction, so the bound cannot round the delay away.
    let sub_tick = TurnCompletionBound::new(Femtoseconds::new(1), period).unwrap();
    assert_eq!(sub_tick.ticks_per_transaction(), 1);
    assert_eq!(sub_tick.ticks(), MAX_GUEST_TRANSACTIONS_PER_TURN);
    assert_eq!(
        TurnCompletionBound::new(
            Femtoseconds::new(u64::MAX),
            TickPeriod::new(Femtoseconds::new(1))
        ),
        Err(DelayConversionError::Overflow),
        "a bound that overflows the tick count is an adapter failure"
    );
}

#[test]
fn annotated_delay_is_converted_and_consumed_once_per_turn() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(2_000_000);
    target.set_delay(1_500_000);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());

    slot.begin_transport_turn();
    let request = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    port.access(request).unwrap();
    let delay = slot.take_transport_turn_delay();
    assert_eq!(delay.ticks, 2, "1.5 ns must round up to two ticks");
    assert_eq!(delay.femtoseconds, Femtoseconds::new(1_500_000));
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(1_500_000),
        "the boundary fact keeps the exact annotated delay"
    );

    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    port.access(request).unwrap();
    assert_eq!(slot.take_transport_turn_delay().ticks, 2);
    assert_eq!(slot.consumed_delay(), Femtoseconds::new(3_000_000));
}

#[test]
fn each_delay_consumption_outcome_follows_the_contract() {
    // Successful access: the entire reported delay is consumed.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(1_000_000);
    target.set_delay(1_000_000);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    assert!(port.access(request).unwrap().is_write_acknowledgement());
    assert_eq!(slot.take_transport_turn_delay().ticks, 1);

    // Guest-visible target fault: the delay is still elapsed once.
    target.set_status(BlockingResponseStatus::AddressError);
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::TargetRejected(_))
    ));
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        1,
        "a target fault did not consume its reported delay"
    );

    // Known transport/host failure: the annotated delay is marked elapsed.
    target.set_status(BlockingResponseStatus::GenericError);
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::BackendFailure(_))
    ));
    assert_eq!(slot.take_transport_turn_delay().ticks, 1);

    // Protocol failure: an incomplete payload is not a completion, so its
    // annotation is not trusted as elapsed.
    target.set_status(BlockingResponseStatus::Incomplete);
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::Protocol(_))
    ));
    assert_eq!(slot.take_transport_turn_delay().ticks, 0);

    // Unknown completion: earlier known committed delay is preserved, and the
    // unknown transaction itself consumes nothing.
    target.set_status(BlockingResponseStatus::Ok);
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[5, 6, 7, 8]).unwrap();
    port.access(request).unwrap();
    target.set_unknown(true);
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    assert!(matches!(
        port.access(request),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        1,
        "a later unknown completion erased an already elapsed delay"
    );
}

#[test]
fn a_response_above_the_declared_maximum_is_an_overshoot_failure() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(1_000_000);
    target.set_delay(3_000_000);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::BackendFailure(_)),
        "an overshoot was not a simulator-side failure: {error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("overshoot 2000000"), "{message}");
    assert!(
        message.contains("conservative completion bound"),
        "{message}"
    );
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        3,
        "a known overshoot delay must still be reported once"
    );
    assert_eq!(slot.consumed_delay(), Femtoseconds::new(3_000_000));
}

#[test]
fn delay_overflow_and_a_malformed_period_are_adapter_failures() {
    // Two responses at the declared maximum overflow the exact total.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(u64::MAX);
    target.set_delay(u64::MAX);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    port.access(request).unwrap();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(matches!(error, PhysicalAccessError::BackendFailure(_)));
    assert!(error.to_string().contains("overflowed"), "{error}");

    // A zero declared tick period cannot represent any positive delay.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    assert_eq!(
        TlmRamAdapter::with_tick_period(target, TickPeriod::new(Femtoseconds::ZERO), false, false,)
            .err(),
        Some(DelayConversionError::Malformed)
    );
}

#[test]
fn completed_writes_are_recorded_for_committed_write_visibility() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    assert_eq!(slot.committed_write_version(), Some(0));
    let write = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    port.access(write).unwrap();
    assert_eq!(
        slot.committed_write_version(),
        Some(1),
        "a completed write must be recorded"
    );
    let read = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    port.access(read).unwrap();
    assert_eq!(slot.committed_write_version(), Some(1));
    target.set_status(BlockingResponseStatus::GenericError);
    let write = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[5, 6, 7, 8]).unwrap();
    port.access(write).unwrap_err();
    assert_eq!(
        slot.committed_write_version(),
        Some(1),
        "a rejected write is not a committed write"
    );
    assert_eq!(target.bytes_at(BASE, 4), [1, 2, 3, 4]);
}

#[test]
fn a_target_that_ignores_the_atomic_extension_is_a_protocol_failure() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    let request =
        AtomicRequest::load_reserved(BASE + 8, PhysicalWidth::Word, AtomicOrdering::default())
            .unwrap();
    let error = port.access_atomic(request).unwrap_err();
    assert!(
        matches!(
            &error,
            AtomicAccessError::Protocol(AtomicProtocolError::BackendProtocol { context })
                if context.contains("without an atomic completion")
        ),
        "an unanswered atomic extension was not a protocol failure: {error:?}"
    );
    assert_eq!(
        target.transactions.load(Ordering::SeqCst),
        1,
        "the atomic extension did not reach the target"
    );

    // A poisoned transport reports unknown completion before any new access,
    // including an atomic envelope.
    target.set_unknown(true);
    let write = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[0; 4]).unwrap();
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    assert!(matches!(
        port.access(write),
        Err(PhysicalAccessError::UnknownCompletion(_))
    ));
    let request =
        AtomicRequest::load_reserved(BASE + 8, PhysicalWidth::Word, AtomicOrdering::default())
            .unwrap();
    assert!(matches!(
        port.access_atomic(request),
        Err(AtomicAccessError::UnknownCompletion(_))
    ));
    assert_eq!(target.transactions.load(Ordering::SeqCst), 2);
}

#[test]
fn host_views_use_debug_transport_not_blocking_transactions() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    slot.program(8, &[1, 2, 3, 4]).unwrap();
    assert_eq!(
        target.transactions.load(Ordering::SeqCst),
        0,
        "installation used b_transport"
    );
    assert_eq!(slot.host_read(8, 4).unwrap(), vec![1, 2, 3, 4]);
    assert_eq!(slot.read_word(8).unwrap(), 0x0403_0201);
    assert_eq!(
        target.transactions.load(Ordering::SeqCst),
        0,
        "a host view used b_transport"
    );
    assert!(target.debug_requests.load(Ordering::SeqCst) >= 2);
    let before = target.transactions.load(Ordering::SeqCst);
    slot.begin_window().unwrap();
    assert_eq!(target.transactions.load(Ordering::SeqCst), before);
    assert_eq!(slot.host_read(0, 4).unwrap(), vec![0, 0, 0, 0]);
}

#[test]
fn a_failed_or_short_debug_transport_is_a_host_failure() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    let slot = tlm_slot(&target, SIZE);
    target.set_debug_short(true);
    let error = slot.host_read(0, 4).unwrap_err();
    assert!(
        matches!(&error, MemoryError::Backend(_)),
        "a short debug transport was not a host failure: {error:?}"
    );
    assert!(error.to_string().contains("transferred"));
    assert!(slot.program(0, &[1, 2, 3]).is_err());
    target.set_debug_short(false);
    slot.program(0, &[1, 2, 3]).unwrap();
    assert_eq!(slot.host_read(0, 3).unwrap(), vec![1, 2, 3]);
}

#[test]
fn femtoseconds_arithmetic_is_checked() {
    assert_eq!(
        Femtoseconds::new(3).checked_add(Femtoseconds::new(4)),
        Some(Femtoseconds::new(7))
    );
    assert_eq!(
        Femtoseconds::new(u64::MAX).checked_add(Femtoseconds::new(1)),
        None
    );
    assert_eq!(Femtoseconds::new(u64::MAX).checked_mul(2), None);
    assert_eq!(
        Femtoseconds::new(1_000).checked_mul(1_000),
        Some(Femtoseconds::new(1_000_000))
    );
}

/// The declared worst-case transaction count is pinned here, because it sizes
/// every guest turn's conservative completion bound (dev-plan D7).  A turn at
/// the declared maximum fits exactly; one more transaction in the same turn
/// exceeds the bound, and its known delay is still accounted.
#[test]
fn a_guest_turn_may_use_the_declared_worst_case_transactions() {
    const WORST_CASE: u64 = 18;
    assert_eq!(
        MAX_GUEST_TRANSACTIONS_PER_TURN, WORST_CASE,
        "the declared worst-case transaction count changed; update its derivation and this bound test"
    );
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(1_000_000);
    target.set_delay(1_000_000);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    assert_eq!(slot.turn_completion_bound_ticks(), Some(WORST_CASE));

    slot.begin_transport_turn();
    for _ in 0..WORST_CASE {
        let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
        port.access(request).unwrap();
    }
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        WORST_CASE,
        "a turn at the declared maximum must fit its bound exactly"
    );

    slot.begin_transport_turn();
    for _ in 0..WORST_CASE {
        let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
        port.access(request).unwrap();
    }
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::BackendFailure(_)),
        "a turn above the declared transaction count was accepted: {error:?}"
    );
    assert!(
        error.to_string().contains("conservative completion bound"),
        "{error}"
    );
    assert!(error.to_string().contains("overshoot 1 ticks"), "{error}");
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        WORST_CASE + 1,
        "the known over-bound delay must still be accounted once"
    );
}

/// A successful write commits before delay accounting can fail, so
/// committed-write visibility stays truthful on an overflowing annotation.
#[test]
fn a_completed_write_is_recorded_before_delay_accounting_fails() {
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(u64::MAX);
    target.set_delay(u64::MAX);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();

    let first = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    port.access(first).unwrap();
    assert_eq!(slot.committed_write_version(), Some(1));

    let second = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[5, 6, 7, 8]).unwrap();
    let error = port.access(second).unwrap_err();
    assert!(matches!(error, PhysicalAccessError::BackendFailure(_)));
    assert!(error.to_string().contains("overflowed"), "{error}");
    assert_eq!(
        slot.committed_write_version(),
        Some(2),
        "a completed write was not recorded before delay accounting failed"
    );
    assert_eq!(target.bytes_at(BASE, 4), [5, 6, 7, 8]);
}

/// The declared maximum is a construction snapshot, not a live query: a target
/// that changes its declaration later cannot disagree with the cached turn
/// bound (dev-plan D7).
#[test]
fn the_declared_maximum_is_a_construction_snapshot() {
    let target = crate::blocking::test_support::DelayingRam::new(1_000_000, 1_000_000);
    let slot = RamSlot::tlm(
        target.clone(),
        BASE,
        SIZE,
        TickPeriod::DEFAULT,
        false,
        false,
    )
    .unwrap();
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    target.set_declared_max_delay(0);

    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    port.access(request)
        .expect("the cached one-nanosecond maximum must still admit a one-nanosecond response");
    assert_eq!(slot.take_transport_turn_delay().ticks, 1);

    target.set_delay(2_000_000);
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::BackendFailure(_)),
        "a response above the cached maximum was accepted: {error:?}"
    );
    assert!(error.to_string().contains("overshoot 1000000"), "{error}");
}

// ---- Non-blocking U1: suspension, host elapsed time and the D4 rules ----

fn suspending_slot(target: &Arc<super::test_support::SuspendingTarget>) -> RamSlot {
    RamSlot::tlm(
        target.clone(),
        BASE,
        SIZE,
        TickPeriod::DEFAULT,
        false,
        false,
    )
    .unwrap()
}

/// nb D4 step 1: an unknown completion outranks the new rules and the
/// overshoot rule, whichever `e` it carries.
#[test]
fn an_unknown_completion_outranks_the_new_rules() {
    // The flag is clear and the target reports 1.5 ticks of host time within a
    // 2.5-tick delay: the unmarked-elapsed rule must not reclassify it, and the
    // two amounts round to different tick counts, so the charge is observable.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(1_500_000);
    target.set_delay(2_500_000);
    target.set_unknown(true);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::UnknownCompletion(_)),
        "an unknown completion with elapsed time was reclassified: {error:?}"
    );
    assert!(
        slot.poison_reason().is_some(),
        "the unknown completion did not poison the transport"
    );
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        2,
        "the unknown completion did not charge its rounded e"
    );
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(1_500_000),
        "the unknown completion charged a different amount than its e"
    );

    // The same response with `e` above the declared maximum: still an unknown
    // completion, with the overshoot the charge raised appended.
    let target = Arc::new(ScriptTarget::new(BASE, SIZE));
    target.set_elapsed(2_000_000);
    target.set_unknown(true);
    let slot = tlm_slot(&target, SIZE);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::UnknownCompletion(_)),
        "an overshooting unknown completion was reclassified: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("could not establish the outcome"),
        "the unknown completion lost its classification: {message}"
    );
    assert!(
        message.contains("also failed") && message.contains("overshoot"),
        "the charge's overshoot was not appended: {message}"
    );
}

/// nb D4 step 3: an `Ok` write that then fails the elapsed-above-delay rule is
/// still recorded, on the plain path and on the atomic path.
#[test]
fn a_recorded_write_survives_the_new_rules() {
    // 2.5 ticks of host time against a 1.5-tick delay: a protocol failure that
    // must not drop the committed-write record (ADR-0002 §6).
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(2_500_000);
    target.set_delay(1_500_000);
    let slot = suspending_slot(&target);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let write = PhysicalRequest::data_write(BASE, PhysicalWidth::Word, &[1, 2, 3, 4]).unwrap();
    let error = port.access(write).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("above its 1500000 fs response delay"),
        "the store was not the elapsed-above-delay rule: {error}"
    );
    assert_eq!(
        slot.committed_write_version(),
        Some(1),
        "an `Ok` store that failed the rule was not recorded"
    );

    // The same rule on the atomic path, through the same shared helper.
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(2_500_000);
    target.set_delay(1_500_000);
    let slot = suspending_slot(&target);
    let mut port = crate::physical::ValidatedAtomicAccess::new(slot.clone());
    slot.begin_transport_turn();
    let operand = 1u32.to_le_bytes();
    let request = AtomicRequest::rmw(
        BASE,
        PhysicalWidth::Word,
        AtomicOrdering {
            aq: false,
            rl: false,
        },
        &operand,
        crate::hart_amods::transform(
            crate::hart_amods::AmoOperation::Add,
            crate::physical::AmoWidth::Word,
        ),
    )
    .unwrap();
    let error = port.access_atomic(request).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("above its 1500000 fs response delay"),
        "the AMO was not the elapsed-above-delay rule: {error}"
    );
    assert_eq!(
        slot.committed_write_version(),
        Some(1),
        "an `Ok` AMO that failed the rule was not recorded"
    );
}

/// nb D4 step 6: the charged amount holds on the atomic path as on the plain
/// path. A terminal `Ok` AMO with `e < d` charges its rounded delay once, a
/// guest-visible fault on an AMO charges the same delay, and an `Ok` AMO with
/// `e > d` is the elapsed-above-delay failure that charges `e`.
#[test]
fn an_atomic_response_charges_its_elapsed_time() {
    let operand = 1u32.to_le_bytes();

    fn amo(operand: &[u8]) -> AtomicRequest<'_> {
        AtomicRequest::rmw(
            BASE,
            PhysicalWidth::Word,
            AtomicOrdering {
                aq: false,
                rl: false,
            },
            operand,
            crate::hart_amods::transform(
                crate::hart_amods::AmoOperation::Add,
                crate::physical::AmoWidth::Word,
            ),
        )
        .unwrap()
    }

    // A terminal `Ok` with `e < d` charges the rounded delay exactly once.
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(1_500_000);
    target.set_delay(2_500_000);
    let slot = suspending_slot(&target);
    let mut port = crate::physical::ValidatedAtomicAccess::new(slot.clone());
    slot.begin_transport_turn();
    port.access_atomic(amo(&operand)).unwrap();
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(2_500_000),
        "an `Ok` AMO charged its host elapsed time instead of its delay"
    );
    assert_eq!(
        slot.host_elapsed(),
        Femtoseconds::new(1_500_000),
        "an `Ok` AMO did not total its host elapsed time"
    );

    // A guest-visible fault with `e < d` charges the same delay.
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(1_500_000);
    target.set_delay(2_500_000);
    target.set_data_outcome(super::test_support::ScriptedOutcome::Status(
        BlockingResponseStatus::AddressError,
    ));
    let slot = suspending_slot(&target);
    let mut port = crate::physical::ValidatedAtomicAccess::new(slot.clone());
    slot.begin_transport_turn();
    assert!(
        matches!(
            port.access_atomic(amo(&operand)),
            Err(AtomicAccessError::TargetRejected(_))
        ),
        "a faulted AMO was not a guest-visible target fault"
    );
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(2_500_000),
        "a guest-visible AMO fault did not charge its rounded delay"
    );

    // An `Ok` AMO with `e > d` is the elapsed-above-delay failure, charged `e`.
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(10_000_000);
    target.set_elapsed(2_500_000);
    target.set_delay(1_500_000);
    let slot = suspending_slot(&target);
    let mut port = crate::physical::ValidatedAtomicAccess::new(slot.clone());
    slot.begin_transport_turn();
    let error = port.access_atomic(amo(&operand)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("above its 1500000 fs response delay"),
        "the AMO was not the elapsed-above-delay rule: {error}"
    );
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(2_500_000),
        "the elapsed-above-delay AMO failure did not charge its `e`"
    );
    assert_eq!(
        slot.host_elapsed(),
        Femtoseconds::new(2_500_000),
        "the elapsed-above-delay AMO failure did not total its `e`"
    );
}

/// nb D4 step 6: an incomplete response whose delay is above the declared
/// maximum is still today's host failure, and it is still charged its `e`.
#[test]
fn an_incomplete_response_charges_its_elapsed_time_despite_an_overshoot() {
    let target = super::test_support::SuspendingTarget::new();
    target.set_declared_max_delay(1_000_000);
    target.set_elapsed(1_500_000);
    target.set_delay(3_000_000);
    target.set_data_outcome(super::test_support::ScriptedOutcome::Status(
        BlockingResponseStatus::Incomplete,
    ));
    let slot = suspending_slot(&target);
    let mut port = ValidatedPhysicalAccess::new(slot.clone());
    slot.begin_transport_turn();
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    assert!(
        matches!(error, PhysicalAccessError::BackendFailure(_)),
        "an incomplete overshoot was not today's host failure: {error:?}"
    );
    assert!(
        error.to_string().contains("overshoot 2000000"),
        "the incomplete response lost today's overshoot detail: {error}"
    );
    assert_eq!(
        slot.consumed_delay(),
        Femtoseconds::new(1_500_000),
        "an incomplete response was not charged its e"
    );
    assert_eq!(slot.host_elapsed(), Femtoseconds::new(1_500_000));
}

/// nb D3: the flag needs a Hart initiator, so a debug inbound request in an
/// open turn carries none while a Hart request in the same turn does.
#[test]
fn only_a_hart_request_in_an_open_turn_carries_may_suspend() {
    let target = super::test_support::SuspendingTarget::new();
    let slot = suspending_slot(&target);
    slot.begin_transport_turn();
    for initiator in [BlockingInitiator::Hart, BlockingInitiator::DebugInbound] {
        let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
        slot.raw(&request, 0, initiator, 0).unwrap();
    }
    let flags: Vec<_> = target
        .log()
        .into_iter()
        .map(|call| (call.initiator, call.may_suspend))
        .collect();
    assert_eq!(
        flags,
        vec![
            (BlockingInitiator::Hart, true),
            (BlockingInitiator::DebugInbound, false),
        ],
        "the flag ignored the initiator"
    );
}

/// nb D3: the guest-turn window the flag depends on has exactly one opener, so
/// every debug path is outside it.
#[test]
fn begin_transport_turn_has_one_guest_turn_call_site() {
    // The whole dotted-call set over the crate's holders of the live RAM slot:
    // `Installed::turn` opens the window, `Platform` forwards it to the slot and
    // the bus, and the host views and the debug paths must stay outside, because
    // every holder shares the same adapter state.
    for (file, source, expected) in guest_turn_window_audit() {
        assert_eq!(
            source.matches(".begin_transport_turn()").count(),
            expected,
            "{file} changed its guest-turn window call sites"
        );
    }
}

/// Each audited file with its expected `.begin_transport_turn()` count.
fn guest_turn_window_audit() -> Vec<(&'static str, &'static str, usize)> {
    vec![
        ("machine/mod.rs", include_str!("../machine/mod.rs"), 1),
        (
            "machine/platform.rs",
            include_str!("../machine/platform.rs"),
            2,
        ),
        ("machine/owned.rs", include_str!("../machine/owned.rs"), 0),
        (
            "machine/host_memory.rs",
            include_str!("../machine/host_memory.rs"),
            0,
        ),
        ("executor.rs", include_str!("../executor.rs"), 0),
        ("executor/debug.rs", include_str!("../executor/debug.rs"), 0),
        ("executor/flat.rs", include_str!("../executor/flat.rs"), 0),
        ("executor/htif.rs", include_str!("../executor/htif.rs"), 0),
        (
            "executor/native.rs",
            include_str!("../executor/native.rs"),
            0,
        ),
        (
            "executor/placement.rs",
            include_str!("../executor/placement.rs"),
            0,
        ),
        (
            "executor/result.rs",
            include_str!("../executor/result.rs"),
            0,
        ),
        (
            "executor/run_control.rs",
            include_str!("../executor/run_control.rs"),
            0,
        ),
        ("platform/mod.rs", include_str!("../platform/mod.rs"), 0),
        ("platform/board.rs", include_str!("../platform/board.rs"), 0),
        ("platform/bus.rs", include_str!("../platform/bus.rs"), 1),
        (
            "platform/bus/backends.rs",
            include_str!("../platform/bus/backends.rs"),
            0,
        ),
        (
            "platform/bus/config.rs",
            include_str!("../platform/bus/config.rs"),
            0,
        ),
        (
            "platform/bus/interrupts.rs",
            include_str!("../platform/bus/interrupts.rs"),
            0,
        ),
        (
            "platform/bus/routing.rs",
            include_str!("../platform/bus/routing.rs"),
            0,
        ),
        (
            "platform/bus/snapshot.rs",
            include_str!("../platform/bus/snapshot.rs"),
            0,
        ),
        (
            "platform/device.rs",
            include_str!("../platform/device.rs"),
            0,
        ),
        (
            "platform/diagnostics.rs",
            include_str!("../platform/diagnostics.rs"),
            0,
        ),
        ("platform/htif.rs", include_str!("../platform/htif.rs"), 0),
        (
            "platform/ledger.rs",
            include_str!("../platform/ledger.rs"),
            0,
        ),
        (
            "platform/ref_soc_devices.rs",
            include_str!("../platform/ref_soc_devices.rs"),
            0,
        ),
        (
            "platform/region.rs",
            include_str!("../platform/region.rs"),
            0,
        ),
        (
            "platform/virt_devices.rs",
            include_str!("../platform/virt_devices.rs"),
            0,
        ),
    ]
}

#[test]
fn begin_transport_turn_audit_lists_every_executor_product_file() {
    // The audit table names each executor and platform file because
    // `include_str!` cannot read a directory; this keeps the table complete
    // when a file is added.
    let audited: Vec<&str> = guest_turn_window_audit()
        .into_iter()
        .map(|(file, _, _)| file)
        .collect();
    for (subdir, dir) in [
        (
            "executor",
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/executor"),
        ),
        (
            "platform",
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/platform"),
        ),
        (
            "platform/bus",
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/platform/bus"),
        ),
    ] {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            // A subdirectory would hide its files from the flat table below.
            // `fs::metadata` follows symlinks, so a symlinked directory counts too.
            if subdir == "platform"
                && name == "bus"
                && std::fs::metadata(entry.path()).unwrap().is_dir()
            {
                continue;
            }
            assert!(
                !std::fs::metadata(entry.path()).unwrap().is_dir(),
                "src/{subdir}/{name}/ is a directory; extend guest_turn_window_audit and this guard"
            );
            if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let file = format!("{subdir}/{name}");
            assert!(
                audited.contains(&file.as_str()),
                "add {file} to guest_turn_window_audit"
            );
        }
    }
}

#[test]
fn turn_completion_bound_scales_across_sv39_sv48_and_sv57() {
    use crate::isa::{IsaProfile, MaxPagingMode};

    let period = TickPeriod::DEFAULT;
    let delay = Femtoseconds::new(2_000_000);

    let sv39_base = TurnCompletionBound::new_for_isa_with_paging(
        delay,
        period,
        IsaProfile::Rv64ima,
        MaxPagingMode::Sv39,
    )
    .unwrap();
    let sv48_base = TurnCompletionBound::new_for_isa_with_paging(
        delay,
        period,
        IsaProfile::Rv64ima,
        MaxPagingMode::Sv48,
    )
    .unwrap();
    let sv57_base = TurnCompletionBound::new_for_isa_with_paging(
        delay,
        period,
        IsaProfile::Rv64ima,
        MaxPagingMode::Sv57,
    )
    .unwrap();
    assert_eq!(sv39_base.transactions(), 18);
    assert_eq!(sv48_base.transactions(), 21);
    assert_eq!(sv57_base.transactions(), 24);
    assert_eq!(sv48_base.ticks(), 42);
    assert_eq!(sv57_base.ticks(), 48);

    let sv48_rva23 = TurnCompletionBound::new_for_isa_with_paging(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv48,
    )
    .unwrap();
    let sv57_rva23 = TurnCompletionBound::new_for_isa_with_paging(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv57,
    )
    .unwrap();
    assert_eq!(sv48_rva23.transactions(), 37);
    assert_eq!(sv57_rva23.transactions(), 41);

    let rvv_reg = crate::ext::ExtensionRegistry::build_with_paging(
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv57,
        crate::ext::CompositionRoute::Bounded,
        vec![crate::ext::rvv_extension_128()],
    )
    .unwrap();
    let sv48_rvv = TurnCompletionBound::new_for_composition_with_paging(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv48,
        Some(&rvv_reg),
    )
    .unwrap();
    let sv57_rvv = TurnCompletionBound::new_for_composition_with_paging(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv57,
        Some(&rvv_reg),
    )
    .unwrap();
    assert_eq!(sv48_rvv.transactions(), 58);
    assert_eq!(sv57_rvv.transactions(), 62);

    let h_sv39_scalar = TurnCompletionBound::new_for_composition_with_paging_and_hypervisor(
        delay,
        period,
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv39,
        true,
        None,
    )
    .unwrap();
    let h_sv48_rvv = TurnCompletionBound::new_for_composition_with_paging_and_hypervisor(
        delay,
        period,
        IsaProfile::Rva23U64,
        MaxPagingMode::Sv48,
        true,
        Some(&rvv_reg),
    )
    .unwrap();
    let h_sv57_rvv = TurnCompletionBound::new_for_composition_with_paging_and_hypervisor(
        delay,
        period,
        IsaProfile::Rva23U64,
        MaxPagingMode::Sv57,
        true,
        Some(&rvv_reg),
    )
    .unwrap();
    assert_eq!(h_sv39_scalar.transactions(), 133);
    assert_eq!(h_sv48_rvv.transactions(), 202);
    assert_eq!(h_sv57_rvv.transactions(), 258);
}

#[test]
fn uncounted_delay_check_does_not_misclassify_open_turn_bound() {
    use super::test_support::{ScriptedOutcome, SuspendingTarget};

    let target = SuspendingTarget::new();
    target.set_declared_max_delay(1_000_000);
    target.set_elapsed(1_000_000);
    target.set_delay(1_000_000);
    let slot = RamSlot::tlm(
        target.clone(),
        BASE,
        SIZE,
        TickPeriod::DEFAULT,
        false,
        false,
    )
    .unwrap();
    let mut port = ValidatedPhysicalAccess::new(slot.clone());

    slot.begin_transport_turn();
    for _ in 0..MAX_GUEST_TRANSACTIONS_PER_TURN {
        let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
        port.access(request).unwrap();
    }

    target.set_delay(0);
    target.set_data_outcome(ScriptedOutcome::Status(BlockingResponseStatus::Incomplete));
    let request = PhysicalRequest::data_read(BASE, PhysicalWidth::Word).unwrap();
    let error = port.access(request).unwrap_err();
    let message = error.to_string();
    assert!(
        matches!(error, PhysicalAccessError::Protocol(_)),
        "expected protocol error for TLM_INCOMPLETE_RESPONSE, got: {error:?}"
    );
    assert!(
        message.contains("TLM_INCOMPLETE_RESPONSE"),
        "expected TLM_INCOMPLETE_RESPONSE in diagnostic: {message}"
    );
    assert_eq!(
        message.matches("conservative completion bound").count(),
        1,
        "turn-bound detail must appear exactly once, got: {message}"
    );
    assert!(
        slot.charge_device_delay(BASE, Femtoseconds::ZERO, false)
            .is_ok(),
        "an uncounted delay check must not blame the access for an already-exceeded turn bound"
    );
    assert_eq!(
        slot.take_transport_turn_delay().ticks,
        MAX_GUEST_TRANSACTIONS_PER_TURN + 1
    );
}
