//! Untrusted backend seams and the native backends: the shared native
//! adapter and the RAM backend.

use super::*;
use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};
use std::fmt;
use std::sync::{Arc, Mutex};

/// The untrusted transport/backend seam for a non-atomic request.
///
/// Implementations report raw bytes and typed failure categories only.  They do
/// not sign/zero extend loads, interpret FP values, enter traps, or implement
/// atomic operations.  A backend is not certified merely by implementing this
/// trait; callers must place it behind [`ValidatedPhysicalAccess`] to obtain
/// request/response validation.
pub trait PhysicalBackend {
    /// Services one complete request without retaining the borrowed request.
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult;
}

impl<B: PhysicalBackend + ?Sized> PhysicalBackend for &mut B {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        (**self).transact(request)
    }
}

/// A native target implementation used by a shared-lock adapter.
///
/// The target owns routing and raw-byte effects; the shared adapter below owns
/// the outer synchronization boundary.  A target implementation is still only
/// a backend and must be placed behind [`ValidatedPhysicalAccess`] before it is
/// advertised as a validated physical port.
pub trait NativePhysicalTarget {
    /// Services one complete native request without retaining the borrow.
    fn transact_native(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult;
}

/// A native target that can execute one atomic operation envelope
/// (dev-plan §5.2 M1).
///
/// The target owns routing and the single locked critical section per
/// envelope; the shared adapter owns the outer synchronization boundary
/// exactly as for [`NativePhysicalTarget`].  A target that cannot provide
/// the envelope rejects it before any mutation, and poisoned
/// synchronization is a host/backend failure, never a target rejection.
/// Targets implement no ISA semantics: an RMW applies the request's
/// Hart-supplied [`AmoTransform`] opaquely.
pub trait NativeAtomicTarget {
    /// Services one complete atomic envelope without retaining the borrow.
    fn transact_native_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult;
}

/// A native backend view over one shared target instance.
///
/// This wrapper stores an `Arc<Mutex<T>>`, not a snapshot.  A legacy typed view
/// and a raw native view can therefore be constructed from the same target and
/// observe each other's committed bytes/device effects immediately.  Poisoned
/// synchronization is a host/backend failure and never a target rejection.
#[derive(Debug)]
pub struct SharedNativeBackend<T> {
    target: Arc<Mutex<T>>,
}

impl<T> SharedNativeBackend<T> {
    /// Creates a native backend view over an existing target instance.
    pub const fn new(target: Arc<Mutex<T>>) -> Self {
        Self { target }
    }

    /// Borrows the exact shared target handle.
    pub const fn target(&self) -> &Arc<Mutex<T>> {
        &self.target
    }

    /// Consumes the view and returns the shared target handle.
    pub fn into_target(self) -> Arc<Mutex<T>> {
        self.target
    }
}

impl<T: NativePhysicalTarget> PhysicalBackend for SharedNativeBackend<T> {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        let mut target = self
            .target
            .lock()
            .map_err(|_| PhysicalBackendError::host("native target lock poisoned"))?;
        target.transact_native(request)
    }
}

impl<T: NativeAtomicTarget> AtomicBackend for SharedNativeBackend<T> {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        let mut target = self
            .target
            .lock()
            .map_err(|_| PhysicalBackendError::host("native target lock poisoned"))?;
        target.transact_native_atomic(request)
    }
}

/// Shared-lock raw backend for the native [`crate::platform::SystemBus`].
///
/// The alias is intentionally a view over the caller-supplied bus.  It does
/// not copy RAM, UART state, or the HTIF callback.
pub type NativeSystemBusBackend = SharedNativeBackend<crate::platform::SystemBus>;

/// Descriptive compatibility alias for [`NativeSystemBusBackend`].
pub type SystemBusPhysicalBackend = NativeSystemBusBackend;

/// Native raw backend for one shared [`SimpleMemory`] RAM object.
///
/// Unlike the legacy typed `MemoryInterface`, this target transfers one
/// contiguous raw span and does not apply architectural alignment or integer
/// extension.  The physical port remains responsible for request validation;
/// this backend repeats the request/span checks so a direct backend call cannot
/// wrap or partially write.
pub struct NativeRamBackend {
    memory: Arc<Mutex<SimpleMemory>>,
    ram_base: u64,
    ram_size: usize,
}

impl fmt::Debug for NativeRamBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeRamBackend")
            .field("ram_base", &self.ram_base)
            .field("ram_size", &self.ram_size)
            .finish_non_exhaustive()
    }
}

impl NativeRamBackend {
    /// Creates a raw RAM backend over an existing RAM/locking domain.
    pub const fn new(memory: Arc<Mutex<SimpleMemory>>, ram_base: u64, ram_size: usize) -> Self {
        Self {
            memory,
            ram_base,
            ram_size,
        }
    }

    /// Borrows the exact shared RAM handle.
    pub const fn memory(&self) -> &Arc<Mutex<SimpleMemory>> {
        &self.memory
    }

    /// Returns the physical RAM base used by this adapter.
    pub const fn ram_base(&self) -> u64 {
        self.ram_base
    }

    /// Returns the configured physical RAM span.
    pub const fn ram_size(&self) -> usize {
        self.ram_size
    }

    /// Consumes the adapter and returns the exact shared RAM handle.
    pub fn into_memory(self) -> Arc<Mutex<SimpleMemory>> {
        self.memory
    }
}

impl NativePhysicalTarget for NativeRamBackend {
    fn transact_native(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        request
            .validate()
            .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

        let descriptor = request.descriptor();
        if !request.span().is_non_wrapping() {
            return Err(PhysicalBackendError::Target {
                reason: PhysicalTargetRejectionReason::RangeOverflow,
                context: format!(
                    "physical span starting at {:#018x} with width {} wraps the address space",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            });
        }
        if !crate::memory::contains_range(
            self.ram_base,
            self.ram_size,
            descriptor.paddr,
            descriptor.width.bytes(),
        ) {
            return Err(PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                format!(
                    "RAM does not contain the complete span at {:#018x} ({} bytes)",
                    descriptor.paddr,
                    descriptor.width.bytes()
                ),
            ));
        }

        let offset = descriptor.paddr.checked_sub(self.ram_base).ok_or_else(|| {
            PhysicalBackendError::target(
                PhysicalTargetRejectionReason::Unmapped,
                "RAM address is below its configured base",
            )
        })?;
        let mut memory = self
            .memory
            .lock()
            .map_err(|_| PhysicalBackendError::host("RAM lock poisoned"))?;

        match descriptor.category {
            PhysicalAccessKind::Fetch | PhysicalAccessKind::DataRead => {
                let mut bytes = [0; MAX_PHYSICAL_ACCESS_BYTES];
                memory
                    .read_bytes_into(offset, &mut bytes[..descriptor.width.bytes()])
                    .map_err(map_native_memory_error)?;
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::Read(PhysicalResponseBytes::from_slice(
                        &bytes[..descriptor.width.bytes()],
                    )),
                ))
            }
            PhysicalAccessKind::DataWrite => {
                let payload = request.write_payload().ok_or_else(|| {
                    PhysicalBackendError::protocol(
                        "validated native RAM write was missing its payload",
                    )
                })?;
                memory
                    .write_bytes(offset, payload)
                    .map_err(map_native_memory_error)?;
                Ok(PhysicalResponse::new(
                    descriptor,
                    PhysicalResponseCompletion::WriteAcknowledgement,
                ))
            }
        }
    }
}

impl PhysicalBackend for NativeRamBackend {
    fn transact(&mut self, request: &PhysicalRequest<'_>) -> PhysicalBackendResult {
        self.transact_native(request)
    }
}

/// Executes one atomic envelope against shared RAM (dev-plan §5.2 M1).
///
/// This is the single native-RAM atomic critical section: the complete span
/// and width are validated before any mutation, one lock hold covers the
/// whole section, and the Hart-supplied transform (RMW) or echoed reservation
/// context (SC) is applied opaquely by the storage object.  RAM implements
/// no ISA semantics of its own.
///
/// `memory` is the shared RAM handle both the flat and bus configurations
/// wrap; `ram_base`/`ram_size` are the physical window this target claims.
/// Called by [`NativeRamBackend`] and by the [`crate::platform::SystemBus`]
/// native atomic path so both facades execute the identical section.
pub(crate) fn native_ram_atomic_transact(
    memory: &Arc<Mutex<SimpleMemory>>,
    ram_base: u64,
    ram_size: usize,
    request: &AtomicRequest<'_>,
) -> AtomicBackendResult {
    native_ram_atomic_transact_for_hart(memory, ram_base, ram_size, request, Some(0))
}

pub(crate) fn native_ram_atomic_transact_for_hart(
    memory: &Arc<Mutex<SimpleMemory>>,
    ram_base: u64,
    ram_size: usize,
    request: &AtomicRequest<'_>,
    initiator_hart: Option<u32>,
) -> AtomicBackendResult {
    request
        .validate()
        .map_err(|error| PhysicalBackendError::protocol(error.to_string()))?;

    let descriptor = request.descriptor();
    if !request.span().is_non_wrapping() {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::RangeOverflow,
            format!(
                "atomic span starting at {:#018x} with width {} wraps the address space",
                descriptor.paddr,
                descriptor.width.bytes()
            ),
        ));
    }
    if !crate::memory::contains_range(
        ram_base,
        ram_size,
        descriptor.paddr,
        descriptor.width.bytes(),
    ) {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::Unmapped,
            format!(
                "RAM does not contain the complete atomic span at {:#018x} ({} bytes)",
                descriptor.paddr,
                descriptor.width.bytes()
            ),
        ));
    }

    // One lock hold for the whole critical section: no competing reader can
    // observe the internal read and write as separate events, and the
    // conditional check cannot be staled by any granted writer.
    let mut ram = memory
        .lock()
        .map_err(|_| PhysicalBackendError::host("RAM lock poisoned"))?;
    // The native map's declared window and its public backing store can be
    // configured with different sizes. Validate the actual storage span under
    // the lock before even an unreserved/uncovered SC may report Failure.
    let actual_ram_size = ram.size();
    if !crate::memory::contains_range(
        ram_base,
        actual_ram_size,
        descriptor.paddr,
        descriptor.width.bytes(),
    ) {
        return Err(PhysicalBackendError::target(
            PhysicalTargetRejectionReason::Unmapped,
            format!(
                "backing RAM does not contain the complete atomic span at {:#018x} ({} bytes)",
                descriptor.paddr,
                descriptor.width.bytes()
            ),
        ));
    }
    let offset = descriptor.paddr - ram_base;
    let width = descriptor.width.bytes();
    match descriptor.kind {
        AtomicAccessKind::Rmw => {
            let transform = request.transform().ok_or_else(|| {
                PhysicalBackendError::protocol(
                    "validated RMW envelope was missing its Hart transform",
                )
            })?;
            let operand = request.operand_bytes().ok_or_else(|| {
                PhysicalBackendError::protocol("validated RMW envelope was missing its operand")
            })?;
            let old = ram
                .atomic_rmw_by(initiator_hart, offset, width, operand, |old, operand| {
                    transform.apply(old, operand)
                })
                .map_err(map_native_memory_error)?;
            Ok(AtomicResponse::rmw_for(request, &old[..width]))
        }
        AtomicAccessKind::LoadReserved => {
            let outcome = ram
                .atomic_load_reserved_by(initiator_hart.unwrap_or(0), offset, width)
                .map_err(map_native_memory_error)?;
            let snapshot =
                CommittedWriteSnapshot::from_bytes(&outcome.snapshot).map_err(|error| {
                    PhysicalBackendError::protocol(format!(
                        "RAM committed-write snapshot does not fit the envelope: {error}"
                    ))
                })?;
            Ok(AtomicResponse::load_reserved_for(
                request,
                &outcome.old_bytes[..width],
                snapshot,
            ))
        }
        AtomicAccessKind::StoreConditional => {
            let payload = request.store_payload().ok_or_else(|| {
                PhysicalBackendError::protocol(
                    "validated store-conditional envelope was missing its payload",
                )
            })?;
            let committed = if let Some(context) = request.reservation() {
                let covered = context.reserved.paddr <= descriptor.paddr
                    && descriptor
                        .span()
                        .checked_end_inclusive()
                        .zip(context.reserved.checked_end_inclusive())
                        .is_some_and(|(requested_end, reserved_end)| requested_end <= reserved_end);
                if !covered {
                    false
                } else {
                    // A covered reservation must describe this RAM's
                    // bookkeeping domain. An uncovered one is already a
                    // conditional failure and touches no guest bytes.
                    if !crate::memory::contains_range(
                        ram_base,
                        ram_size,
                        context.reserved.paddr,
                        context.reserved.width.bytes(),
                    ) {
                        return Err(PhysicalBackendError::protocol(format!(
                            "reservation context span {:?} is outside this RAM's bookkeeping domain",
                            context.reserved
                        )));
                    }
                    ram.atomic_store_conditional_by(
                        initiator_hart.unwrap_or(0),
                        offset,
                        width,
                        payload,
                        context.reserved.paddr - ram_base,
                        context.reserved.width.bytes(),
                        context.snapshot.as_bytes(),
                    )
                    .map_err(map_native_memory_error)?
                }
            } else {
                false
            };
            Ok(AtomicResponse::store_conditional_for(
                request,
                if committed {
                    ConditionalStatus::Success
                } else {
                    ConditionalStatus::Failure
                },
            ))
        }
    }
}

impl AtomicBackend for NativeRamBackend {
    fn transact_atomic(&mut self, request: &AtomicRequest<'_>) -> AtomicBackendResult {
        native_ram_atomic_transact(&self.memory, self.ram_base, self.ram_size, request)
    }
}

/// Maps a concrete native-memory error by its typed variant.
///
/// This helper deliberately does not inspect diagnostic strings.  Range and
/// target-local failures are target rejections; injected host/protocol failures
/// retain their simulator-side categories.
pub(crate) fn map_native_memory_error(error: MemoryError) -> PhysicalBackendError {
    match error {
        MemoryError::InvalidAddress(address) => PhysicalBackendError::Target {
            reason: PhysicalTargetRejectionReason::Unmapped,
            context: format!("native target rejected address {address:#018x}"),
        },
        MemoryError::OutOfBounds => PhysicalBackendError::Target {
            reason: PhysicalTargetRejectionReason::Unmapped,
            context: "native target rejected an out-of-bounds span".into(),
        },
        MemoryError::Misaligned(address, width) => PhysicalBackendError::Target {
            reason: PhysicalTargetRejectionReason::TargetError,
            context: format!(
                "native target rejected address {address:#018x} for {width}-byte access"
            ),
        },
        MemoryError::Backend(context) => PhysicalBackendError::Host { context },
        MemoryError::Protocol(context) => PhysicalBackendError::Protocol { context },
        MemoryError::Unknown(context) => PhysicalBackendError::Unknown { context },
    }
}
