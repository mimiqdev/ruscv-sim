//! Physical response vocabulary: raw bytes, completions, target rejections
//! and the typed backend and access errors.

use super::*;
use std::fmt;

use thiserror::Error;

/// Fixed-size raw response bytes.
///
/// A conforming response reports exactly 1, 2, 4, or 8 bytes.  The reported
/// length is kept separately from the eight-byte inline prefix so a fake or
/// transport adapter can be tested with a short or long response without a
/// heap-backed buffer.  A long response is rejected by the validated port
/// before its prefix can be observed as success.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PhysicalResponseBytes {
    bytes: [u8; MAX_PHYSICAL_ACCESS_BYTES],
    /// Number of bytes supplied to the constructor, retained separately from
    /// the untrusted backend-reported length.
    supplied_len: usize,
    /// Length claimed by the backend response metadata.
    reported_len: usize,
}

impl PhysicalResponseBytes {
    /// Copies response bytes into the inline response representation.
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::with_reported_len(bytes, bytes.len())
    }

    /// Creates response bytes with an explicitly reported length.
    ///
    /// Only the first eight bytes are stored.  Both the supplied slice length
    /// and `reported_len` are retained; the validated port rejects a response
    /// that claims a padded or truncated length.  `reported_len` may be greater
    /// than eight solely to model a malformed long response; such a response
    /// can never be accepted by [`ValidatedPhysicalAccess`].
    pub fn with_reported_len(bytes: &[u8], reported_len: usize) -> Self {
        let mut stored = [0; MAX_PHYSICAL_ACCESS_BYTES];
        let copy_len = bytes.len().min(MAX_PHYSICAL_ACCESS_BYTES);
        stored[..copy_len].copy_from_slice(&bytes[..copy_len]);
        Self {
            bytes: stored,
            supplied_len: bytes.len(),
            reported_len,
        }
    }

    /// Returns the number of bytes supplied to the constructor.
    pub const fn supplied_len(self) -> usize {
        self.supplied_len
    }

    /// Returns the backend-reported byte length.
    pub const fn reported_len(self) -> usize {
        self.reported_len
    }

    /// Returns the exact bytes when supplied and reported lengths agree and
    /// fit inline storage.
    ///
    /// The validated success path always has a `Some` result.  `None` marks a
    /// deliberately malformed or over-sized response.
    pub fn as_slice(&self) -> Option<&[u8]> {
        (self.supplied_len == self.reported_len && self.reported_len <= MAX_PHYSICAL_ACCESS_BYTES)
            .then(|| &self.bytes[..self.reported_len])
    }

    /// Returns the stored prefix for diagnostics of a malformed response.
    pub fn stored_prefix(&self) -> &[u8] {
        &self.bytes[..self.reported_len.min(MAX_PHYSICAL_ACCESS_BYTES)]
    }
}

impl fmt::Debug for PhysicalResponseBytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PhysicalResponseBytes")
            .field("bytes", &self.stored_prefix())
            .field("supplied_len", &self.supplied_len)
            .field("reported_len", &self.reported_len)
            .finish()
    }
}

/// Completion kind carried by a physical response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PhysicalCompletionKind {
    /// A raw-byte read/fetch completion.
    Read,
    /// A write completion with no invented read value.
    WriteAcknowledgement,
}

/// Untrusted backend completion body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalResponseCompletion {
    /// Raw bytes returned by a fetch or data read.
    Read(PhysicalResponseBytes),
    /// Complete data-write acknowledgement.
    WriteAcknowledgement,
}

impl PhysicalResponseCompletion {
    /// Returns the completion kind without interpreting any raw bytes.
    pub const fn kind(self) -> PhysicalCompletionKind {
        match self {
            Self::Read(_) => PhysicalCompletionKind::Read,
            Self::WriteAcknowledgement => PhysicalCompletionKind::WriteAcknowledgement,
        }
    }
}

/// A backend response carrying an explicit request binding.
///
/// Backends may construct this with [`Self::new`], but the value is untrusted
/// until [`ValidatedPhysicalAccess`] checks its binding, completion kind, and
/// exact read length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalResponse {
    binding: PhysicalRequestDescriptor,
    completion: PhysicalResponseCompletion,
}

impl PhysicalResponse {
    /// Creates an untrusted response for a descriptor and completion body.
    pub const fn new(
        binding: PhysicalRequestDescriptor,
        completion: PhysicalResponseCompletion,
    ) -> Self {
        Self {
            binding,
            completion,
        }
    }

    /// Creates a read/fetch response bound to a request.
    ///
    /// Length is intentionally not checked here: this constructor is also the
    /// test/backend seam for proving that the validated port rejects short and
    /// long responses.
    pub fn read_for(request: &PhysicalRequest<'_>, bytes: &[u8]) -> Self {
        Self::new(
            request.descriptor(),
            PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(bytes)),
        )
    }

    /// Creates a write acknowledgement bound to a request.
    pub const fn write_ack_for(request: &PhysicalRequest<'_>) -> Self {
        Self::new(
            request.descriptor(),
            PhysicalResponseCompletion::WriteAcknowledgement,
        )
    }

    /// Returns the response's request binding.
    pub const fn binding(&self) -> PhysicalRequestDescriptor {
        self.binding
    }

    /// Returns the untrusted completion body.
    pub const fn completion(&self) -> PhysicalResponseCompletion {
        self.completion
    }

    /// Returns validated raw bytes when this response body is a read.
    pub fn read_bytes(&self) -> Option<&[u8]> {
        match &self.completion {
            PhysicalResponseCompletion::Read(bytes) => bytes.as_slice(),
            PhysicalResponseCompletion::WriteAcknowledgement => None,
        }
    }

    /// Returns whether this response body is a write acknowledgement.
    pub const fn is_write_acknowledgement(&self) -> bool {
        matches!(
            self.completion,
            PhysicalResponseCompletion::WriteAcknowledgement
        )
    }
}

/// Reasons a valid request may be refused by a physical target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PhysicalTargetRejectionReason {
    /// The complete address span wraps past `u64::MAX`.
    RangeOverflow,
    /// No target accepts the complete physical span.
    Unmapped,
    /// The target denies this otherwise valid request.
    PermissionDenied,
    /// The target does not support this valid width.
    UnsupportedWidth,
    /// The target does not support this valid category.
    UnsupportedCategory,
    /// The target reported a bus or device access failure.
    TargetError,
}

/// A guest-visible physical target rejection with preserved request context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalTargetRejection {
    /// Address/width/category identity of the rejected request.
    pub request: PhysicalRequestDescriptor,
    /// Complete span, retained even when its end overflows.
    pub span: PhysicalSpan,
    /// Typed target rejection reason.
    pub reason: PhysicalTargetRejectionReason,
    /// Target-specific diagnostic context.
    pub context: String,
}

impl PhysicalTargetRejection {
    /// Creates a target rejection while retaining the request identity and span.
    pub fn new(
        request: PhysicalRequestDescriptor,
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

impl fmt::Display for PhysicalTargetRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "target rejected {:?} at {:#018x} ({} bytes): {}",
            self.request.category,
            self.request.paddr,
            self.request.width.bytes(),
            self.context
        )
    }
}

impl std::error::Error for PhysicalTargetRejection {}

/// A host/backend failure for a valid physical request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalBackendFailure {
    /// Request being serviced when the host/backend failed.
    pub request: PhysicalRequestDescriptor,
    /// Typed diagnostic context.
    pub context: String,
}

impl fmt::Display for PhysicalBackendFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "backend failure: {}", self.context)
    }
}

impl std::error::Error for PhysicalBackendFailure {}

/// An unresolved backend completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalUnknownCompletion {
    /// Request whose effects cannot be established.
    pub request: PhysicalRequestDescriptor,
    /// Typed diagnostic context.
    pub context: String,
}

impl fmt::Display for PhysicalUnknownCompletion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown completion: {}", self.context)
    }
}

impl std::error::Error for PhysicalUnknownCompletion {}

/// Result categories a backend may return before response validation.
///
/// `Target` is the only guest-visible failure category.  `Host`, `Protocol`,
/// and `Unknown` remain simulator-side failures and are never reclassified by
/// the validated port from diagnostic text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysicalBackendError {
    /// The target rejected a valid request.
    Target {
        /// Typed rejection reason.
        reason: PhysicalTargetRejectionReason,
        /// Target-specific context.
        context: String,
    },
    /// A host/backend resource prevented completion.
    Host {
        /// Host/backend diagnostic context.
        context: String,
    },
    /// The backend explicitly detected a protocol violation.
    Protocol {
        /// Protocol diagnostic context.
        context: String,
    },
    /// The backend cannot establish whether effects occurred.
    Unknown {
        /// Unknown-completion diagnostic context.
        context: String,
    },
}

impl PhysicalBackendError {
    /// Creates a typed target rejection result.
    pub fn target(reason: PhysicalTargetRejectionReason, context: impl Into<String>) -> Self {
        Self::Target {
            reason,
            context: context.into(),
        }
    }

    /// Creates a typed host/backend failure result.
    pub fn host(context: impl Into<String>) -> Self {
        Self::Host {
            context: context.into(),
        }
    }

    /// Creates a typed backend protocol failure result.
    pub fn protocol(context: impl Into<String>) -> Self {
        Self::Protocol {
            context: context.into(),
        }
    }

    /// Creates a typed unknown-completion result.
    pub fn unknown(context: impl Into<String>) -> Self {
        Self::Unknown {
            context: context.into(),
        }
    }
}

/// Final error taxonomy returned by a validated physical access.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PhysicalAccessError {
    /// A valid request was rejected by its physical target.
    #[error("{0}")]
    TargetRejected(PhysicalTargetRejection),
    /// The host/backend could not complete a valid request.
    #[error("{0}")]
    BackendFailure(PhysicalBackendFailure),
    /// Request or response protocol/invariant validation failed.
    #[error("{0}")]
    Protocol(PhysicalProtocolError),
    /// Completion effects cannot be established; no retry is implied.
    #[error("{0}")]
    UnknownCompletion(PhysicalUnknownCompletion),
}

/// Result returned by a physical-access boundary.
pub type PhysicalAccessResult = Result<PhysicalResponse, PhysicalAccessError>;

/// Result a raw backend supplies to the validated boundary.
pub type PhysicalBackendResult = Result<PhysicalResponse, PhysicalBackendError>;
