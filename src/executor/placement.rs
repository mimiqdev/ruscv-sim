//! ELF image placement adapter shared by both Runners.

#[cfg(test)]
use crate::core::RiscvCore;
use crate::elf::SignatureInfo;
use crate::image::AddressForm;
#[cfg(test)]
use crate::memory::{MemoryInterface, SimpleMemory};
#[cfg(test)]
use std::sync::{Arc, Mutex};

use super::*;

/// Compatibility adapter retains the existing ExecutorError representation.
/// Shared metadata conversion lives below Runner in crate::image; Machine does
/// not depend on a run result, stop policy or Runner diagnostic type.
#[derive(Debug, Clone, Default)]
pub(super) struct ImagePlacement(crate::image::ImagePlacement);
impl ImagePlacement {
    pub(super) fn new(
        base_addr: u64,
        memory_size: usize,
        tohost: Option<u64>,
        signature: Option<SignatureInfo>,
    ) -> Self {
        Self(crate::image::ImagePlacement::new(
            base_addr,
            memory_size,
            tohost,
            signature,
        ))
    }
    pub(super) fn address_form(&self) -> AddressForm {
        self.0.address_form()
    }
    pub(super) fn tohost(&self, form: AddressForm) -> Result<Option<u64>, ExecutorError> {
        self.0
            .tohost(form)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }
    #[cfg(test)]
    pub(super) fn signature_address(
        &self,
        info: &SignatureInfo,
        form: AddressForm,
    ) -> Result<u64, ExecutorError> {
        self.0
            .signature_address(info, form)
            .map_err(|error| ExecutorError::ExecutionError(error.to_string()))
    }
    pub(super) fn signature_info(&self) -> Option<&SignatureInfo> {
        self.0.signature_info()
    }
    pub(super) fn tohost_guest(&self) -> Option<u64> {
        self.0.tohost_guest()
    }
}

/// Historical typed-constructor fixture for component/helper compatibility.
/// This is not a standard facade composition or certified physical target.
#[cfg(test)]
pub(super) fn install_image(
    program: &[u8],
    base_addr: u64,
    entry_point: u64,
    form: AddressForm,
    verbose: bool,
    backend: impl FnOnce(Arc<Mutex<SimpleMemory>>) -> Arc<Mutex<dyn MemoryInterface + Send + Sync>>,
) -> (RiscvCore, Arc<Mutex<dyn MemoryInterface + Send + Sync>>) {
    let ram = Arc::new(Mutex::new(SimpleMemory::new(program.len())));
    {
        let guard = ram.lock().unwrap();
        guard.load_program(program, base_addr);
    }

    let memory = backend(ram);
    let mut core = RiscvCore::new(memory.clone(), memory.clone());
    core.set_verbose(verbose);
    core.reset(entry_point, form.core_translation_base());
    (core, memory)
}
