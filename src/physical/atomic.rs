//! A8 atomic operation envelope vocabulary: widths, AMO kinds and transforms,
//! requests, responses and their errors.

use super::*;
use std::fmt;

use thiserror::Error;

// -------------------------------------------------------------------------
// A8 T1: the atomic operation envelope vocabulary (dev-plan §5.2 M1).
//
// One indivisible target-visible event per AMO/LR/SC, extending this port
// with the atomic category required by ADR-0002 §§4–6.  The vocabulary is
// target-free: it defines the request kinds, the Hart-supplied pure
// transform representation, operand/result bytes, conditional status,
// validation, and response binding.  Backends execute the critical section
// and apply the Hart transform opaquely; they implement no ISA semantics.
// -------------------------------------------------------------------------

/// Maximum inline bytes of a committed-write bookkeeping snapshot.
///
/// A snapshot describes the covered blocks of at most an eight-byte span, so
/// a bounded inline representation keeps the envelope allocation-free.  The
/// bytes are opaque outside the backend that produced them; every bookkeeping
/// form must preserve exact reserved-span overlap semantics (dev-plan §5.2
/// M1), so a standalone coarse counter is not a valid snapshot.
pub const MAX_COMMITTED_WRITE_SNAPSHOT_BYTES: usize = 64;

/// Envelope result widths accepted by the atomic vocabulary.
///
/// Atomic widths are 4 or 8 bytes only (dev-plan §5.2 M1).  Byte and halfword
/// envelopes are malformed request input rejected before any backend call,
/// never target refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AmoWidth {
    /// Four-byte (W) envelope.
    Word = 4,
    /// Eight-byte (D) envelope.
    Doubleword = 8,
}

impl AmoWidth {
    /// Returns the number of bytes in this width.
    pub const fn bytes(self) -> usize {
        self as usize
    }

    /// Returns the equivalent physical transfer width.
    pub const fn physical_width(self) -> PhysicalWidth {
        match self {
            Self::Word => PhysicalWidth::Word,
            Self::Doubleword => PhysicalWidth::Doubleword,
        }
    }

    /// Returns the envelope width for a physical width, or `None` when the
    /// physical width is not an atomic width (1, 2, or anything but 4/8).
    pub const fn from_physical_width(width: PhysicalWidth) -> Option<Self> {
        match width {
            PhysicalWidth::Word => Some(Self::Word),
            PhysicalWidth::Doubleword => Some(Self::Doubleword),
            PhysicalWidth::Byte | PhysicalWidth::Halfword => None,
        }
    }
}

/// Data identity of one Hart AMO operation, carried by a transform and a
/// blocking atomic extension.
///
/// This is the transport-visible operation tag, not the arithmetic.  The
/// Hart-owned arithmetic module maps it back to its operation table; the
/// physical backend never implements or names ISA semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AmoKind {
    /// AMOADD: wrapping addition.
    Add,
    /// AMOSWAP: operand replaces the old span.
    Swap,
    /// AMOXOR: bitwise exclusive or.
    BitXor,
    /// AMOOR: bitwise or.
    BitOr,
    /// AMOAND: bitwise and.
    BitAnd,
    /// AMOMIN: signed minimum.
    Min,
    /// AMOMAX: signed maximum.
    Max,
    /// AMOMINU: unsigned minimum.
    Minu,
    /// AMOMAXU: unsigned maximum.
    Maxu,
}

impl AmoKind {
    /// Returns the encoded operation tag as a stable small integer.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Decodes a stable operation tag, or `None` for an unknown value.
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Add,
            1 => Self::Swap,
            2 => Self::BitXor,
            3 => Self::BitOr,
            4 => Self::BitAnd,
            5 => Self::Min,
            6 => Self::Max,
            7 => Self::Minu,
            8 => Self::Maxu,
            _ => return None,
        })
    }
}

/// The Hart-supplied pure RMW transform carried by an envelope (dev-plan
/// §5.2 M1).
///
/// A plain function pointer over raw span bytes: the arguments are the old
/// span bytes and the operand bytes, both exactly the envelope width and in
/// physical/guest memory byte order; the returned buffer's first
/// `width.bytes()` bytes are the new span content, and the trailing bytes are
/// zero and ignored for narrower spans.  The produced functions are total and
/// never panic, so a backend can call one inside its critical section.
pub type PureAmoTransform =
    fn(old_bytes: &[u8], operand_bytes: &[u8]) -> [u8; MAX_PHYSICAL_ACCESS_BYTES];

/// One pure RMW transform produced by the Hart-owned AMO arithmetic module.
///
/// Instances are constructed only inside this crate by
/// [`crate::hart_amods::transform`]; callers elsewhere obtain transforms from
/// that module and apply them opaquely.  This keeps the AMO arithmetic in
/// exactly one Hart-owned implementation, identically for every backend.
#[derive(Debug, Clone, Copy)]
pub struct AmoTransform {
    operation: Option<AmoKind>,
    width: AmoWidth,
    apply: PureAmoTransform,
}

impl AmoTransform {
    /// In-crate constructor for a transform without an encoded operation
    /// identity.  Native backends apply the transform opaquely, so they do
    /// not need the operation; an adapter that must carry the operation as
    /// data uses [`Self::with_operation`] instead.
    #[cfg(test)]
    pub(crate) const fn new(width: AmoWidth, apply: PureAmoTransform) -> Self {
        Self {
            operation: None,
            width,
            apply,
        }
    }

    /// In-crate constructor carrying the Hart-owned operation identity as
    /// data.  This is the form the blocking adapter encodes; the function
    /// pointer itself never crosses the transport.
    pub(crate) const fn with_operation(
        operation: AmoKind,
        width: AmoWidth,
        apply: PureAmoTransform,
    ) -> Self {
        Self {
            operation: Some(operation),
            width,
            apply,
        }
    }

    /// Returns the encoded operation identity, when the producer supplied
    /// one.
    ///
    /// Crate-internal: transport adapters read the identity to build the
    /// blocking-extension payload. Contract D2 requires that no public
    /// signature of a pre-existing type changes for this milestone.
    pub(crate) const fn operation(self) -> Option<AmoKind> {
        self.operation
    }

    /// Returns the encoded W/D result width of this transform.
    pub const fn width(self) -> AmoWidth {
        self.width
    }

    /// Applies the pure transform to old and operand span bytes.
    pub fn apply(self, old_bytes: &[u8], operand_bytes: &[u8]) -> [u8; MAX_PHYSICAL_ACCESS_BYTES] {
        (self.apply)(old_bytes, operand_bytes)
    }
}

/// A backend-owned committed-write bookkeeping snapshot (dev-plan §5.2 M1,
/// §5.4).
///
/// A load-reserved envelope returns the domain's committed-write version
/// snapshot of the covered blocks; a store-conditional envelope echoes it so
/// the backend can re-check exact reserved-span overlap inside its one
/// critical section.  The bytes are opaque to the Hart and to the vocabulary:
/// the producing backend defines their interpretation.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CommittedWriteSnapshot {
    bytes: [u8; MAX_COMMITTED_WRITE_SNAPSHOT_BYTES],
    len: usize,
}

impl CommittedWriteSnapshot {
    /// Copies snapshot bytes into the inline snapshot representation.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AtomicProtocolError> {
        if bytes.len() > MAX_COMMITTED_WRITE_SNAPSHOT_BYTES {
            return Err(AtomicProtocolError::SnapshotTooLong {
                requested: bytes.len(),
                max: MAX_COMMITTED_WRITE_SNAPSHOT_BYTES,
            });
        }
        let mut stored = [0; MAX_COMMITTED_WRITE_SNAPSHOT_BYTES];
        stored[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            bytes: stored,
            len: bytes.len(),
        })
    }

    /// Returns the number of snapshot bytes.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns whether the snapshot carries no bytes.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the opaque snapshot bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl fmt::Debug for CommittedWriteSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommittedWriteSnapshot")
            .field("bytes", &self.as_bytes())
            .finish()
    }
}

/// Atomic request kinds carried by an atomic operation envelope.
///
/// Each kind is one indivisible target-visible event; none of them can be
/// composed from the ordinary [`PhysicalAccessKind`] categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtomicAccessKind {
    /// One read-transform-write (AMO) critical-section event returning the
    /// exact old bytes.
    Rmw,
    /// One load-reserved read that also returns the committed-write snapshot
    /// of the covered blocks.
    LoadReserved,
    /// One conditional store whose single write happens only on conditional
    /// success inside the backend's critical section.
    StoreConditional,
}

/// Informational `aq`/`rl` ordering bits carried by an atomic envelope.
///
/// All four combinations are legal encodings (dev-plan §5.3); in this
/// single-Hart in-order profile they impose no additional ordering effect and
/// are excluded from the response-binding identity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct AtomicOrdering {
    /// Acquire bit.
    pub aq: bool,
    /// Release bit.
    pub rl: bool,
}

/// A valid atomic request identity used to bind an atomic response to its
/// request.
///
/// Like [`PhysicalRequestDescriptor`], the binding identity excludes
/// payloads, the transform, the reservation context, and the informational
/// ordering bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AtomicRequestDescriptor {
    /// 64-bit physical start address.
    pub paddr: u64,
    /// Explicit transfer width (4 or 8 bytes only).
    pub width: PhysicalWidth,
    /// RMW/load-reserved/store-conditional kind.
    pub kind: AtomicAccessKind,
}

impl AtomicRequestDescriptor {
    /// Creates an atomic request descriptor from already-typed fields.
    pub const fn new(paddr: u64, width: PhysicalWidth, kind: AtomicAccessKind) -> Self {
        Self { paddr, width, kind }
    }

    /// Returns the contiguous physical span represented by this descriptor.
    pub const fn span(self) -> PhysicalSpan {
        PhysicalSpan {
            paddr: self.paddr,
            width: self.width,
        }
    }
}

/// Conditional outcome of a store-conditional envelope (dev-plan §5.2 M1).
///
/// [`ConditionalStatus::Success`] means the backend performed the single
/// write inside its critical section; [`ConditionalStatus::Failure`] means no
/// write occurred.  Both are complete, successful envelope transactions: a
/// conditional failure is never a target rejection or an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConditionalStatus {
    /// The single conditional write committed.
    Success,
    /// No write occurred; the Hart writes its own `rd = 1` failure value.
    Failure,
}

/// The Hart reservation context carried by a store-conditional envelope
/// (dev-plan §5.2 M1, §5.4).
///
/// A store-conditional envelope may carry no reservation context. The target
/// must still validate the requested store span and its atomic capability
/// before returning conditional failure for absent or uncovered reservation
/// context. When a context is present and covers the request, the snapshot
/// re-check and write are the backend's, inside its one critical section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AtomicReservationContext {
    /// Exact reserved byte span (port-issued paddr + width) recorded at the
    /// load-reserved.
    pub reserved: PhysicalSpan,
    /// The LR-time committed-write snapshot, echoed verbatim.
    pub snapshot: CommittedWriteSnapshot,
}

/// Typed protocol/invariant failures at the atomic request or response
/// boundary.
///
/// These errors are never inferred from an error string.  A malformed atomic
/// envelope is rejected before a backend call; a malformed atomic response is
/// rejected before an `Ok` result can escape the validated boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AtomicProtocolError {
    /// An atomic envelope width other than 4 or 8 bytes was supplied.
    #[error("atomic envelope width must be 4 or 8 bytes, got {requested}")]
    UnsupportedAtomicWidth {
        /// The malformed requested width in bytes.
        requested: usize,
    },
    /// An RMW operand or store-conditional payload had the wrong length.
    #[error("{kind:?} envelope payload has length {actual}, expected {expected} bytes")]
    PayloadLength {
        /// The envelope kind carrying the malformed payload.
        kind: AtomicAccessKind,
        /// Required payload length.
        expected: usize,
        /// Supplied payload length.
        actual: usize,
    },
    /// An RMW envelope was missing its Hart-supplied transform.
    #[error("RMW envelope is missing its Hart-supplied transform")]
    MissingTransform,
    /// The transform's encoded width did not match the envelope width.
    #[error("Hart transform width is {actual} bytes but the envelope width is {expected} bytes")]
    TransformWidthMismatch {
        /// Required transform width in bytes.
        expected: usize,
        /// Supplied transform width in bytes.
        actual: usize,
    },
    /// The backend reported conditional success for an SC without Hart
    /// reservation context.
    #[error("store-conditional succeeded without Hart reservation context")]
    ConditionalSuccessWithoutReservation,
    /// The backend reported conditional success for an SC outside the Hart's
    /// reserved byte span.
    #[error("store-conditional succeeded for span {requested:?} outside reservation {reserved:?}")]
    ConditionalSuccessOutsideReservation {
        /// Hart's reserved span.
        reserved: PhysicalSpan,
        /// Requested SC span.
        requested: PhysicalSpan,
    },
    /// A reservation context or LR response carried an empty snapshot.
    #[error("committed-write snapshot is empty; it cannot describe any covered block")]
    EmptySnapshot,
    /// The reserved byte span of a reservation context wraps the address space.
    #[error("reserved span {reserved:?} wraps the address space")]
    ReservationSpanOverflow {
        /// The wrapping reserved span.
        reserved: PhysicalSpan,
    },
    /// Legacy protocol diagnosis for a caller that requires reservation-span
    /// containment. The standard atomic envelope accepts this as a valid SC
    /// request and asks the target to return conditional failure.
    #[error("envelope span {requested:?} is not contained in the reserved span {reserved:?}")]
    ReservationSpanMismatch {
        /// The reserved span carried by the context.
        reserved: PhysicalSpan,
        /// The requested envelope span.
        requested: PhysicalSpan,
    },
    /// Snapshot bytes exceeded the inline representation.
    #[error("committed-write snapshot needs {requested} bytes, at most {max} are carried inline")]
    SnapshotTooLong {
        /// Requested snapshot length.
        requested: usize,
        /// Inline capacity.
        max: usize,
    },
    /// A backend response was bound to a different address, width, or kind.
    #[error("atomic response binding does not match its request")]
    ResponseBindingMismatch {
        /// Identity requested by the caller.
        expected: AtomicRequestDescriptor,
        /// Identity returned by the backend.
        actual: AtomicRequestDescriptor,
    },
    /// The response completion kind contradicts the request kind.
    #[error("atomic response completion {actual:?} contradicts {expected:?} request")]
    ResponseCompletionMismatch {
        /// Completion kind required by the request.
        expected: AtomicAccessKind,
        /// Completion kind returned by the backend.
        actual: AtomicAccessKind,
    },
    /// The backend's supplied response bytes do not match its reported length.
    #[error("atomic response supplied {supplied} bytes but reported {reported} bytes")]
    ResponsePayloadLengthMismatch {
        /// Length reported by the backend response metadata.
        reported: usize,
        /// Length actually supplied to the response constructor.
        supplied: usize,
    },
    /// An RMW/LR response did not contain exactly the requested bytes.
    #[error("atomic response has {actual} bytes, expected {expected}")]
    ResponseLengthMismatch {
        /// Requested width.
        expected: usize,
        /// Reported response length.
        actual: usize,
    },
    /// The backend explicitly reported a protocol violation.
    #[error("backend reported an atomic protocol failure: {context}")]
    BackendProtocol {
        /// Typed backend diagnostic context.
        context: String,
    },
    /// A validated-boundary invariant failed while accepting a response.
    #[error("atomic envelope invariant failure: {context}")]
    Invariant {
        /// Diagnostic context for the invariant failure.
        context: String,
    },
}

/// A valid, borrowed atomic operation envelope request (dev-plan §5.2 M1).
///
/// The constructors enforce the kind/payload rules and retain borrowed bytes
/// by reference, so constructing an envelope does not allocate. A conforming
/// request is one indivisible event: an RMW carries the operand and the
/// Hart-supplied transform; a load-reserved carries nothing extra; a
/// store-conditional carries the write payload and optional Hart reservation
/// context. No field or constructor can express an AMO/SC through the
/// ordinary [`PhysicalRequest`] categories.
///
/// An envelope may also carry the crate-private page-table-update marker set
/// by a translation's A/D update: such an envelope is a walk-private
/// reservation, never the Hart's architectural one, so the blocking adapter
/// lets it change neither direction of its write-suspension gate
/// (direct-memory D7).
#[derive(Debug, Clone, Copy)]
pub struct AtomicRequest<'a> {
    descriptor: AtomicRequestDescriptor,
    ordering: AtomicOrdering,
    operand: Option<&'a [u8]>,
    transform: Option<AmoTransform>,
    store_payload: Option<&'a [u8]>,
    reservation: Option<AtomicReservationContext>,
    page_table_update: bool,
}

impl<'a> AtomicRequest<'a> {
    /// Creates an RMW envelope carrying the operand bytes and the
    /// Hart-supplied pure transform.
    pub fn rmw(
        paddr: u64,
        width: PhysicalWidth,
        ordering: AtomicOrdering,
        operand: &'a [u8],
        transform: AmoTransform,
    ) -> Result<Self, AtomicProtocolError> {
        let request = Self {
            descriptor: AtomicRequestDescriptor::new(paddr, width, AtomicAccessKind::Rmw),
            ordering,
            operand: Some(operand),
            transform: Some(transform),
            store_payload: None,
            reservation: None,
            page_table_update: false,
        };
        request.validate()?;
        Ok(request)
    }

    /// Creates a load-reserved envelope: one atomic-category read that
    /// returns the old bytes and the committed-write snapshot.
    pub fn load_reserved(
        paddr: u64,
        width: PhysicalWidth,
        ordering: AtomicOrdering,
    ) -> Result<Self, AtomicProtocolError> {
        let request = Self {
            descriptor: AtomicRequestDescriptor::new(paddr, width, AtomicAccessKind::LoadReserved),
            ordering,
            operand: None,
            transform: None,
            store_payload: None,
            reservation: None,
            page_table_update: false,
        };
        request.validate()?;
        Ok(request)
    }

    /// Creates the existing store-conditional envelope carrying the write
    /// payload and optional Hart reservation context. `None` represents no
    /// reservation; an uncovered context is also permitted so the target can
    /// validate access and capability before reporting conditional failure.
    pub fn store_conditional(
        paddr: u64,
        width: PhysicalWidth,
        ordering: AtomicOrdering,
        payload: &'a [u8],
        reservation: impl Into<Option<AtomicReservationContext>>,
    ) -> Result<Self, AtomicProtocolError> {
        let request = Self {
            descriptor: AtomicRequestDescriptor::new(
                paddr,
                width,
                AtomicAccessKind::StoreConditional,
            ),
            ordering,
            operand: None,
            transform: None,
            store_payload: Some(payload),
            reservation: reservation.into(),
            page_table_update: false,
        };
        request.validate()?;
        Ok(request)
    }

    /// Marks this envelope as one leg of a translation A/D update
    /// (direct-memory D7).
    ///
    /// A translation's A/D update is the walk's own load-reserved/store-
    /// conditional pair: it creates no Hart reservation, so it must neither
    /// open nor close the blocking adapter's write-suspension gate.  The
    /// marker is crate-private because no Hart, ISA, MMU or DM code that issues
    /// a guest envelope can set it.
    pub(crate) fn with_page_table_update(self) -> Self {
        Self {
            page_table_update: true,
            ..self
        }
    }

    /// True when this envelope is one leg of a translation A/D update rather
    /// than a Hart architected atomic (direct-memory D7).
    pub(crate) const fn is_page_table_update(&self) -> bool {
        self.page_table_update
    }

    /// Returns the physical start address.
    pub const fn paddr(&self) -> u64 {
        self.descriptor.paddr
    }

    /// Returns the explicit transfer width (4 or 8 bytes only).
    pub const fn width(&self) -> PhysicalWidth {
        self.descriptor.width
    }

    /// Returns the envelope kind.
    pub const fn kind(&self) -> AtomicAccessKind {
        self.descriptor.kind
    }

    /// Returns the informational `aq`/`rl` ordering bits.
    pub const fn ordering(&self) -> AtomicOrdering {
        self.ordering
    }

    /// Returns the address/width/kind identity used for response binding.
    pub const fn descriptor(&self) -> AtomicRequestDescriptor {
        self.descriptor
    }

    /// Returns the request's contiguous physical span.
    pub const fn span(&self) -> PhysicalSpan {
        self.descriptor.span()
    }

    /// Returns the exact RMW operand bytes, or `None` for other kinds.
    pub const fn operand_bytes(&self) -> Option<&'a [u8]> {
        self.operand
    }

    /// Returns the Hart-supplied pure transform, or `None` for other kinds.
    pub const fn transform(&self) -> Option<AmoTransform> {
        self.transform
    }

    /// Returns the exact store-conditional write payload, or `None` for other
    /// kinds.
    pub const fn store_payload(&self) -> Option<&'a [u8]> {
        self.store_payload
    }

    /// Returns the optional Hart reservation context (`None` for an
    /// unreserved SC and for other envelope kinds).
    pub const fn reservation(&self) -> Option<AtomicReservationContext> {
        self.reservation
    }

    /// Rechecks envelope invariants without checking target address routing.
    ///
    /// A non-wrapping envelope span is deliberately not part of this method:
    /// range overflow of the requested span is a target rejection and is
    /// checked by the validated boundary immediately before backend dispatch.
    pub fn validate(&self) -> Result<(), AtomicProtocolError> {
        let width_bytes = self.descriptor.width.bytes();
        let expected_width = AmoWidth::from_physical_width(self.descriptor.width).ok_or(
            AtomicProtocolError::UnsupportedAtomicWidth {
                requested: width_bytes,
            },
        )?;
        match self.descriptor.kind {
            AtomicAccessKind::Rmw => {
                let operand = self.operand.ok_or(AtomicProtocolError::PayloadLength {
                    kind: self.descriptor.kind,
                    expected: width_bytes,
                    actual: 0,
                })?;
                if operand.len() != width_bytes {
                    return Err(AtomicProtocolError::PayloadLength {
                        kind: self.descriptor.kind,
                        expected: width_bytes,
                        actual: operand.len(),
                    });
                }
                let transform = self
                    .transform
                    .ok_or(AtomicProtocolError::MissingTransform)?;
                if transform.width() != expected_width {
                    return Err(AtomicProtocolError::TransformWidthMismatch {
                        expected: width_bytes,
                        actual: transform.width().bytes(),
                    });
                }
            }
            AtomicAccessKind::LoadReserved => {}
            AtomicAccessKind::StoreConditional => {
                let payload = self
                    .store_payload
                    .ok_or(AtomicProtocolError::PayloadLength {
                        kind: self.descriptor.kind,
                        expected: width_bytes,
                        actual: 0,
                    })?;
                if payload.len() != width_bytes {
                    return Err(AtomicProtocolError::PayloadLength {
                        kind: self.descriptor.kind,
                        expected: width_bytes,
                        actual: payload.len(),
                    });
                }
                if let Some(reservation) = self.reservation {
                    if reservation.snapshot.is_empty() {
                        return Err(AtomicProtocolError::EmptySnapshot);
                    }
                    if AmoWidth::from_physical_width(reservation.reserved.width).is_none() {
                        return Err(AtomicProtocolError::UnsupportedAtomicWidth {
                            requested: reservation.reserved.width.bytes(),
                        });
                    }
                    if reservation.reserved.checked_end_inclusive().is_none() {
                        return Err(AtomicProtocolError::ReservationSpanOverflow {
                            reserved: reservation.reserved,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// Untrusted backend completion body for an atomic envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicResponseCompletion {
    /// RMW completion: the exact pre-transform span bytes; the transformed
    /// bytes were written in the same critical section.
    Rmw(PhysicalResponseBytes),
    /// Load-reserved completion: the old span bytes plus the committed-write
    /// snapshot of the covered blocks.
    LoadReserved {
        /// The exact old span bytes.
        old_bytes: PhysicalResponseBytes,
        /// The committed-write snapshot at LR time.
        snapshot: CommittedWriteSnapshot,
    },
    /// Conditional store-conditional completion.
    StoreConditional(ConditionalStatus),
}

impl AtomicResponseCompletion {
    /// Returns the completion kind without interpreting any raw bytes.
    pub const fn kind(self) -> AtomicAccessKind {
        match self {
            Self::Rmw(_) => AtomicAccessKind::Rmw,
            Self::LoadReserved { .. } => AtomicAccessKind::LoadReserved,
            Self::StoreConditional(_) => AtomicAccessKind::StoreConditional,
        }
    }
}

/// A backend response carrying an explicit atomic request binding.
///
/// Backends may construct this with [`Self::new`], but the value is untrusted
/// until [`ValidatedAtomicAccess`] checks its binding, completion kind, exact
/// old-byte length, and snapshot presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicResponse {
    binding: AtomicRequestDescriptor,
    completion: AtomicResponseCompletion,
}

impl AtomicResponse {
    /// Creates an untrusted response for an atomic descriptor and completion
    /// body.
    pub const fn new(
        binding: AtomicRequestDescriptor,
        completion: AtomicResponseCompletion,
    ) -> Self {
        Self {
            binding,
            completion,
        }
    }

    /// Creates an RMW response bound to a request, carrying the exact old
    /// span bytes.
    pub fn rmw_for(request: &AtomicRequest<'_>, old_bytes: &[u8]) -> Self {
        Self::new(
            request.descriptor(),
            AtomicResponseCompletion::Rmw(PhysicalResponseBytes::from_slice(old_bytes)),
        )
    }

    /// Creates a load-reserved response bound to a request.
    pub fn load_reserved_for(
        request: &AtomicRequest<'_>,
        old_bytes: &[u8],
        snapshot: CommittedWriteSnapshot,
    ) -> Self {
        Self::new(
            request.descriptor(),
            AtomicResponseCompletion::LoadReserved {
                old_bytes: PhysicalResponseBytes::from_slice(old_bytes),
                snapshot,
            },
        )
    }

    /// Creates a conditional store-conditional response bound to a request.
    pub const fn store_conditional_for(
        request: &AtomicRequest<'_>,
        status: ConditionalStatus,
    ) -> Self {
        Self::new(
            request.descriptor(),
            AtomicResponseCompletion::StoreConditional(status),
        )
    }

    /// Returns the response's request binding.
    pub const fn binding(&self) -> AtomicRequestDescriptor {
        self.binding
    }

    /// Returns the untrusted completion body.
    pub const fn completion(&self) -> AtomicResponseCompletion {
        self.completion
    }

    /// Returns validated old span bytes for RMW and load-reserved
    /// completions, or `None` for a conditional completion.
    pub fn old_bytes(&self) -> Option<&[u8]> {
        match &self.completion {
            AtomicResponseCompletion::Rmw(bytes) => bytes.as_slice(),
            AtomicResponseCompletion::LoadReserved { old_bytes, .. } => old_bytes.as_slice(),
            AtomicResponseCompletion::StoreConditional(_) => None,
        }
    }

    /// Returns the committed-write snapshot of a load-reserved completion.
    pub const fn snapshot(&self) -> Option<CommittedWriteSnapshot> {
        match self.completion {
            AtomicResponseCompletion::LoadReserved { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    /// Returns the conditional status of a store-conditional completion.
    pub const fn conditional_status(&self) -> Option<ConditionalStatus> {
        match self.completion {
            AtomicResponseCompletion::StoreConditional(status) => Some(status),
            _ => None,
        }
    }
}

/// A guest-visible physical target rejection of an atomic envelope with
/// preserved request context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicTargetRejection {
    /// Address/width/kind identity of the rejected envelope.
    pub request: AtomicRequestDescriptor,
    /// Complete span, retained even when its end overflows.
    pub span: PhysicalSpan,
    /// Typed target rejection reason.
    pub reason: PhysicalTargetRejectionReason,
    /// Target-specific diagnostic context.
    pub context: String,
}

impl AtomicTargetRejection {
    /// Creates an atomic target rejection while retaining the request
    /// identity and span.
    pub fn new(
        request: AtomicRequestDescriptor,
        reason: PhysicalTargetRejectionReason,
        context: impl Into<String>,
    ) -> Self {
        Self {
            span: request.span(),
            request,
            reason,
            context: context.into(),
        }
    }
}

impl fmt::Display for AtomicTargetRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "target rejected atomic {:?} at {:#018x} ({} bytes): {}",
            self.request.kind,
            self.request.paddr,
            self.request.width.bytes(),
            self.context
        )
    }
}

impl std::error::Error for AtomicTargetRejection {}

/// A host/backend failure while servicing a valid atomic envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicBackendFailure {
    /// Envelope being serviced when the host/backend failed.
    pub request: AtomicRequestDescriptor,
    /// Typed diagnostic context.
    pub context: String,
}

impl fmt::Display for AtomicBackendFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "atomic backend failure: {}", self.context)
    }
}

impl std::error::Error for AtomicBackendFailure {}

/// An unresolved atomic envelope completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicUnknownCompletion {
    /// Envelope whose effects cannot be established.
    pub request: AtomicRequestDescriptor,
    /// Typed diagnostic context.
    pub context: String,
}

impl fmt::Display for AtomicUnknownCompletion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown atomic completion: {}", self.context)
    }
}

impl std::error::Error for AtomicUnknownCompletion {}

/// Final error taxonomy returned by a validated atomic envelope access.
///
/// The categories deliberately reuse the A7 physical taxonomy (dev-plan §5.7)
/// without weakening it: only [`AtomicAccessError::TargetRejected`] is
/// guest-visible; host, protocol, and unknown completions remain
/// simulator-side failures and are never reclassified from diagnostic text.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AtomicAccessError {
    /// A valid envelope was rejected by its physical target.
    #[error("{0}")]
    TargetRejected(AtomicTargetRejection),
    /// The host/backend could not complete a valid envelope.
    #[error("{0}")]
    BackendFailure(AtomicBackendFailure),
    /// Envelope or response protocol/invariant validation failed.
    #[error("{0}")]
    Protocol(AtomicProtocolError),
    /// Completion effects cannot be established; no retry is implied.
    #[error("{0}")]
    UnknownCompletion(AtomicUnknownCompletion),
}

/// Result returned by a validated atomic envelope boundary.
pub type AtomicAccessResult = Result<AtomicResponse, AtomicAccessError>;

/// Result an atomic backend supplies to the validated boundary.
pub type AtomicBackendResult = Result<AtomicResponse, PhysicalBackendError>;
