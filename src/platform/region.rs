//! Declarative physical address-region tables for [`crate::platform::SystemBus`].

use crate::memory::contains_range;

/// Local-device-IRQ-bit to PLIC-source binding validated by [`AddressMap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IrqBinding {
    /// Bit index in [`crate::platform::MmioDevice::irq_mask`] (`0..32`).
    pub local_irq_bit: u8,
    /// Target PLIC source ID (`1..num_sources`; `0` is reserved).
    pub plic_source: u32,
}

/// One validated, disjoint MMIO or ROM aperture inside an [`AddressMap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmioAperture {
    pub base: u64,
    pub size: u64,
    pub name: &'static str,
    pub slot_index: usize,
    pub irq_bindings: Vec<IrqBinding>,
}

impl MmioAperture {
    /// Exclusive upper bound (`base + size`), guaranteed non-wrapping after validation.
    pub const fn end(&self) -> u64 {
        self.base + self.size
    }

    /// Returns `true` if `[addr, addr + width)` lies completely within this aperture.
    pub fn contains(&self, addr: u64, width: usize) -> bool {
        let Some(end) = addr.checked_add(width as u64) else {
            return false;
        };
        addr >= self.base && end <= self.end()
    }
}

/// Validation failure emitted by [`AddressMap::build`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddressMapError {
    #[error("aperture '{name}' at {base:#018x} has zero size")]
    ZeroSized { name: &'static str, base: u64 },
    #[error("aperture '{name}' at {base:#018x} with size {size:#x} overflows u64 address space")]
    AddressOverflow {
        name: &'static str,
        base: u64,
        size: u64,
    },
    #[error(
        "MMIO/ROM apertures '{first_name}' [{first_base:#018x}, {first_end:#018x}) and \
         '{second_name}' [{second_base:#018x}, {second_end:#018x}) overlap"
    )]
    OverlappingMmio {
        first_name: &'static str,
        first_base: u64,
        first_end: u64,
        second_name: &'static str,
        second_base: u64,
        second_end: u64,
    },
    #[error(
        "aperture '{name}' [{base:#018x}, {end:#018x}) overlaps RAM window \
         [{ram_base:#018x}, {ram_end:#018x})"
    )]
    RamMmioOverlap {
        name: &'static str,
        base: u64,
        end: u64,
        ram_base: u64,
        ram_end: u64,
    },
    #[error(
        "aperture '{name}' declares invalid IRQ binding (local_irq_bit={local_irq_bit}, \
         plic_source={plic_source}, num_sources={num_sources})"
    )]
    InvalidIrqBinding {
        name: &'static str,
        local_irq_bit: u8,
        plic_source: u32,
        num_sources: u32,
    },
    #[error("RAM window at {base:#018x} with size {size:#x} overflows u64 address space")]
    RamOverflow { base: u64, size: usize },
}

/// Validated sorted disjoint physical address map for [`crate::platform::SystemBus`].
///
/// Runtime routing checks the hot `(ram_base, ram_size)` span in `O(1)` first,
/// then resolves non-RAM addresses by binary search (`O(log M)`) over sorted
/// disjoint [`MmioAperture`] entries.
#[derive(Debug, Clone)]
pub struct AddressMap {
    ram_base: u64,
    ram_size: usize,
    num_plic_sources: u32,
    allow_ram_first_match: bool,
    apertures: Vec<MmioAperture>,
}

impl AddressMap {
    /// Builds and validates a sorted disjoint [`AddressMap`].
    ///
    /// When `allow_ram_first_match` is `true` (default `N = 1` `ruscv-virt`
    /// only), RAM/MMIO overlap is permitted so legacy low-base single-hart ELF
    /// tests overlapping unused fixed device addresses keep working. On custom
    /// boards and `num_harts > 1`, pass `false` to reject RAM/MMIO overlap.
    pub fn build(
        ram_base: u64,
        ram_size: usize,
        num_plic_sources: u32,
        allow_ram_first_match: bool,
        mut apertures: Vec<MmioAperture>,
    ) -> Result<Self, AddressMapError> {
        let ram_end = if allow_ram_first_match {
            ram_base.checked_add(ram_size as u64)
        } else {
            Some(
                ram_base
                    .checked_add(ram_size as u64)
                    .ok_or(AddressMapError::RamOverflow {
                        base: ram_base,
                        size: ram_size,
                    })?,
            )
        };

        for ap in &apertures {
            if ap.size == 0 {
                return Err(AddressMapError::ZeroSized {
                    name: ap.name,
                    base: ap.base,
                });
            }
            let Some(ap_end) = ap.base.checked_add(ap.size) else {
                return Err(AddressMapError::AddressOverflow {
                    name: ap.name,
                    base: ap.base,
                    size: ap.size,
                });
            };
            for binding in &ap.irq_bindings {
                if binding.local_irq_bit >= 32
                    || binding.plic_source == 0
                    || binding.plic_source >= num_plic_sources
                {
                    return Err(AddressMapError::InvalidIrqBinding {
                        name: ap.name,
                        local_irq_bit: binding.local_irq_bit,
                        plic_source: binding.plic_source,
                        num_sources: num_plic_sources,
                    });
                }
            }
            if let Some(ram_end) = ram_end {
                if !allow_ram_first_match && ram_size > 0 && ap.base < ram_end && ram_base < ap_end
                {
                    return Err(AddressMapError::RamMmioOverlap {
                        name: ap.name,
                        base: ap.base,
                        end: ap_end,
                        ram_base,
                        ram_end,
                    });
                }
            }
        }

        apertures.sort_by_key(|ap| ap.base);
        for pair in apertures.windows(2) {
            let first = &pair[0];
            let second = &pair[1];
            let first_end = first.base + first.size;
            if second.base < first_end {
                return Err(AddressMapError::OverlappingMmio {
                    first_name: first.name,
                    first_base: first.base,
                    first_end,
                    second_name: second.name,
                    second_base: second.base,
                    second_end: second.base + second.size,
                });
            }
        }

        Ok(Self {
            ram_base,
            ram_size,
            num_plic_sources,
            allow_ram_first_match,
            apertures,
        })
    }

    /// Returns `true` when `[addr, addr + width)` lies completely within RAM.
    #[inline]
    pub fn contains_ram(&self, addr: u64, width: usize) -> bool {
        contains_range(self.ram_base, self.ram_size, addr, width)
    }

    /// Binary-searches the sorted disjoint MMIO/ROM apertures for a complete match.
    #[inline]
    pub fn lookup_mmio(&self, addr: u64, width: usize) -> Option<&MmioAperture> {
        let idx = self.apertures.partition_point(|ap| ap.base <= addr);
        if idx == 0 {
            return None;
        }
        let ap = &self.apertures[idx - 1];
        ap.contains(addr, width).then_some(ap)
    }

    /// Sorted disjoint MMIO/ROM apertures.
    pub fn apertures(&self) -> &[MmioAperture] {
        &self.apertures
    }

    /// Total PLIC source count validated by this map.
    pub fn num_plic_sources(&self) -> u32 {
        self.num_plic_sources
    }

    /// Whether RAM retains first-match priority over overlapping fixed devices.
    pub fn allow_ram_first_match(&self) -> bool {
        self.allow_ram_first_match
    }

    /// Finds the nearest mapped MMIO/ROM or RAM region to `addr` for diagnostics.
    pub fn nearest_region(&self, addr: u64) -> Option<(&'static str, u64, u64)> {
        let mut best: Option<(u64, &'static str, u64, u64)> = None;
        if self.ram_size > 0 {
            let size = self.ram_size as u64;
            best = Some((
                region_distance(addr, self.ram_base, size),
                "ram",
                self.ram_base,
                size,
            ));
        }
        for ap in &self.apertures {
            let d = region_distance(addr, ap.base, ap.size);
            if best.is_none_or(|(best_d, _, _, _)| d < best_d) {
                best = Some((d, ap.name, ap.base, ap.size));
            }
        }
        best.map(|(_, name, base, size)| (name, base, size))
    }
}

pub(super) fn region_distance(addr: u64, base: u64, size: u64) -> u64 {
    let addr = u128::from(addr);
    let base = u128::from(base);
    let end = base + u128::from(size);
    if addr < base {
        (base - addr) as u64
    } else if addr >= end {
        (addr - end).saturating_add(1).min(u128::from(u64::MAX)) as u64
    } else {
        0
    }
}

/// Inclusive base and byte length of one physical address region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionRange {
    pub base: u64,
    pub size: usize,
}

impl RegionRange {
    /// Creates a physical region range from a base address and byte size.
    pub const fn new(base: u64, size: usize) -> Self {
        Self { base, size }
    }

    /// Returns `true` if `[addr, addr + width)` lies completely within this range.
    pub fn contains(&self, addr: u64, width: usize) -> bool {
        contains_range(self.base, self.size, addr, width)
    }
}

/// Target kind mapped by an [`AddressRegion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    Ram,
    Clint,
    Plic,
    PlicGateway,
    TestSyscon,
    VirtioBlk,
    Uart,
    Htif,
}

impl RegionKind {
    /// Returns `true` for memory-mapped devices that require a local-time flush
    /// on Hart access (`quantum F1`).
    pub const fn is_device(self) -> bool {
        !matches!(self, Self::Ram)
    }
}

/// Single entry in the declarative physical address map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddressRegion {
    pub range: RegionRange,
    pub kind: RegionKind,
}

impl AddressRegion {
    /// Creates an address-region entry.
    pub const fn new(base: u64, size: usize, kind: RegionKind) -> Self {
        Self {
            range: RegionRange::new(base, size),
            kind,
        }
    }
}

/// Priority-ordered address-region lookup table for [`crate::platform::SystemBus`].
///
/// RAM retains first-match priority when it accepts the full request span, and
/// optional devices (such as [`RegionKind::VirtioBlk`]) are enabled explicitly.
#[derive(Debug, Clone)]
pub struct RegionMap {
    regions: Vec<AddressRegion>,
    virtio_blk_enabled: bool,
}

impl RegionMap {
    /// Builds a region table from the supplied declarative entries.
    ///
    /// [`RegionKind::VirtioBlk`] entries start disabled until [`Self::enable_virtio_blk`]
    /// is called.
    pub fn new(regions: Vec<AddressRegion>) -> Self {
        Self {
            regions,
            virtio_blk_enabled: false,
        }
    }

    /// Enables matching against [`RegionKind::VirtioBlk`] entries.
    pub fn enable_virtio_blk(&mut self) {
        self.virtio_blk_enabled = true;
    }

    /// Returns the matching [`AddressRegion`] for `[addr, addr + width)` in table order.
    pub fn lookup(&self, addr: u64, width: usize) -> Option<&AddressRegion> {
        self.regions.iter().find(|region| {
            (region.kind != RegionKind::VirtioBlk || self.virtio_blk_enabled)
                && region.range.contains(addr, width)
        })
    }

    /// Returns the matching [`RegionKind`] for `[addr, addr + width)` in table order.
    pub fn lookup_kind(&self, addr: u64, width: usize) -> Option<RegionKind> {
        self.lookup(addr, width).map(|region| region.kind)
    }

    /// Returns `true` if the active region of `kind` contains `[addr, addr + width)`.
    pub fn contains_kind(&self, kind: RegionKind, addr: u64, width: usize) -> bool {
        self.regions.iter().any(|region| {
            region.kind == kind
                && (kind != RegionKind::VirtioBlk || self.virtio_blk_enabled)
                && region.range.contains(addr, width)
        })
    }

    /// Returns `true` if any active device region contains `[addr, addr + width)`.
    pub fn contains_device(&self, addr: u64, width: usize) -> bool {
        self.regions.iter().any(|region| {
            region.kind.is_device()
                && (region.kind != RegionKind::VirtioBlk || self.virtio_blk_enabled)
                && region.range.contains(addr, width)
        })
    }

    /// Returns the slice of configured regions in priority order.
    pub fn regions(&self) -> &[AddressRegion] {
        &self.regions
    }
}
