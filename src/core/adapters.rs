//! Core memory and physical-port adapters.
//!
//! Translates Hart guest addresses and typed memory/atomic operations onto
//! legacy `MemoryInterface` handles or validated `PhysicalAccess` /
//! `PhysicalDataAccess` ports.

use super::observation::{AtomicEffect, MemoryEffect, MemoryJournal};
use crate::memory::{MemoryError, MemoryInterface};
use crate::physical::{
    AtomicAccessError, AtomicRequest, AtomicResponse, PhysicalAccess, PhysicalAccessError,
    PhysicalAccessKind, PhysicalDataAccess, PhysicalRequest, PhysicalWidth,
};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

/// Zero-cost sentinel memory view for instructions that never access memory.
pub(super) struct NoMemory;

impl MemoryInterface for NoMemory {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_dword(&mut self, addr: u64, _value: u64) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_word(&mut self, addr: u64, _value: u32) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_half(&mut self, addr: u64, _value: u16) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn write_byte(&mut self, addr: u64, _value: u8) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidAddress(addr))
    }
    fn size(&self) -> usize {
        0
    }
}

/// Memory adapter for virtual to physical address translation
///
/// This adapter wraps a MemoryInterface and translates virtual addresses
/// to physical addresses before performing memory operations.
pub struct MemoryAdapter<'a> {
    /// Inner memory interface (mutable reference)
    mem: &'a mut dyn MemoryInterface,
    /// Base address for VA -> PA translation
    base_addr: u64,
}

impl<'a> MemoryAdapter<'a> {
    /// Create new memory adapter
    pub fn new(mem: &'a mut dyn MemoryInterface, base_addr: u64) -> Self {
        Self { mem, base_addr }
    }

    /// Convert virtual address to physical address
    #[inline]
    fn va_to_pa(&self, va: u64) -> Result<u64, MemoryError> {
        va.checked_sub(self.base_addr)
            .ok_or(MemoryError::InvalidAddress(va))
    }
}

impl MemoryInterface for MemoryAdapter<'_> {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_dword(self.va_to_pa(addr)?)
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        self.mem.read_word(self.va_to_pa(addr)?)
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        self.mem.read_half(self.va_to_pa(addr)?)
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        self.mem.read_byte(self.va_to_pa(addr)?)
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_word_zext(self.va_to_pa(addr)?)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_half_zext(self.va_to_pa(addr)?)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_byte_zext(self.va_to_pa(addr)?)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_word_sext(self.va_to_pa(addr)?)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_half_sext(self.va_to_pa(addr)?)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        self.mem.read_byte_sext(self.va_to_pa(addr)?)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.mem.write_dword(self.va_to_pa(addr)?, value)
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.mem.write_word(self.va_to_pa(addr)?, value)
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.mem.write_half(self.va_to_pa(addr)?, value)
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.mem.write_byte(self.va_to_pa(addr)?, value)
    }

    fn size(&self) -> usize {
        self.mem.size()
    }
}

/// The compatibility typed view used by the unchanged legacy executor path.
///
/// In particular, AMO/LR/SC helpers receive this view while the core holds the
/// complete outer `data_mem` mutex guard.  It performs the historical checked
/// base subtraction and typed calls; it must not be replaced with a raw-port
/// call in the middle of a legacy helper.
pub type LegacyTypedMemoryAdapter<'a> = MemoryAdapter<'a>;

/// Shared ownership form used to connect a Hart to a validated physical port.
/// The port mutex is the outer lock for raw transactions; legacy typed helpers
/// continue to use their independent `MemoryInterface` mutex.
pub type SharedPhysicalAccess = Arc<Mutex<dyn PhysicalAccess + Send>>;

/// Shared ownership form for the Hart's one validated data port.
///
/// The data port serves ordinary loads/stores and AMO/LR/SC atomic envelopes
/// through a single port object, so the raw/atomic path locks exactly one
/// port handle for the complete operation (dev-plan §7.2): there is no
/// second port, RAM, or lock domain for atomics.
pub type SharedDataAccess = Arc<Mutex<dyn PhysicalDataAccess + Send>>;

/// Hart-side typed interpretation of the raw non-atomic physical port.
///
/// This view owns only address conversion, little-endian integer decoding,
/// load extension, and FP bit transport.  The target receives raw bytes and
/// never performs ISA interpretation.  The caller must hold the port's mutex
/// for the complete view lifetime; no target lock is reacquired by this type.
pub struct PhysicalMemoryAdapter<'a> {
    // `MemoryInterface` intentionally exposes reads as `&self`, while a
    // physical port uses `&mut self` to serialize a transaction.  RefCell is
    // only an adapter-local reborrow: the caller already owns the port mutex,
    // so no second mutex is acquired here.
    port: RefCell<&'a mut dyn PhysicalAccess>,
    base_addr: u64,
    /// Optional target range whose physical address is a legacy storage
    /// offset.  Outside this range, the generic physical address alignment
    /// rule remains in force without imposing RAM semantics on devices.
    storage_alignment: Option<(u64, usize)>,
    /// Page delta (translated - virtual) applied to the guest base before
    /// the guest-to-issued conversion while Sv39 translation is active.
    /// The register file stays architectural; only the address path moves.
    translation_delta: Option<u64>,
}

impl<'a> PhysicalMemoryAdapter<'a> {
    /// Creates a Hart typed view over one already-selected physical port.
    pub fn new(port: &'a mut dyn PhysicalAccess, base_addr: u64) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment: None,
            translation_delta: None,
        }
    }

    /// Creates a translated view: every guest address is shifted by
    /// `translation_delta` before the usual base conversion, so the helper's
    /// architectural effective address issues at the translated
    /// guest-physical address.
    pub fn new_translated(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
        translation_delta: u64,
    ) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment,
            translation_delta: Some(translation_delta),
        }
    }

    /// Creates a Hart view that also preserves typed alignment for one
    /// target/storage range.  The range is an opt-in compatibility policy;
    /// direct raw backends remain allowed to transfer unaligned spans.
    pub fn new_with_storage_alignment(
        port: &'a mut dyn PhysicalAccess,
        base_addr: u64,
        storage_base: u64,
        storage_size: usize,
    ) -> Self {
        Self {
            port: RefCell::new(port),
            base_addr,
            storage_alignment: Some((storage_base, storage_size)),
            translation_delta: None,
        }
    }

    /// Preserve the flat backend's historical typed-offset alignment rule
    /// after the one guest-to-storage conversion.  This is a target/storage
    /// rejection, not a new Hart alignment check; the Hart has already checked
    /// the guest address before this adapter is entered.  The conversion is
    /// shared with the atomic view through [`hart_issued_paddr`]; a staged
    /// Sv39 translation delta shifts the guest base first.
    fn checked_paddr(&self, va: u64, width: PhysicalWidth) -> Result<u64, MemoryError> {
        let guest = self
            .translation_delta
            .map_or(va, |delta| va.wrapping_add(delta));
        hart_issued_paddr(guest, self.base_addr, self.storage_alignment, width)
    }

    fn map_error(error: PhysicalAccessError) -> MemoryError {
        match error {
            PhysicalAccessError::TargetRejected(rejection) => {
                MemoryError::InvalidAddress(rejection.request.paddr)
            }
            PhysicalAccessError::BackendFailure(failure) => MemoryError::Backend(failure.context),
            PhysicalAccessError::Protocol(error) => MemoryError::Protocol(error.to_string()),
            PhysicalAccessError::UnknownCompletion(unknown) => {
                MemoryError::Unknown(unknown.context)
            }
        }
    }

    pub(super) fn read_raw(
        &self,
        addr: u64,
        width: PhysicalWidth,
        category: PhysicalAccessKind,
    ) -> Result<[u8; 8], MemoryError> {
        let paddr = self.checked_paddr(addr, width)?;
        let request = PhysicalRequest::new(category, paddr, width, None)
            .map_err(|error| MemoryError::Protocol(error.to_string()))?;
        let response = self
            .port
            .borrow_mut()
            .access(request)
            .map_err(Self::map_error)?;
        let bytes = response.read_bytes().ok_or_else(|| {
            MemoryError::Protocol("physical read returned no raw-byte completion".into())
        })?;
        if bytes.len() != width.bytes() {
            return Err(MemoryError::Protocol(format!(
                "physical read returned {} bytes, expected {}",
                bytes.len(),
                width.bytes()
            )));
        }
        let mut raw = [0; 8];
        raw[..width.bytes()].copy_from_slice(bytes);
        Ok(raw)
    }

    fn write_raw(
        &mut self,
        addr: u64,
        width: PhysicalWidth,
        bytes: &[u8],
    ) -> Result<(), MemoryError> {
        let paddr = self.checked_paddr(addr, width)?;
        let request = PhysicalRequest::data_write(paddr, width, bytes)
            .map_err(|error| MemoryError::Protocol(error.to_string()))?;
        let response = self
            .port
            .get_mut()
            .access(request)
            .map_err(Self::map_error)?;
        if !response.is_write_acknowledgement() {
            return Err(MemoryError::Protocol(
                "physical write returned a read completion".into(),
            ));
        }
        Ok(())
    }

    /// Fetches one instruction word with the distinct Fetch category.
    pub fn fetch_word(&self, addr: u64) -> Result<u32, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Word, PhysicalAccessKind::Fetch)?;
        Ok(u32::from_le_bytes(
            raw[..4].try_into().expect("word width is four bytes"),
        ))
    }
}

/// Converts one guest effective address to the physical address issued at
/// the port, preserving the configured storage-offset alignment rule.
///
/// This is the single conversion both Hart views share: the typed
/// [`PhysicalMemoryAdapter`] subtracts the configured base once, and the
/// optional storage range keeps the legacy typed-offset alignment rejection
/// for requests wholly inside it.  The error carries the rejected
/// (storage-aligned) address for diagnostics; callers map it to the guest
/// address when raising `mtval`.
pub(super) fn hart_issued_paddr(
    ea: u64,
    base_addr: u64,
    storage_alignment: Option<(u64, usize)>,
    width: PhysicalWidth,
) -> Result<u64, MemoryError> {
    let paddr = ea
        .checked_sub(base_addr)
        .ok_or(MemoryError::InvalidAddress(ea))?;
    let alignment_address = storage_alignment
        .filter(|(base, size)| crate::memory::contains_range(*base, *size, paddr, width.bytes()))
        .and_then(|(base, _)| paddr.checked_sub(base))
        .unwrap_or(paddr);
    if !alignment_address.is_multiple_of(width.bytes() as u64) {
        return Err(MemoryError::InvalidAddress(alignment_address));
    }
    Ok(paddr)
}

/// Hart-side typed interpretation of the atomic envelope data port.
///
/// This view owns only the guest-to-issued address conversion and error
/// mapping; the envelope vocabulary ([`AtomicRequest`]/[`AtomicResponse`])
/// and the Hart reservation record carry the atomic semantics.  The caller
/// holds the data port's mutex for the complete adapter lifetime, so the
/// conditional store-conditional check and its write remain inside the
/// backend's single critical section.  Like [`PhysicalMemoryAdapter`], this
/// view performs no ISA interpretation of its own.
pub struct PhysicalAtomicAdapter<'a> {
    port: &'a mut (dyn PhysicalDataAccess + Send),
    pub(super) journal: Option<&'a MemoryJournal>,
    base_addr: u64,
    /// The same optional storage-offset alignment range the ordinary raw
    /// view preserves, so an atomic envelope hits the identical target
    /// rejection an ordinary wide access would at a misaligned flat offset.
    storage_alignment: Option<(u64, usize)>,
    /// Page delta (translated - virtual) applied to the guest base before
    /// the guest-to-issued conversion while Sv39 translation is active.
    translation_delta: Option<u64>,
}

impl<'a> PhysicalAtomicAdapter<'a> {
    /// Creates a Hart atomic view over the already-selected data port.
    pub fn new(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
    ) -> Self {
        Self {
            port,
            journal: None,
            base_addr,
            storage_alignment,
            translation_delta: None,
        }
    }

    /// Creates a translated atomic view: every guest effective address is
    /// shifted by `translation_delta` before the base conversion, so the
    /// envelope is issued at the translated guest-physical address while
    /// the register file stays architectural.
    pub fn new_translated(
        port: &'a mut (dyn PhysicalDataAccess + Send),
        base_addr: u64,
        storage_alignment: Option<(u64, usize)>,
        translation_delta: u64,
    ) -> Self {
        Self {
            port,
            journal: None,
            base_addr,
            storage_alignment,
            translation_delta: Some(translation_delta),
        }
    }

    /// Converts one guest effective address into the port-issued physical
    /// address, applying the configured storage-offset rejection.
    ///
    /// A failure is a [`MemoryError::InvalidAddress`] target rejection; the
    /// Hart maps it to the access-class fault with the original guest
    /// address. SC performs this conversion regardless of reservation state,
    /// before its one envelope lets the target validate store access and
    /// atomic capability. A rejected address faults and any live reservation
    /// is retained by staged-state discard (C15). A staged Sv39 translation
    /// delta shifts the guest base first.
    pub fn issued_addr(&self, ea: u64, width: PhysicalWidth) -> Result<u64, MemoryError> {
        let guest = self
            .translation_delta
            .map_or(ea, |delta| ea.wrapping_add(delta));
        hart_issued_paddr(guest, self.base_addr, self.storage_alignment, width)
    }

    /// Submits one atomic envelope and maps the typed error taxonomy onto
    /// the memory-error surface the Hart already classifies.
    ///
    /// Target rejections become [`MemoryError::InvalidAddress`] (guest-visible
    /// access faults); host/backend and protocol failures and unknown
    /// completions keep their simulator-side categories.
    pub fn access_atomic(
        &mut self,
        request: AtomicRequest<'_>,
    ) -> Result<AtomicResponse, MemoryError> {
        let response = self.port.access_atomic(request).map_err(Self::map_error)?;
        // Keep malformed completion handling independent of subscription.
        // Normally the validated port has already enforced this width.
        if response
            .old_bytes()
            .is_some_and(|bytes| bytes.len() != request.width().bytes())
        {
            return Err(MemoryError::Protocol(
                "atomic completion has incorrect old-byte width".into(),
            ));
        }
        if let Some(journal) = self.journal {
            let mut old = [0; 8];
            let read = response.old_bytes().map(|bytes| {
                old[..bytes.len()].copy_from_slice(bytes);
                old
            });
            let write = match request.kind() {
                crate::physical::AtomicAccessKind::Rmw => request
                    .transform()
                    .zip(response.old_bytes())
                    .zip(request.operand_bytes())
                    .map(|((transform, old), operand)| transform.apply(old, operand)),
                crate::physical::AtomicAccessKind::StoreConditional
                    if response.conditional_status()
                        == Some(crate::physical::ConditionalStatus::Success) =>
                {
                    let mut bytes = [0; 8];
                    bytes[..request.width().bytes()]
                        .copy_from_slice(request.store_payload().expect("validated SC payload"));
                    Some(bytes)
                }
                _ => None,
            };
            journal.borrow_mut().push(MemoryEffect {
                guest_address: request
                    .paddr()
                    .wrapping_add(self.base_addr)
                    .wrapping_sub(self.translation_delta.unwrap_or(0)),
                issued_address: Some(request.paddr()),
                width: request.width(),
                read,
                write,
                atomic: Some(AtomicEffect {
                    kind: request.kind(),
                    ordering: request.ordering(),
                    conditional: response.conditional_status(),
                    indivisible: true,
                }),
                implicit: false,
            });
        }
        Ok(response)
    }

    fn map_error(error: AtomicAccessError) -> MemoryError {
        match error {
            AtomicAccessError::TargetRejected(rejection) => {
                MemoryError::InvalidAddress(rejection.request.paddr)
            }
            AtomicAccessError::BackendFailure(failure) => MemoryError::Backend(failure.context),
            AtomicAccessError::Protocol(error) => MemoryError::Protocol(error.to_string()),
            AtomicAccessError::UnknownCompletion(unknown) => MemoryError::Unknown(unknown.context),
        }
    }
}

impl MemoryInterface for PhysicalMemoryAdapter<'_> {
    fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(u64::from_le_bytes(self.read_raw(
            addr,
            PhysicalWidth::Doubleword,
            PhysicalAccessKind::DataRead,
        )?))
    }

    fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Word, PhysicalAccessKind::DataRead)?;
        Ok(u32::from_le_bytes(
            raw[..4].try_into().expect("word width is four bytes"),
        ))
    }

    fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
        let raw = self.read_raw(addr, PhysicalWidth::Halfword, PhysicalAccessKind::DataRead)?;
        Ok(u16::from_le_bytes(
            raw[..2].try_into().expect("halfword width is two bytes"),
        ))
    }

    fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
        Ok(self.read_raw(addr, PhysicalWidth::Byte, PhysicalAccessKind::DataRead)?[0])
    }

    fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_word(addr)? as u64)
    }

    fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_half(addr)? as u64)
    }

    fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok(self.read_byte(addr)? as u64)
    }

    fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_word(addr)? as i32) as i64 as u64)
    }

    fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_half(addr)? as i16) as i64 as u64)
    }

    fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
        Ok((self.read_byte(addr)? as i8) as i64 as u64)
    }

    fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Doubleword, &value.to_le_bytes())
    }

    fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Word, &value.to_le_bytes())
    }

    fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Halfword, &value.to_le_bytes())
    }

    fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
        self.write_raw(addr, PhysicalWidth::Byte, &[value])
    }

    fn size(&self) -> usize {
        0
    }
}
