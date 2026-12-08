//! The validated non-atomic boundary and its compatibility aliases.

use super::*;

/// The validated transport-neutral physical-access interface.
pub trait PhysicalAccess {
    /// Validates and submits one complete non-atomic request.
    fn access(&mut self, request: PhysicalRequest<'_>) -> PhysicalAccessResult;
}

/// Validation boundary around an untrusted physical backend.
///
/// The wrapper checks malformed request payloads and the complete non-wrapping
/// span before invoking the backend.  It then checks response identity,
/// completion kind, and exact read length.  It performs exactly one backend
/// call and has no retry path, including for unknown completion.
#[derive(Debug)]
pub struct ValidatedPhysicalAccess<B> {
    backend: B,
}

impl<B> ValidatedPhysicalAccess<B> {
    /// Wraps a backend in the T1 validation boundary.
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

impl<B: PhysicalBackend> ValidatedPhysicalAccess<B> {
    /// Convenience method equivalent to the [`PhysicalAccess`] trait method.
    pub fn access(&mut self, request: PhysicalRequest<'_>) -> PhysicalAccessResult {
        <Self as PhysicalAccess>::access(self, request)
    }

    /// Submits one request through the validated boundary.
    pub fn transact(&mut self, request: PhysicalRequest<'_>) -> PhysicalAccessResult {
        self.access(request)
    }
}

/// Atomic envelopes reuse the one validated port object.
///
/// When the wrapped backend is also an [`AtomicBackend`], the port validates
/// and submits atomic envelopes through the same validation boundary the
/// standalone [`ValidatedAtomicAccess`] applies — borrowed here so both
/// categories share one port instance (dev-plan §7.2).  A backend without
/// atomic capability simply never satisfies this impl and cannot be connected
/// as a Hart data port.
impl<B: AtomicBackend> AtomicAccess for ValidatedPhysicalAccess<B> {
    fn access_atomic(&mut self, request: AtomicRequest<'_>) -> AtomicAccessResult {
        ValidatedAtomicAccess::new(&mut self.backend).access_atomic(request)
    }
}

impl<B: PhysicalBackend> PhysicalAccess for ValidatedPhysicalAccess<B> {
    fn access(&mut self, request: PhysicalRequest<'_>) -> PhysicalAccessResult {
        request.validate().map_err(PhysicalAccessError::Protocol)?;

        let descriptor = request.descriptor();
        if !request.span().is_non_wrapping() {
            return Err(PhysicalAccessError::TargetRejected(
                PhysicalTargetRejection::new(
                    descriptor,
                    PhysicalTargetRejectionReason::RangeOverflow,
                    format!(
                        "physical span starting at {:#018x} with width {} wraps the address space",
                        descriptor.paddr,
                        descriptor.width.bytes()
                    ),
                ),
            ));
        }

        let response = match self.backend.transact(&request) {
            Ok(response) => response,
            Err(PhysicalBackendError::Target { reason, context }) => {
                return Err(PhysicalAccessError::TargetRejected(
                    PhysicalTargetRejection::new(descriptor, reason, context),
                ));
            }
            Err(PhysicalBackendError::Host { context }) => {
                return Err(PhysicalAccessError::BackendFailure(
                    PhysicalBackendFailure {
                        request: descriptor,
                        context,
                    },
                ));
            }
            Err(PhysicalBackendError::Protocol { context }) => {
                return Err(PhysicalAccessError::Protocol(
                    PhysicalProtocolError::BackendProtocol { context },
                ));
            }
            Err(PhysicalBackendError::Unknown { context }) => {
                return Err(PhysicalAccessError::UnknownCompletion(
                    PhysicalUnknownCompletion {
                        request: descriptor,
                        context,
                    },
                ));
            }
        };

        validate_response(&request, response)
    }
}

fn validate_response(
    request: &PhysicalRequest<'_>,
    response: PhysicalResponse,
) -> PhysicalAccessResult {
    let expected_binding = request.descriptor();
    if response.binding() != expected_binding {
        return Err(PhysicalAccessError::Protocol(
            PhysicalProtocolError::ResponseBindingMismatch {
                expected: expected_binding,
                actual: response.binding(),
            },
        ));
    }

    let completion = response.completion();
    let expected_completion = match request.category() {
        PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => PhysicalCompletionKind::Read,
        PhysicalAccessKind::DataWrite => PhysicalCompletionKind::WriteAcknowledgement,
    };
    if completion.kind() != expected_completion {
        return Err(PhysicalAccessError::Protocol(
            PhysicalProtocolError::ResponseCompletionMismatch {
                expected: expected_completion,
                actual: completion.kind(),
            },
        ));
    }

    if let PhysicalResponseCompletion::Read(bytes) = completion {
        if bytes.supplied_len() != bytes.reported_len() {
            return Err(PhysicalAccessError::Protocol(
                PhysicalProtocolError::ResponsePayloadLengthMismatch {
                    reported: bytes.reported_len(),
                    supplied: bytes.supplied_len(),
                },
            ));
        }

        let expected_len = request.width().bytes();
        if bytes.reported_len() != expected_len {
            return Err(PhysicalAccessError::Protocol(
                PhysicalProtocolError::ResponseLengthMismatch {
                    expected: expected_len,
                    actual: bytes.reported_len(),
                },
            ));
        }
        // Widths are limited to eight bytes, so an exact length always has an
        // inline slice.  Retain an explicit invariant check rather than
        // allowing a malformed future representation to become success.
        if bytes.as_slice().is_none() {
            return Err(PhysicalAccessError::Protocol(
                PhysicalProtocolError::Invariant {
                    context: "exact response length has no inline byte representation".into(),
                },
            ));
        }
    }

    Ok(response)
}

// Compatibility-oriented aliases keep the semantic vocabulary easy to find
// without creating a second interface or changing any existing public API.
/// Short alias for [`PhysicalWidth`].
pub type AccessWidth = PhysicalWidth;
/// Short alias for [`PhysicalAccessKind`].
pub type AccessCategory = PhysicalAccessKind;
/// Short alias for [`PhysicalAccessKind`].
pub type PhysicalRequestKind = PhysicalAccessKind;
/// Short alias for [`PhysicalResponseBytes`].
pub type RawPhysicalBytes = PhysicalResponseBytes;
/// Short alias for [`PhysicalResponseCompletion`].
pub type PhysicalCompletion = PhysicalResponseCompletion;
/// Short alias for [`ValidatedPhysicalAccess`].
pub type PhysicalAccessPort<B> = ValidatedPhysicalAccess<B>;
