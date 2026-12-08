//! Physical request vocabulary: widths, access kinds, descriptors and the
//! validated non-atomic request.

use super::*;

use thiserror::Error;

/// The largest non-atomic physical transfer width in the A7 contract.
pub const MAX_PHYSICAL_ACCESS_BYTES: usize = 8;

/// Explicit byte widths accepted by the non-atomic physical contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PhysicalWidth {
    /// One byte.
    Byte = 1,
    /// Two bytes.
    Halfword = 2,
    /// Four bytes.
    Word = 4,
    /// Eight bytes.
    Doubleword = 8,
}

impl PhysicalWidth {
    /// Returns the number of bytes in this width.
    pub const fn bytes(self) -> usize {
        self as usize
    }

    /// Converts an external byte count into a contract width.
    ///
    /// Zero and every width other than 1, 2, 4, or 8 are malformed request
    /// input.  A backend's refusal of one of these valid widths is instead a
    /// [`PhysicalTargetRejectionReason::UnsupportedWidth`].
    pub fn from_bytes(bytes: usize) -> Result<Self, PhysicalProtocolError> {
        match bytes {
            0 => Err(PhysicalProtocolError::ZeroWidth),
            1 => Ok(Self::Byte),
            2 => Ok(Self::Halfword),
            4 => Ok(Self::Word),
            8 => Ok(Self::Doubleword),
            requested => Err(PhysicalProtocolError::InvalidWidth { requested }),
        }
    }
}

impl TryFrom<usize> for PhysicalWidth {
    type Error = PhysicalProtocolError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        Self::from_bytes(value)
    }
}

impl TryFrom<u8> for PhysicalWidth {
    type Error = PhysicalProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_bytes(value as usize)
    }
}

/// Access categories carried by a non-atomic physical request.
///
/// AMO/LR/SC operation envelopes are never represented by these ordinary
/// categories: the atomic category lives on the separate
/// [`AtomicRequest`] family, and an ordinary read/write pair must not be
/// used to emulate an atomic operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PhysicalAccessKind {
    /// Instruction bytes requested by the Hart.
    Fetch,
    /// Raw bytes loaded by an ordinary integer or floating-point operation.
    DataRead,
    /// Raw bytes stored by an ordinary integer or floating-point operation.
    DataWrite,
}

/// A valid request identity used to bind a response to its request.
///
/// This descriptor intentionally excludes the write payload.  The payload is
/// part of request validation and is observed by the backend, while address,
/// width, and category are the response-binding identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhysicalRequestDescriptor {
    /// 64-bit physical start address.
    pub paddr: u64,
    /// Explicit transfer width.
    pub width: PhysicalWidth,
    /// Fetch/read/write category.
    pub category: PhysicalAccessKind,
}

impl PhysicalRequestDescriptor {
    /// Creates a request descriptor from already-typed request fields.
    pub const fn new(paddr: u64, width: PhysicalWidth, category: PhysicalAccessKind) -> Self {
        Self {
            paddr,
            width,
            category,
        }
    }

    /// Returns the contiguous physical span represented by this descriptor.
    pub const fn span(self) -> PhysicalSpan {
        PhysicalSpan {
            paddr: self.paddr,
            width: self.width,
        }
    }
}

/// One contiguous physical byte span.
///
/// The span is retained even when its end would wrap.  Calling
/// [`Self::checked_end_inclusive`] distinguishes that target rejection from a
/// malformed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhysicalSpan {
    /// 64-bit physical start address.
    pub paddr: u64,
    /// Number of bytes in the span.
    pub width: PhysicalWidth,
}

impl PhysicalSpan {
    /// Returns the last physical address when the span does not wrap.
    pub const fn checked_end_inclusive(self) -> Option<u64> {
        self.paddr.checked_add((self.width.bytes() - 1) as u64)
    }

    /// Returns whether this span is representable without wrapping.
    pub const fn is_non_wrapping(self) -> bool {
        self.checked_end_inclusive().is_some()
    }
}

/// Typed protocol/invariant failures at the request or response boundary.
///
/// These errors are never inferred from an error string.  A malformed request
/// is rejected before a backend call; a malformed backend response is rejected
/// before an `Ok` result can escape the validated port.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PhysicalProtocolError {
    /// A zero-byte request is not a valid physical transaction.
    #[error("physical access width must be nonzero")]
    ZeroWidth,
    /// A request width other than 1, 2, 4, or 8 bytes was supplied.
    #[error("unsupported physical access width {requested}; expected 1, 2, 4, or 8")]
    InvalidWidth {
        /// The malformed external width.
        requested: usize,
    },
    /// A write did not carry exactly the selected width of bytes.
    #[error("{category:?} write payload has length {actual}, expected {expected} bytes")]
    PayloadLength {
        /// The request category carrying the malformed payload.
        category: PhysicalAccessKind,
        /// Required payload length.
        expected: usize,
        /// Supplied payload length.
        actual: usize,
    },
    /// A fetch or read carried a write payload.
    #[error("{category:?} request unexpectedly carried {actual} payload bytes")]
    UnexpectedPayload {
        /// The category that cannot carry a payload.
        category: PhysicalAccessKind,
        /// Supplied payload length.
        actual: usize,
    },
    /// A backend response was bound to a different address, width, or category.
    #[error("physical response binding does not match its request")]
    ResponseBindingMismatch {
        /// Identity requested by the caller.
        expected: PhysicalRequestDescriptor,
        /// Identity returned by the backend.
        actual: PhysicalRequestDescriptor,
    },
    /// The backend's supplied response bytes do not match its reported length.
    #[error("physical response supplied {supplied} bytes but reported {reported} bytes")]
    ResponsePayloadLengthMismatch {
        /// Length reported by the backend response metadata.
        reported: usize,
        /// Length actually supplied to the response constructor.
        supplied: usize,
    },
    /// A read/fetch response did not contain exactly the requested bytes.
    #[error("physical response has {actual} bytes, expected {expected}")]
    ResponseLengthMismatch {
        /// Requested width.
        expected: usize,
        /// Reported response length.
        actual: usize,
    },
    /// The response completion kind contradicts the request category.
    #[error("physical response completion {actual:?} contradicts {expected:?} request")]
    ResponseCompletionMismatch {
        /// Completion kind required by the request.
        expected: PhysicalCompletionKind,
        /// Completion kind returned by the backend.
        actual: PhysicalCompletionKind,
    },
    /// The backend explicitly reported a protocol violation.
    #[error("backend reported a physical protocol failure: {context}")]
    BackendProtocol {
        /// Typed backend diagnostic context.
        context: String,
    },
    /// A validated-port invariant failed while accepting a response.
    #[error("physical access invariant failure: {context}")]
    Invariant {
        /// Diagnostic context for the invariant failure.
        context: String,
    },
}

/// A validated, borrowed non-atomic physical request.
///
/// The constructors enforce category/payload rules and retain the write bytes
/// by reference.  In particular, constructing a write does not copy its
/// payload and does not allocate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRequest<'a> {
    descriptor: PhysicalRequestDescriptor,
    write_payload: Option<&'a [u8]>,
}

impl<'a> PhysicalRequest<'a> {
    /// Creates a request with an explicit category and typed width.
    pub fn new(
        category: PhysicalAccessKind,
        paddr: u64,
        width: PhysicalWidth,
        write_payload: Option<&'a [u8]>,
    ) -> Result<Self, PhysicalProtocolError> {
        let request = Self {
            descriptor: PhysicalRequestDescriptor::new(paddr, width, category),
            write_payload,
        };
        request.validate()?;
        Ok(request)
    }

    /// Creates a request from an external byte count.
    ///
    /// This is the checked boundary for raw width values.  Invalid widths are
    /// protocol failures, while a valid-width target refusal is represented by
    /// [`PhysicalAccessError::TargetRejected`].
    pub fn from_parts(
        category: PhysicalAccessKind,
        paddr: u64,
        width: usize,
        write_payload: Option<&'a [u8]>,
    ) -> Result<Self, PhysicalProtocolError> {
        Self::new(
            category,
            paddr,
            PhysicalWidth::from_bytes(width)?,
            write_payload,
        )
    }

    /// Creates an instruction-fetch request.
    pub fn fetch(paddr: u64, width: PhysicalWidth) -> Result<Self, PhysicalProtocolError> {
        Self::new(PhysicalAccessKind::Fetch, paddr, width, None)
    }

    /// Creates an ordinary data-read request.
    pub fn data_read(paddr: u64, width: PhysicalWidth) -> Result<Self, PhysicalProtocolError> {
        Self::new(PhysicalAccessKind::DataRead, paddr, width, None)
    }

    /// Alias for [`Self::data_read`].
    pub fn read(paddr: u64, width: PhysicalWidth) -> Result<Self, PhysicalProtocolError> {
        Self::data_read(paddr, width)
    }

    /// Creates an ordinary data-write request with an exact byte payload.
    pub fn data_write(
        paddr: u64,
        width: PhysicalWidth,
        payload: &'a [u8],
    ) -> Result<Self, PhysicalProtocolError> {
        Self::new(PhysicalAccessKind::DataWrite, paddr, width, Some(payload))
    }

    /// Alias for [`Self::data_write`].
    pub fn write(
        paddr: u64,
        width: PhysicalWidth,
        payload: &'a [u8],
    ) -> Result<Self, PhysicalProtocolError> {
        Self::data_write(paddr, width, payload)
    }

    /// Returns the physical start address.
    pub const fn paddr(&self) -> u64 {
        self.descriptor.paddr
    }

    /// Returns the explicit transfer width.
    pub const fn width(&self) -> PhysicalWidth {
        self.descriptor.width
    }

    /// Returns the request category.
    pub const fn category(&self) -> PhysicalAccessKind {
        self.descriptor.category
    }

    /// Returns the address/width/category identity used for response binding.
    pub const fn descriptor(&self) -> PhysicalRequestDescriptor {
        self.descriptor
    }

    /// Returns the request's contiguous physical span.
    pub const fn span(&self) -> PhysicalSpan {
        self.descriptor.span()
    }

    /// Returns the exact write payload, or `None` for fetch/read requests.
    pub const fn write_payload(&self) -> Option<&'a [u8]> {
        self.write_payload
    }

    /// Alias for [`Self::write_payload`].
    pub const fn payload(&self) -> Option<&'a [u8]> {
        self.write_payload()
    }

    /// Rechecks request invariants without checking target address routing.
    ///
    /// A non-wrapping physical span is deliberately not part of this method:
    /// range overflow is a target rejection and is checked by the validated
    /// port immediately before backend dispatch.
    pub fn validate(&self) -> Result<(), PhysicalProtocolError> {
        match (self.category(), self.write_payload) {
            (PhysicalAccessKind::DataWrite, Some(payload)) => {
                let expected = self.width().bytes();
                if payload.len() != expected {
                    return Err(PhysicalProtocolError::PayloadLength {
                        category: self.category(),
                        expected,
                        actual: payload.len(),
                    });
                }
            }
            (PhysicalAccessKind::DataWrite, None) => {
                return Err(PhysicalProtocolError::PayloadLength {
                    category: self.category(),
                    expected: self.width().bytes(),
                    actual: 0,
                });
            }
            (category, Some(payload)) => {
                return Err(PhysicalProtocolError::UnexpectedPayload {
                    category,
                    actual: payload.len(),
                });
            }
            (_, None) => {}
        }
        Ok(())
    }
}
