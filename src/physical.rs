//! Transport-neutral physical-access vocabulary: the A7 non-atomic seam and
//! the A8 atomic operation envelope.
//!
//! This module describes one complete fetch, data read, or data write using a
//! physical address, an explicit byte width, and raw bytes.  Since A8 T1 it
//! also carries the atomic operation envelope vocabulary of dev-plan §5.2 M1:
//! one indivisible target-visible event per AMO (RMW), load-reserved, or
//! store-conditional, consistent with ADR-0002 §§4–6.  It still does not
//! provide a native address map, adapt [`crate::memory::MemoryInterface`],
//! interpret integer or floating-point values, or map faults to Hart traps.
//!
//! The atomic envelope is a separate request/response family, structurally
//! distinct from [`PhysicalRequest`]/[`PhysicalResponse`]: a fetch, read, or
//! write pair can never represent an AMO or store-conditional, because the
//! Hart-supplied pure transform, the operand bytes, the optional reservation
//! context, the old-value result, and the conditional status exist only on
//! [`AtomicRequest`]/[`AtomicResponse`].  The transform is produced only by
//! the single Hart-owned AMO arithmetic module ([`crate::hart_amods`]); native
//! physical backends apply it opaquely and implement no ISA semantics.  The
//! blocking TLM adapter instead carries the transform's [`AmoKind`] tag, and
//! the target applies the encoded operation under the 2026-11-04 ADR-0002
//! amendment; neither route sends a function pointer across the transport.
//!
//! [`ValidatedPhysicalAccess`] is the small validation boundary the native
//! target adapters sit behind, and [`ValidatedAtomicAccess`] is its atomic
//! envelope counterpart used since A8 T2.  A backend reports typed target,
//! host, protocol, or unknown-completion results; the boundary validates the
//! request before the backend is called and validates every response before
//! returning success.
//! Valid requests and responses use fixed-size storage (at most eight bytes),
//! so the boundary itself does not add a heap allocation to an ordinary step.
//! Error context is owned only on failure paths.

mod access;
mod atomic;
mod atomic_access;
mod backend;
mod request;
mod response;

pub use access::*;
pub use atomic::*;
pub use atomic_access::*;
pub use backend::*;
pub use request::*;
pub use response::*;
