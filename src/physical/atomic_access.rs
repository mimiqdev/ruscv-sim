//! The atomic backend seam and the validated atomic boundary.

use super::*;

/// The untrusted transport/backend seam for an atomic envelope.
///
/// Implementations execute the single target-visible transaction and report
/// raw old bytes, snapshots, conditional status, and typed failure categories
/// only. For StoreConditional, they must validate the complete store span and
/// target atomic capability before returning conditional Failure for absent
/// or uncovered Hart reservation context. A valid supported target returns
/// Failure without reading/writing guest bytes or committing bookkeeping; an
/// unsupported/denied target reports a target rejection instead. They must
/// never report Success without reservation context. These target checks are
/// not Hart/MMU/PMP checks. Backends do not implement ISA arithmetic,
/// interpret the transform, enter traps, or retry. A backend is not certified
/// merely by implementing this trait; callers must place it behind
/// [`ValidatedAtomicAccess`] to obtain envelope/response validation.
pub trait AtomicBackend {
    /// Services one complete envelope without retaining the borrowed request.
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult;
}

/// The validated transport-neutral atomic envelope interface.
pub trait AtomicAccess {
    /// Validates and submits one complete atomic envelope.
    fn access_atomic(&mut self, request: AtomicRequest<'_>) -> AtomicAccessResult;
}

/// The validated Hart data port: ordinary accesses and atomic envelopes over
/// one shared port object (dev-plan §7.2).
///
/// The Hart's single data port serves ordinary fetches' data sibling — loads
/// and stores — through [`PhysicalAccess`] and AMO/LR/SC through
/// [`AtomicAccess`].  Both categories travel one port handle, so the
/// raw/atomic path locks exactly one port for the complete operation; there
/// is no second port, RAM, or lock domain for atomics.
///
/// This trait is implemented automatically for every port that implements
/// both supertraits, including [`ValidatedPhysicalAccess`] over an
/// [`AtomicBackend`].
pub trait PhysicalDataAccess: PhysicalAccess + AtomicAccess {}

impl<T: PhysicalAccess + AtomicAccess> PhysicalDataAccess for T {}

impl<B: AtomicBackend + ?Sized> AtomicBackend for &mut B {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        (**self).transact_atomic(request)
    }
}

/// Validation boundary around an untrusted atomic backend.
///
/// The wrapper checks envelope widths (4/8 only), kind/payload rules, and the
/// complete non-wrapping span before invoking the backend exactly once.  It
/// then checks response identity, completion kind, exact old-byte length, and
/// snapshot presence.  It has no retry path, including for unknown
/// completion: an unknown atomic completion is terminal.
#[derive(Debug)]
pub struct ValidatedAtomicAccess<B> {
    backend: B,
}

impl<B> ValidatedAtomicAccess<B> {
    /// Wraps an atomic backend in the T1 validation boundary.
    pub const fn new(backend: B) -> Self {
        Self { backend }
    }

    /// Borrows the wrapped backend for inspection or adapter-specific setup.
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutably borrows the wrapped backend.
    pub const fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Unwraps the backend.
    pub fn into_backend(self) -> B {
        self.backend
    }
}

impl<B: AtomicBackend> ValidatedAtomicAccess<B> {
    /// Convenience method equivalent to the [`AtomicAccess`] trait method.
    pub fn access_atomic(&mut self, request: AtomicRequest<'_>) -> AtomicAccessResult {
        <Self as AtomicAccess>::access_atomic(self, request)
    }

    /// Submits one envelope through the validated boundary.
    pub fn transact_atomic(&mut self, request: AtomicRequest<'_>) -> AtomicAccessResult {
        self.access_atomic(request)
    }
}

impl<B: AtomicBackend> AtomicAccess for ValidatedAtomicAccess<B> {
    fn access_atomic(&mut self, request: AtomicRequest<'_>) -> AtomicAccessResult {
        request.validate().map_err(AtomicAccessError::Protocol)?;

        let descriptor = request.descriptor();
        if !request.span().is_non_wrapping() {
            return Err(AtomicAccessError::TargetRejected(
                AtomicTargetRejection::new(
                    descriptor,
                    PhysicalTargetRejectionReason::RangeOverflow,
                    format!(
                        "atomic span starting at {:#018x} with width {} wraps the address space",
                        descriptor.paddr,
                        descriptor.width.bytes()
                    ),
                ),
            ));
        }

        let response = match self.backend.transact_atomic(&request) {
            Ok(response) => response,
            Err(PhysicalBackendError::Target { reason, context }) => {
                return Err(AtomicAccessError::TargetRejected(
                    AtomicTargetRejection::new(descriptor, reason, context),
                ));
            }
            Err(PhysicalBackendError::Host { context }) => {
                return Err(AtomicAccessError::BackendFailure(AtomicBackendFailure {
                    request: descriptor,
                    context,
                }));
            }
            Err(PhysicalBackendError::Protocol { context }) => {
                return Err(AtomicAccessError::Protocol(
                    AtomicProtocolError::BackendProtocol { context },
                ));
            }
            Err(PhysicalBackendError::Unknown { context }) => {
                return Err(AtomicAccessError::UnknownCompletion(
                    AtomicUnknownCompletion {
                        request: descriptor,
                        context,
                    },
                ));
            }
        };

        validate_atomic_response(&request, response)
    }
}

/// Why a reported store-conditional success is inadmissible for this request,
/// or `None` when the completion is admissible.
///
/// A store-conditional may report [`ConditionalStatus::Success`] only when the
/// Hart supplied a reservation context and the request's span lies inside the
/// reserved span (dev-plan §5.2 M1, §5.4).  Anything else is a protocol failure of
/// the envelope rather than a completion: the Hart keeps its reservation and,
/// on the blocking route, the adapter must not close its write-suspension gate
/// (direct-memory D7).
pub(crate) fn store_conditional_success_rejection(
    request: &AtomicRequest<'_>,
) -> Option<AtomicProtocolError> {
    let Some(reservation) = request.reservation() else {
        return Some(AtomicProtocolError::ConditionalSuccessWithoutReservation);
    };
    let requested = request.span();
    let covered = reservation.reserved.paddr <= requested.paddr
        && requested
            .checked_end_inclusive()
            .zip(reservation.reserved.checked_end_inclusive())
            .is_some_and(|(requested_end, reserved_end)| requested_end <= reserved_end);
    (!covered).then_some(AtomicProtocolError::ConditionalSuccessOutsideReservation {
        reserved: reservation.reserved,
        requested,
    })
}

fn validate_atomic_response(
    request: &AtomicRequest<'_>,
    response: AtomicResponse,
) -> AtomicAccessResult {
    let expected_binding = request.descriptor();
    if response.binding() != expected_binding {
        return Err(AtomicAccessError::Protocol(
            AtomicProtocolError::ResponseBindingMismatch {
                expected: expected_binding,
                actual: response.binding(),
            },
        ));
    }

    let completion = response.completion();
    let expected_kind = request.kind();
    if completion.kind() != expected_kind {
        return Err(AtomicAccessError::Protocol(
            AtomicProtocolError::ResponseCompletionMismatch {
                expected: expected_kind,
                actual: completion.kind(),
            },
        ));
    }
    if matches!(
        completion,
        AtomicResponseCompletion::StoreConditional(ConditionalStatus::Success)
    ) {
        if let Some(error) = store_conditional_success_rejection(request) {
            return Err(AtomicAccessError::Protocol(error));
        }
    }

    match completion {
        AtomicResponseCompletion::Rmw(bytes)
        | AtomicResponseCompletion::LoadReserved {
            old_bytes: bytes, ..
        } => {
            validate_atomic_old_bytes(request, bytes)?;
        }
        AtomicResponseCompletion::StoreConditional(_) => {}
    }

    if let AtomicResponseCompletion::LoadReserved { snapshot, .. } = completion {
        if snapshot.is_empty() {
            return Err(AtomicAccessError::Protocol(
                AtomicProtocolError::EmptySnapshot,
            ));
        }
    }

    Ok(response)
}

fn validate_atomic_old_bytes(
    request: &AtomicRequest<'_>,
    bytes: PhysicalResponseBytes,
) -> Result<(), AtomicAccessError> {
    if bytes.supplied_len() != bytes.reported_len() {
        return Err(AtomicAccessError::Protocol(
            AtomicProtocolError::ResponsePayloadLengthMismatch {
                reported: bytes.reported_len(),
                supplied: bytes.supplied_len(),
            },
        ));
    }

    let expected_len = request.width().bytes();
    if bytes.reported_len() != expected_len {
        return Err(AtomicAccessError::Protocol(
            AtomicProtocolError::ResponseLengthMismatch {
                expected: expected_len,
                actual: bytes.reported_len(),
            },
        ));
    }
    // Widths are limited to eight bytes, so an exact length always has an
    // inline slice.  Retain an explicit invariant check rather than allowing
    // a malformed future representation to become success.
    if bytes.as_slice().is_none() {
        return Err(AtomicAccessError::Protocol(
            AtomicProtocolError::Invariant {
                context: "exact atomic response length has no inline byte representation".into(),
            },
        ));
    }
    Ok(())
}
