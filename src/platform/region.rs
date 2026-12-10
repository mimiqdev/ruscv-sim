//! Declarative physical address-region table for [`crate::platform::SystemBus`].

use crate::memory::contains_range;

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
