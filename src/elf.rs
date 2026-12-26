//! ELF Loader Module
//!
//! Loads and parses ELF files for arch-test execution.
//! Supports RV64 ELF format with:
//! - Program header loading (PT_LOAD segments)
//! - Entry point extraction
//! - Signature region identification
//! - tohost/exit convention support

use std::io::{Read, Seek, SeekFrom};
use thiserror::Error;

/// ELF magic number
const ELF_MAGIC: &[u8; 4] = b"\x7fELF";

/// ELF class: 32-bit or 64-bit
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfClass {
    /// 32-bit ELF
    Elf32 = 1,
    /// 64-bit ELF
    Elf64 = 2,
}

/// ELF endianness
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfEndian {
    /// Little endian
    Little = 1,
    /// Big endian
    Big = 2,
}

/// ELF type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfType {
    /// No file type
    None = 0,
    /// Relocatable file
    Rel = 1,
    /// Executable file
    Exec = 2,
    /// Shared object file
    Dyn = 3,
    /// Core file
    Core = 4,
}

/// ELF machine type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfMachine {
    /// No machine
    None = 0,
    /// RISC-V
    Riscv = 243,
}

/// ELF program header type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfPType {
    /// Null segment (ignore)
    Null = 0,
    /// Loadable segment
    Load = 1,
    /// Dynamic linking info
    Dynamic = 2,
    /// Interpreter path
    Interpreter = 3,
    /// Auxiliary info
    Note = 4,
    /// Reserved
    Reserved = 5,
    /// TLS template
    Tls = 7,
    /// GNU EH Frame
    GnuEhFrame = 0x6474e550,
    /// GNU stack (executable permission)
    GnuStack = 0x6474e551,
    /// GNU relro
    GnuRelro = 0x6474e552,
}

/// ELF program header flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfPhFlags(pub u32);

impl ElfPhFlags {
    /// Execute permission
    pub fn execute(&self) -> bool {
        self.0 & 0x1 != 0
    }
    /// Write permission
    pub fn write(&self) -> bool {
        self.0 & 0x2 != 0
    }
    /// Read permission
    pub fn read(&self) -> bool {
        self.0 & 0x4 != 0
    }
}

/// ELF loading errors
#[derive(Debug, Error)]
pub enum ElfError {
    #[error("Invalid ELF magic number")]
    InvalidMagic,
    #[error("Unsupported ELF class: {0}")]
    UnsupportedClass(u8),
    #[error("Unsupported ELF endianness: {0}")]
    UnsupportedEndian(u8),
    #[error("Invalid ELF version: {0}")]
    InvalidVersion(u8),
    #[error("Unsupported ELF type: {0}")]
    UnsupportedType(u16),
    #[error("Unsupported machine: {0}")]
    UnsupportedMachine(u16),
    #[error("Invalid program header offset")]
    InvalidPhOffset,
    #[error("Invalid program header entry size")]
    InvalidPhEntrySize,
    #[error("Invalid section header offset")]
    InvalidShOffset,
    #[error("Invalid section header entry size")]
    InvalidShEntrySize,
    #[error("Program header out of bounds")]
    PhOutOfBounds,
    #[error("Segment out of bounds")]
    SegmentOutOfBounds,
    #[error("Invalid segment file size")]
    InvalidSegmentFileSize,
    #[error("Invalid segment memory size")]
    InvalidSegmentMemSize,
    #[error("Memory allocation failed")]
    MemoryAllocationFailed,
    #[error("I/O error: {0}")]
    IoError(String),
    #[error("Signature section not found")]
    SignatureNotFound,
    #[error("Tohost section not found")]
    TohostNotFound,
}

/// 64-bit ELF header
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Elf64Header {
    /// Magic number (0x7F 'E' 'L' 'F')
    e_ident_magic: [u8; 4],
    /// ELF class
    e_ident_class: u8,
    /// Endianness
    e_ident_data: u8,
    /// ELF version
    e_ident_version: u8,
    /// OS/ABI identification
    e_ident_osabi: u8,
    /// ABI version
    e_ident_abiversion: u8,
    /// Reserved
    e_ident_pad: [u8; 7],
    /// Object file type
    e_type: u16,
    /// Architecture
    e_machine: u16,
    /// Object file version
    e_version: u32,
    /// Entry point virtual address
    e_entry: u64,
    /// Program header table file offset
    e_phoff: u64,
    /// Section header table file offset
    e_shoff: u64,
    /// Processor-specific flags
    e_flags: u32,
    /// ELF header size in bytes
    e_ehsize: u16,
    /// Program header table entry size
    e_phentsize: u16,
    /// Program header table entry count
    e_phnum: u16,
    /// Section header table entry size
    e_shentsize: u16,
    /// Section header table entry count
    e_shnum: u16,
    /// Section header string table index
    e_shstrndx: u16,
}

/// 64-bit program header
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Elf64Phdr {
    /// Segment type
    p_type: u32,
    /// Segment flags
    p_flags: u32,
    /// Segment file offset
    p_offset: u64,
    /// Segment virtual address
    p_vaddr: u64,
    /// Segment physical address
    p_paddr: u64,
    /// Segment size in file
    p_filesz: u64,
    /// Segment size in memory
    p_memsz: u64,
    /// Segment alignment
    p_align: u64,
}

/// 64-bit section header
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Elf64Shdr {
    /// Section name (string table index)
    sh_name: u32,
    /// Section type
    sh_type: u32,
    /// Section flags
    sh_flags: u64,
    /// Section virtual address
    sh_addr: u64,
    /// Section file offset
    sh_offset: u64,
    /// Section size in file
    sh_size: u64,
    /// Link to other section
    sh_link: u32,
    /// Extra information
    sh_info: u32,
    /// Section alignment
    sh_addralign: u64,
    /// Entry size if section holds table
    sh_entsize: u64,
}

/// ELF file loader
#[derive(Debug)]
#[allow(dead_code)]
pub struct ElfLoader {
    /// ELF header
    header: Elf64Header,
    /// Entry point
    entry_point: u64,
    /// Program headers
    program_headers: Vec<Elf64Phdr>,
    /// Loadable segments
    load_segments: Vec<Elf64Phdr>,
    /// Signature section info (if found)
    signature_section: Option<SignatureInfo>,
    /// Tohost address (if found)
    tohost_addr: Option<u64>,
    /// Fromhost address (if found)
    fromhost_addr: Option<u64>,
    /// ELF file size
    file_size: u64,
}

/// Signature section information
#[derive(Debug, Clone)]
pub struct SignatureInfo {
    /// Virtual address of signature region
    pub vaddr: u64,
    /// Size of signature region
    pub size: u64,
    /// Offset in file
    pub file_offset: u64,
}

/// Special ELF sections/symbols discovered during loading.
struct SpecialSections {
    signature: Option<SignatureInfo>,
    tohost: Option<u64>,
    fromhost: Option<u64>,
}

/// Resolved special symbol addresses from `.symtab`.
#[derive(Default)]
struct SpecialSymbolAddrs {
    tohost: Option<u64>,
    fromhost: Option<u64>,
    begin_signature: Option<u64>,
    end_signature: Option<u64>,
}

/// ELF header sentinel indicating extended program-header numbering.
const PN_XNUM: u16 = 0xFFFF;
/// Special ELF section indices.
const SHN_UNDEF: u16 = 0;
const SHN_LORESERVE: u16 = 0xFF00;
const SHN_XINDEX: u16 = 0xFFFF;
/// Maximum contiguous dense RAM buffer `load_elf_file` allocates before
/// returning `ElfError::MemoryAllocationFailed` (prevents overcommit OOM kills
/// on crafted `p_memsz` or sparse `p_vaddr` spans).
const MAX_COMPAT_ELF_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
/// Fixed stack buffer size for on-demand ELF metadata name lookups.
const MAX_METADATA_NAME_BYTES: usize = 64;

/// File-backed bounds of an ELF string table (`.shstrtab` or `.strtab`).
#[derive(Clone, Copy)]
struct StringTableSpan {
    offset: u64,
    size: u64,
}

/// Parsed ELF section header summary.
struct ParsedSectionHeader {
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_entsize: u64,
}

/// Type alias for section header parsing result
type SectionHeaderResult = Result<Option<ParsedSectionHeader>, ElfError>;

/// Loaded ELF file data
#[derive(Debug)]
pub struct LoadedElf {
    /// Entry point address
    pub entry_point: u64,
    /// Memory content (relative to base_addr)
    pub memory: Vec<u8>,
    /// Signature section info
    pub signature: Option<SignatureInfo>,
    /// Tohost address
    pub tohost: Option<u64>,
    /// Base address for memory loading
    pub base_addr: u64,
}

/// Immutable load-image description; parsing performs no Platform placement.
#[derive(Debug)]
pub struct LoadImage {
    entry_point: u64,
    base_addr: u64,
    memory_size: usize,
    segments: Vec<ImageSegment>,
    signature: Option<SignatureInfo>,
    tohost: Option<u64>,
    fromhost: Option<u64>,
    /// Manifest digest restored from a checkpoint header; original images leave
    /// this `None` and compute their digest from segments and boot blobs.
    checkpoint_manifest_sha256: Option<[u8; 32]>,
}

/// Shared, sliceable byte backing for an [`ImageSegment`] so overlapping
/// `PT_LOAD` segments reuse one allocation without copying.
#[derive(Clone, Default)]
pub struct SegmentBytes {
    backing: std::sync::Arc<Vec<u8>>,
    range: std::ops::Range<usize>,
}

impl SegmentBytes {
    fn empty() -> Self {
        Self::default()
    }

    fn from_shared(backing: std::sync::Arc<Vec<u8>>, range: std::ops::Range<usize>) -> Self {
        debug_assert!(range.start <= range.end && range.end <= backing.len());
        Self { backing, range }
    }

    fn try_from_slice(bytes: &[u8]) -> Result<Self, ElfError> {
        if bytes.is_empty() {
            return Ok(Self::empty());
        }
        let mut backing = Vec::new();
        backing
            .try_reserve_exact(bytes.len())
            .map_err(|_| ElfError::MemoryAllocationFailed)?;
        backing.extend_from_slice(bytes);
        let len = backing.len();
        Ok(Self::from_shared(std::sync::Arc::new(backing), 0..len))
    }
}

impl std::ops::Deref for SegmentBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.backing[self.range.clone()]
    }
}

impl AsRef<[u8]> for SegmentBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl PartialEq for SegmentBytes {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for SegmentBytes {}

impl std::fmt::Debug for SegmentBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

/// File bytes followed by an explicit zero-filled tail, in loader order.
#[derive(Debug)]
pub struct ImageSegment {
    pub guest_address: u64,
    pub physical_address: u64,
    pub flags: ElfPhFlags,
    pub file_bytes: SegmentBytes,
    pub zero_fill: usize,
}

impl LoadImage {
    /// Compatibility constructor's uninitialized flat RAM, not an ELF profile.
    pub(crate) fn blank(memory_size: usize) -> Self {
        Self {
            entry_point: 0,
            base_addr: 0,
            memory_size,
            segments: Vec::new(),
            signature: None,
            tohost: None,
            fromhost: None,
            checkpoint_manifest_sha256: None,
        }
    }

    /// Construct an empty [`LoadImage`] anchored at `base_addr` with no segments
    /// (used for ROM-only cold boot on `ruscv-ref-soc`, where DRAM at `base_addr`
    /// starts zero-filled and Hart 0 resets to the board's `BootRom` vector).
    pub fn empty_at(base_addr: u64) -> Self {
        Self {
            entry_point: base_addr,
            base_addr,
            memory_size: 0,
            segments: Vec::new(),
            signature: None,
            tohost: None,
            fromhost: None,
            checkpoint_manifest_sha256: None,
        }
    }

    /// Reconstructs immutable load-image metadata for a restored checkpoint.
    ///
    /// RAM already holds the image bytes; this carries only the metadata later
    /// behavior depends on (entry point, tohost/fromhost, signature range).
    pub(crate) fn from_checkpoint_metadata(
        entry_point: u64,
        base_addr: u64,
        memory_size: usize,
        signature: Option<SignatureInfo>,
        tohost: Option<u64>,
        fromhost: Option<u64>,
        checkpoint_manifest_sha256: Option<[u8; 32]>,
    ) -> Self {
        Self {
            entry_point,
            base_addr,
            memory_size,
            segments: Vec::new(),
            signature,
            tohost,
            fromhost,
            checkpoint_manifest_sha256,
        }
    }

    pub(crate) fn checkpoint_manifest_digest(&self) -> Option<[u8; 32]> {
        self.checkpoint_manifest_sha256
    }

    /// Construct a [`LoadImage`] from a flat raw binary (e.g. OpenSBI `fw_jump.bin`)
    /// placed at `base_addr` with execution starting at `entry_point`.
    pub fn from_raw_binary(
        base_addr: u64,
        entry_point: u64,
        bytes: &[u8],
    ) -> Result<Self, ElfError> {
        if bytes.is_empty() {
            return Err(ElfError::InvalidSegmentMemSize);
        }
        let memory_size = bytes.len();
        base_addr
            .checked_add(memory_size as u64)
            .ok_or(ElfError::SegmentOutOfBounds)?;
        Ok(Self {
            entry_point,
            base_addr,
            memory_size,
            segments: vec![ImageSegment {
                guest_address: base_addr,
                physical_address: base_addr,
                flags: ElfPhFlags(0x7), // PF_R | PF_W | PF_X
                file_bytes: SegmentBytes::try_from_slice(bytes)?,
                zero_fill: 0,
            }],
            signature: None,
            tohost: None,
            fromhost: None,
            checkpoint_manifest_sha256: None,
        })
    }
    /// Parse using the existing ELF profile and memory-size/metadata rules.
    /// `p_vaddr` remains the placement address, as in the compatibility loader.
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        let loader = ElfLoader::load(&mut std::io::Cursor::new(data))?;
        let (base_addr, end) = loader.checked_memory_footprint()?;
        let size = end
            .checked_sub(base_addr)
            .and_then(u64::checked_next_power_of_two)
            .ok_or(ElfError::SegmentOutOfBounds)?
            .max(0x10000);
        let memory_size = usize::try_from(size).map_err(|_| ElfError::SegmentOutOfBounds)?;
        let mut validated = Vec::new();
        for segment in loader.load_segments() {
            loader.validate_segment_file_backing(segment)?;
            if segment.p_memsz == 0 {
                continue;
            }
            let offset =
                usize::try_from(segment.p_offset).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let filesz =
                usize::try_from(segment.p_filesz).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let memsz =
                usize::try_from(segment.p_memsz).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let mem_offset = segment
                .p_vaddr
                .checked_sub(base_addr)
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or(ElfError::SegmentOutOfBounds)?;
            if mem_offset
                .checked_add(memsz)
                .is_none_or(|end| end > memory_size)
            {
                return Err(ElfError::SegmentOutOfBounds);
            }
            let end = offset
                .checked_add(filesz)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            if end > data.len() {
                return Err(ElfError::SegmentOutOfBounds);
            }
            let zero_fill = memsz
                .checked_sub(filesz)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            validated.push((segment, offset, filesz, zero_fill));
        }

        let file_ranges = ElfLoader::coalesce_file_ranges(loader.load_segments())?;
        let mut total_packed = 0usize;
        let mut packed_intervals = Vec::with_capacity(file_ranges.len());
        for (start, end) in file_ranges {
            let start = usize::try_from(start).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let end = usize::try_from(end).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let len = end.checked_sub(start).ok_or(ElfError::SegmentOutOfBounds)?;
            let packed_start = total_packed;
            total_packed = total_packed
                .checked_add(len)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            packed_intervals.push((start, end, packed_start));
        }

        let shared_backing = if total_packed == 0 {
            None
        } else {
            let mut backing = Vec::new();
            backing
                .try_reserve_exact(total_packed)
                .map_err(|_| ElfError::MemoryAllocationFailed)?;
            for &(start, end, _) in &packed_intervals {
                let slice = data.get(start..end).ok_or(ElfError::SegmentOutOfBounds)?;
                backing.extend_from_slice(slice);
            }
            Some(std::sync::Arc::new(backing))
        };

        let mut segments = Vec::with_capacity(validated.len());
        for (segment, offset, filesz, zero_fill) in validated {
            let file_bytes = if filesz == 0 {
                SegmentBytes::empty()
            } else {
                let backing = shared_backing
                    .as_ref()
                    .expect("non-empty segment implies shared backing");
                let idx = packed_intervals.partition_point(|&(start, _, _)| start <= offset);
                let (interval_start, interval_end, packed_start) = idx
                    .checked_sub(1)
                    .and_then(|i| packed_intervals.get(i).copied())
                    .ok_or(ElfError::SegmentOutOfBounds)?;
                let rel = offset
                    .checked_sub(interval_start)
                    .ok_or(ElfError::SegmentOutOfBounds)?;
                let seg_end = offset
                    .checked_add(filesz)
                    .ok_or(ElfError::SegmentOutOfBounds)?;
                if seg_end > interval_end {
                    return Err(ElfError::SegmentOutOfBounds);
                }
                let start = packed_start
                    .checked_add(rel)
                    .ok_or(ElfError::SegmentOutOfBounds)?;
                let end = start
                    .checked_add(filesz)
                    .ok_or(ElfError::SegmentOutOfBounds)?;
                SegmentBytes::from_shared(std::sync::Arc::clone(backing), start..end)
            };
            segments.push(ImageSegment {
                guest_address: segment.p_vaddr,
                physical_address: segment.p_paddr,
                flags: ElfPhFlags(segment.p_flags),
                file_bytes,
                zero_fill,
            });
        }
        Ok(Self {
            entry_point: loader.entry_point(),
            base_addr,
            memory_size,
            segments,
            signature: loader.signature_section().cloned(),
            tohost: loader.tohost_addr(),
            fromhost: loader.fromhost_addr(),
            checkpoint_manifest_sha256: None,
        })
    }
    pub fn entry_point(&self) -> u64 {
        self.entry_point
    }
    pub fn base_addr(&self) -> u64 {
        self.base_addr
    }
    pub fn memory_size(&self) -> usize {
        self.memory_size
    }
    pub fn segments(&self) -> &[ImageSegment] {
        &self.segments
    }
    pub fn signature(&self) -> Option<&SignatureInfo> {
        self.signature.as_ref()
    }
    pub fn tohost(&self) -> Option<u64> {
        self.tohost
    }
    pub fn fromhost(&self) -> Option<u64> {
        self.fromhost
    }
}

impl ElfLoader {
    /// Load ELF file from reader
    pub fn load<R: Read + Seek>(reader: &mut R) -> Result<Self, ElfError> {
        // Get file size first
        let file_size = reader
            .seek(SeekFrom::End(0))
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        // Rewind to start and read full 64-byte ELF header
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        let mut header_buf = [0u8; 64];
        reader
            .read_exact(&mut header_buf)
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        // Check magic number
        if &header_buf[0..4] != ELF_MAGIC {
            return Err(ElfError::InvalidMagic);
        }

        // Validate class (must be 64-bit for RV64)
        let class = match header_buf[4] {
            1 => ElfClass::Elf32,
            2 => ElfClass::Elf64,
            _ => return Err(ElfError::UnsupportedClass(header_buf[4])),
        };
        if class != ElfClass::Elf64 {
            return Err(ElfError::UnsupportedClass(header_buf[4]));
        }

        // Validate endianness
        let endian = match header_buf[5] {
            1 => ElfEndian::Little,
            2 => ElfEndian::Big,
            _ => return Err(ElfError::UnsupportedEndian(header_buf[5])),
        };
        if endian != ElfEndian::Little {
            return Err(ElfError::UnsupportedEndian(header_buf[5]));
        }

        // Validate version
        if header_buf[6] != 1 {
            return Err(ElfError::InvalidVersion(header_buf[6]));
        }

        // Parse ELF header
        let header = Self::parse_header(&header_buf, endian)?;

        // Validate ELF type (must be executable)
        let elf_type = match header.e_type {
            0 => ElfType::None,
            1 => ElfType::Rel,
            2 => ElfType::Exec,
            3 => ElfType::Dyn,
            4 => ElfType::Core,
            _ => return Err(ElfError::UnsupportedType(header.e_type)),
        };
        if elf_type != ElfType::Exec {
            return Err(ElfError::UnsupportedType(header.e_type));
        }

        // Validate machine (must be RISC-V)
        if header.e_machine != 243 {
            return Err(ElfError::UnsupportedMachine(header.e_machine));
        }

        // Read program headers
        let program_headers = Self::read_program_headers(reader, &header, file_size)?;

        // Find loadable segments
        let load_segments: Vec<Elf64Phdr> = program_headers
            .iter()
            .filter(|ph| {
                let p_type = ph.p_type;
                p_type == ElfPType::Load as u32
            })
            .copied()
            .collect();

        // Find signature, tohost, and fromhost sections/symbols
        let special = Self::find_special_sections(reader, &header, file_size)?;

        Ok(Self {
            header,
            entry_point: header.e_entry,
            program_headers,
            load_segments,
            signature_section: special.signature,
            tohost_addr: special.tohost,
            fromhost_addr: special.fromhost,
            file_size,
        })
    }

    /// Parse ELF header from buffer
    fn parse_header(buf: &[u8; 64], endian: ElfEndian) -> Result<Elf64Header, ElfError> {
        // Parse based on endianness
        let (
            e_type,
            e_machine,
            e_version,
            e_entry,
            e_phoff,
            e_shoff,
            e_flags,
            e_ehsize,
            e_phentsize,
            e_phnum,
            e_shentsize,
            e_shnum,
            e_shstrndx,
        ) = match endian {
            ElfEndian::Little => {
                let e_type = u16::from_le_bytes([buf[16], buf[17]]);
                let e_machine = u16::from_le_bytes([buf[18], buf[19]]);
                let e_version = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
                let e_entry = u64::from_le_bytes([
                    buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
                ]);
                let e_phoff = u64::from_le_bytes([
                    buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
                ]);
                let e_shoff = u64::from_le_bytes([
                    buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
                ]);
                let e_flags = u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]);
                let e_ehsize = u16::from_le_bytes([buf[52], buf[53]]);
                let e_phentsize = u16::from_le_bytes([buf[54], buf[55]]);
                let e_phnum = u16::from_le_bytes([buf[56], buf[57]]);
                let e_shentsize = u16::from_le_bytes([buf[58], buf[59]]);
                let e_shnum = u16::from_le_bytes([buf[60], buf[61]]);
                let e_shstrndx = u16::from_le_bytes([buf[62], buf[63]]);
                (
                    e_type,
                    e_machine,
                    e_version,
                    e_entry,
                    e_phoff,
                    e_shoff,
                    e_flags,
                    e_ehsize,
                    e_phentsize,
                    e_phnum,
                    e_shentsize,
                    e_shnum,
                    e_shstrndx,
                )
            }
            ElfEndian::Big => {
                let e_type = u16::from_be_bytes([buf[16], buf[17]]);
                let e_machine = u16::from_be_bytes([buf[18], buf[19]]);
                let e_version = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
                let e_entry = u64::from_be_bytes([
                    buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
                ]);
                let e_phoff = u64::from_be_bytes([
                    buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
                ]);
                let e_shoff = u64::from_be_bytes([
                    buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
                ]);
                let e_flags = u32::from_be_bytes([buf[48], buf[49], buf[50], buf[51]]);
                let e_ehsize = u16::from_be_bytes([buf[52], buf[53]]);
                let e_phentsize = u16::from_be_bytes([buf[54], buf[55]]);
                let e_phnum = u16::from_be_bytes([buf[56], buf[57]]);
                let e_shentsize = u16::from_be_bytes([buf[58], buf[59]]);
                let e_shnum = u16::from_be_bytes([buf[60], buf[61]]);
                let e_shstrndx = u16::from_be_bytes([buf[62], buf[63]]);
                (
                    e_type,
                    e_machine,
                    e_version,
                    e_entry,
                    e_phoff,
                    e_shoff,
                    e_flags,
                    e_ehsize,
                    e_phentsize,
                    e_phnum,
                    e_shentsize,
                    e_shnum,
                    e_shstrndx,
                )
            }
        };

        Ok(Elf64Header {
            e_ident_magic: [buf[0], buf[1], buf[2], buf[3]],
            e_ident_class: buf[4],
            e_ident_data: buf[5],
            e_ident_version: buf[6],
            e_ident_osabi: buf[7],
            e_ident_abiversion: buf[8],
            e_ident_pad: [buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15]],
            e_type,
            e_machine,
            e_version,
            e_entry,
            e_phoff,
            e_shoff,
            e_flags,
            e_ehsize,
            e_phentsize,
            e_phnum,
            e_shentsize,
            e_shnum,
            e_shstrndx,
        })
    }

    /// Read program headers
    fn read_program_headers<R: Read + Seek>(
        reader: &mut R,
        header: &Elf64Header,
        file_size: u64,
    ) -> Result<Vec<Elf64Phdr>, ElfError> {
        if header.e_phoff == 0 && header.e_phnum == 0 {
            return Ok(Vec::new());
        }
        if (header.e_phoff == 0) != (header.e_phnum == 0) || header.e_phnum == PN_XNUM {
            return Err(ElfError::InvalidPhOffset);
        }

        if header.e_phentsize < 56 {
            return Err(ElfError::InvalidPhEntrySize);
        }

        // Check program header bounds
        let ph_table_size = (header.e_phentsize as u64)
            .checked_mul(header.e_phnum as u64)
            .ok_or(ElfError::InvalidPhOffset)?;
        let ph_end = header
            .e_phoff
            .checked_add(ph_table_size)
            .ok_or(ElfError::InvalidPhOffset)?;
        if ph_end > file_size {
            return Err(ElfError::PhOutOfBounds);
        }

        let mut program_headers = Vec::with_capacity(header.e_phnum as usize);
        let mut buf = [0u8; 56];

        for i in 0..header.e_phnum {
            let offset = (i as u64)
                .checked_mul(header.e_phentsize as u64)
                .and_then(|rel| header.e_phoff.checked_add(rel))
                .ok_or(ElfError::InvalidPhOffset)?;
            reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| ElfError::IoError(e.to_string()))?;

            reader.read_exact(&mut buf).map_err(|e| {
                ElfError::IoError(format!("Failed to read program header {}: {}", i, e))
            })?;

            let phdr = Self::parse_program_header(&buf)?;
            program_headers.push(phdr);
        }

        Ok(program_headers)
    }

    /// Parse a program header from bytes
    fn parse_program_header(buf: &[u8]) -> Result<Elf64Phdr, ElfError> {
        if buf.len() < 56 {
            return Err(ElfError::InvalidPhEntrySize);
        }

        // ELF64 program header is 56 bytes
        let p_type = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let p_flags = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let p_offset = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let p_vaddr = u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ]);
        let p_paddr = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        let p_filesz = u64::from_le_bytes([
            buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
        ]);
        let p_memsz = u64::from_le_bytes([
            buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
        ]);
        let p_align = u64::from_le_bytes([
            buf[48], buf[49], buf[50], buf[51], buf[52], buf[53], buf[54], buf[55],
        ]);

        Ok(Elf64Phdr {
            p_type,
            p_flags,
            p_offset,
            p_vaddr,
            p_paddr,
            p_filesz,
            p_memsz,
            p_align,
        })
    }

    /// Find signature, tohost, and fromhost sections/symbols
    fn find_special_sections<R: Read + Seek>(
        reader: &mut R,
        header: &Elf64Header,
        file_size: u64,
    ) -> Result<SpecialSections, ElfError> {
        let mut signature_section = None;
        let mut tohost_addr = None;
        let mut fromhost_addr = None;
        let mut symtab_info: Option<(u64, u64, u64)> = None; // (offset, size, entsize)
        let mut strtab_info: Option<StringTableSpan> = None;

        // Preserve stripped ELFs without section headers; reject inconsistent
        // descriptors and unsupported extended section numbering.
        if header.e_shoff == 0 {
            if header.e_shnum != 0 || header.e_shstrndx != 0 {
                return Err(ElfError::InvalidShOffset);
            }
            if header.e_shentsize != 0 && header.e_shentsize < 64 {
                return Err(ElfError::InvalidShEntrySize);
            }
            return Ok(SpecialSections {
                signature: None,
                tohost: None,
                fromhost: None,
            });
        }
        if header.e_shnum == 0 || header.e_shnum >= SHN_LORESERVE || header.e_shstrndx == SHN_XINDEX
        {
            return Err(ElfError::InvalidShOffset);
        }

        if header.e_shentsize < 64 {
            return Err(ElfError::InvalidShEntrySize);
        }
        let sh_table_size = (header.e_shentsize as u64)
            .checked_mul(header.e_shnum as u64)
            .ok_or(ElfError::InvalidShOffset)?;
        let sh_table_end = header
            .e_shoff
            .checked_add(sh_table_size)
            .ok_or(ElfError::InvalidShOffset)?;
        if sh_table_end > file_size {
            return Err(ElfError::InvalidShOffset);
        }

        // Validate and locate `.shstrtab` without allocating the table.
        let Some(shstrtab) = (if header.e_shstrndx != 0 {
            Self::find_string_table_span(reader, header, file_size, header.e_shstrndx)?
        } else {
            None
        }) else {
            return Ok(SpecialSections {
                signature: None,
                tohost: None,
                fromhost: None,
            });
        };

        // Read section headers to find .signature, .tohost, .fromhost, .symtab, and .strtab
        let mut buf = [0u8; 64];
        let mut name_buf = [0u8; MAX_METADATA_NAME_BYTES];
        for i in 0..header.e_shnum {
            let offset = (i as u64)
                .checked_mul(header.e_shentsize as u64)
                .and_then(|rel| header.e_shoff.checked_add(rel))
                .ok_or(ElfError::InvalidShOffset)?;
            let sh_end = offset
                .checked_add(header.e_shentsize as u64)
                .ok_or(ElfError::InvalidShOffset)?;
            if sh_end > file_size {
                return Err(ElfError::InvalidShOffset);
            }

            reader
                .seek(SeekFrom::Start(offset))
                .map_err(|e| ElfError::IoError(e.to_string()))?;

            reader
                .read_exact(&mut buf)
                .map_err(|e| ElfError::IoError(e.to_string()))?;

            if let Some(section) = Self::parse_section_header(&buf)? {
                let Some(name) =
                    Self::read_strtab_name(reader, shstrtab, section.sh_name, &mut name_buf)?
                else {
                    continue;
                };
                const SHT_PROGBITS: u32 = 1;
                const SHT_SYMTAB: u32 = 2;
                const SHT_STRTAB: u32 = 3;
                const SHT_NOBITS: u32 = 8;
                const SHF_ALLOC: u64 = 0x2;
                match name {
                    ".signature" if section.sh_type == SHT_PROGBITS => {
                        signature_section = Some(SignatureInfo {
                            vaddr: section.sh_addr,
                            size: section.sh_size,
                            file_offset: section.sh_offset,
                        });
                    }
                    ".tohost" if section.sh_type == SHT_PROGBITS => {
                        tohost_addr = Some(section.sh_addr);
                    }
                    // Allocated `.fromhost` large enough for one 8-byte doubleword.
                    ".fromhost"
                        if (section.sh_flags & SHF_ALLOC) != 0
                            && (section.sh_type == SHT_PROGBITS
                                || section.sh_type == SHT_NOBITS)
                            && section.sh_size >= 8 =>
                    {
                        fromhost_addr = Some(section.sh_addr);
                    }
                    ".symtab" if section.sh_type == SHT_SYMTAB => {
                        symtab_info =
                            Some((section.sh_offset, section.sh_size, section.sh_entsize));
                    }
                    ".strtab" if section.sh_type == SHT_STRTAB => {
                        strtab_info = Some(StringTableSpan {
                            offset: section.sh_offset,
                            size: section.sh_size,
                        });
                    }
                    _ => {}
                }
            }
        }

        // Resolve any missing tohost/fromhost/signature symbol addresses from `.symtab`.
        // Standard RISC-V ELFs often place both `tohost` and `fromhost` inside `.tohost`,
        // and Sail/ACT4 ELFs mark the signature region with `begin_signature`/`end_signature`.
        if tohost_addr.is_none() || fromhost_addr.is_none() || signature_section.is_none() {
            if let (Some((sym_offset, sym_size, sym_entsize)), Some(strtab)) =
                (symtab_info, strtab_info)
            {
                let syms = Self::find_special_symbols(
                    reader,
                    file_size,
                    sym_offset,
                    sym_size,
                    sym_entsize,
                    strtab,
                )?;
                if tohost_addr.is_none() {
                    tohost_addr = syms.tohost;
                }
                if fromhost_addr.is_none() {
                    fromhost_addr = syms.fromhost;
                }
                if signature_section.is_none() {
                    if let (Some(begin), Some(end)) = (syms.begin_signature, syms.end_signature) {
                        if end >= begin {
                            signature_section = Some(SignatureInfo {
                                vaddr: begin,
                                size: end - begin,
                                file_offset: 0,
                            });
                        }
                    }
                }
            }
        }

        // Note: We don't set a default tohost or fromhost address here.
        // If the ELF doesn't define them, the caller chooses policy.

        Ok(SpecialSections {
            signature: signature_section,
            tohost: tohost_addr,
            fromhost: fromhost_addr,
        })
    }

    /// Find `tohost`, `fromhost`, `begin_signature`, and `end_signature` symbol
    /// addresses from `.symtab` using O(1) stack memory for string lookups.
    fn find_special_symbols<R: Read + Seek>(
        reader: &mut R,
        file_size: u64,
        sym_offset: u64,
        sym_size: u64,
        sym_entsize: u64,
        strtab: StringTableSpan,
    ) -> Result<SpecialSymbolAddrs, ElfError> {
        const SYM_ENTRY_SIZE: u64 = 24;
        let sym_stride = match sym_entsize {
            0 => SYM_ENTRY_SIZE,
            1..SYM_ENTRY_SIZE => return Err(ElfError::InvalidShEntrySize),
            size => size,
        };

        // Validate bounds with checked arithmetic
        let sym_end = sym_offset
            .checked_add(sym_size)
            .ok_or(ElfError::InvalidShOffset)?;
        let str_end = strtab
            .offset
            .checked_add(strtab.size)
            .ok_or(ElfError::InvalidShOffset)?;
        if sym_end > file_size || str_end > file_size {
            return Err(ElfError::InvalidShOffset);
        }
        if strtab.size == 0 {
            return Ok(SpecialSymbolAddrs::default());
        }

        let num_symbols = sym_size / sym_stride;
        let mut addrs = SpecialSymbolAddrs::default();
        let mut buf = [0u8; 24];
        let mut name_buf = [0u8; MAX_METADATA_NAME_BYTES];

        for i in 0..num_symbols {
            let entry_offset = i
                .checked_mul(sym_stride)
                .and_then(|rel| sym_offset.checked_add(rel))
                .ok_or(ElfError::InvalidShOffset)?;
            reader
                .seek(SeekFrom::Start(entry_offset))
                .map_err(|e| ElfError::IoError(e.to_string()))?;
            reader
                .read_exact(&mut buf)
                .map_err(|e| ElfError::IoError(e.to_string()))?;

            // Skip undefined (SHN_UNDEF) and extended-index (SHN_XINDEX) symbols.
            let st_name = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            let st_shndx = u16::from_le_bytes([buf[6], buf[7]]);
            if st_shndx == SHN_UNDEF || st_shndx == SHN_XINDEX {
                continue;
            }
            let st_value = u64::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);

            if let Some(name) = Self::read_strtab_name(reader, strtab, st_name, &mut name_buf)? {
                match name {
                    "tohost" if addrs.tohost.is_none() => addrs.tohost = Some(st_value),
                    "fromhost" if addrs.fromhost.is_none() => addrs.fromhost = Some(st_value),
                    "begin_signature" if addrs.begin_signature.is_none() => {
                        addrs.begin_signature = Some(st_value)
                    }
                    "end_signature" if addrs.end_signature.is_none() => {
                        addrs.end_signature = Some(st_value)
                    }
                    _ => {}
                }
                if addrs.tohost.is_some()
                    && addrs.fromhost.is_some()
                    && addrs.begin_signature.is_some()
                    && addrs.end_signature.is_some()
                {
                    break;
                }
            }
        }

        Ok(addrs)
    }

    /// Validate and locate the section-header string table (`.shstrtab`)
    /// without allocating or reading the table payload.
    fn find_string_table_span<R: Read + Seek>(
        reader: &mut R,
        header: &Elf64Header,
        file_size: u64,
        strtab_index: u16,
    ) -> Result<Option<StringTableSpan>, ElfError> {
        if header.e_shentsize < 64 {
            return Err(ElfError::InvalidShEntrySize);
        }
        if strtab_index >= header.e_shnum {
            return Err(ElfError::InvalidShOffset);
        }

        let strtab_sh_offset = (strtab_index as u64)
            .checked_mul(header.e_shentsize as u64)
            .and_then(|rel| header.e_shoff.checked_add(rel))
            .ok_or(ElfError::InvalidShOffset)?;
        let strtab_sh_end = strtab_sh_offset
            .checked_add(header.e_shentsize as u64)
            .ok_or(ElfError::InvalidShOffset)?;
        if strtab_sh_end > file_size {
            return Err(ElfError::InvalidShOffset);
        }

        reader
            .seek(SeekFrom::Start(strtab_sh_offset))
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        let mut sh_buf = [0u8; 64];
        reader
            .read_exact(&mut sh_buf)
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        let strtab_offset = u64::from_le_bytes([
            sh_buf[24], sh_buf[25], sh_buf[26], sh_buf[27], sh_buf[28], sh_buf[29], sh_buf[30],
            sh_buf[31],
        ]);
        let strtab_size = u64::from_le_bytes([
            sh_buf[32], sh_buf[33], sh_buf[34], sh_buf[35], sh_buf[36], sh_buf[37], sh_buf[38],
            sh_buf[39],
        ]);

        if strtab_offset == 0 || strtab_size == 0 {
            return Ok(None);
        }

        let strtab_end = strtab_offset
            .checked_add(strtab_size)
            .ok_or(ElfError::InvalidShOffset)?;
        if strtab_end > file_size {
            return Err(ElfError::InvalidShOffset);
        }

        Ok(Some(StringTableSpan {
            offset: strtab_offset,
            size: strtab_size,
        }))
    }

    /// Read a bounded NUL-terminated UTF-8 string from a validated string table
    /// span into `buf`. Strings longer than `buf.len()` return `Ok(None)`.
    fn read_strtab_name<'a, R: Read + Seek>(
        reader: &mut R,
        table: StringTableSpan,
        name_offset: u32,
        buf: &'a mut [u8; MAX_METADATA_NAME_BYTES],
    ) -> Result<Option<&'a str>, ElfError> {
        let rel = u64::from(name_offset);
        if rel >= table.size {
            return Ok(None);
        }
        let remaining = table.size - rel;
        let to_read = remaining.min(buf.len() as u64) as usize;
        let file_offset = table
            .offset
            .checked_add(rel)
            .ok_or(ElfError::InvalidShOffset)?;
        reader
            .seek(SeekFrom::Start(file_offset))
            .map_err(|e| ElfError::IoError(e.to_string()))?;
        reader
            .read_exact(&mut buf[..to_read])
            .map_err(|e| ElfError::IoError(e.to_string()))?;

        let Some(nul_pos) = buf[..to_read].iter().position(|&b| b == 0) else {
            return Ok(None);
        };
        Ok(std::str::from_utf8(&buf[..nul_pos]).ok())
    }

    /// Parse raw ELF64 section header fields.
    fn parse_section_header(buf: &[u8]) -> SectionHeaderResult {
        if buf.len() < 64 {
            return Ok(None);
        }

        let sh_name = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let sh_type = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let sh_flags = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let sh_addr = u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ]);
        let sh_offset = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        let sh_size = u64::from_le_bytes([
            buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
        ]);
        let sh_entsize = u64::from_le_bytes([
            buf[56], buf[57], buf[58], buf[59], buf[60], buf[61], buf[62], buf[63],
        ]);

        Ok(Some(ParsedSectionHeader {
            sh_name,
            sh_type,
            sh_flags,
            sh_addr,
            sh_offset,
            sh_size,
            sh_entsize,
        }))
    }

    /// Get entry point
    pub fn entry_point(&self) -> u64 {
        self.entry_point
    }

    /// Get loadable segments
    pub fn load_segments(&self) -> &[Elf64Phdr] {
        &self.load_segments
    }

    /// Get signature section info
    pub fn signature_section(&self) -> Option<&SignatureInfo> {
        self.signature_section.as_ref()
    }

    /// Get tohost address
    pub fn tohost_addr(&self) -> Option<u64> {
        self.tohost_addr
    }

    /// Get fromhost address
    pub fn fromhost_addr(&self) -> Option<u64> {
        self.fromhost_addr
    }

    /// Validate that a `PT_LOAD` segment's file-backed range is well-formed
    /// and lies within `self.file_size`.
    fn validate_segment_file_backing(&self, seg: &Elf64Phdr) -> Result<u64, ElfError> {
        if seg.p_filesz > seg.p_memsz {
            return Err(ElfError::InvalidSegmentFileSize);
        }
        let file_end = seg
            .p_offset
            .checked_add(seg.p_filesz)
            .ok_or(ElfError::SegmentOutOfBounds)?;
        if file_end > self.file_size {
            return Err(ElfError::SegmentOutOfBounds);
        }
        Ok(file_end)
    }

    /// Get total memory footprint (minimum required memory) across non-empty
    /// `PT_LOAD` segments.
    pub fn memory_footprint(&self) -> (u64, u64) {
        let mut min_addr: Option<u64> = None;
        let mut max_addr = 0u64;

        for seg in &self.load_segments {
            if seg.p_memsz == 0 {
                continue;
            }
            min_addr = Some(min_addr.map_or(seg.p_vaddr, |min| min.min(seg.p_vaddr)));
            let seg_end = seg.p_vaddr.saturating_add(seg.p_memsz);
            if seg_end > max_addr {
                max_addr = seg_end;
            }
        }

        min_addr.map_or((0, 0), |min| (min, max_addr))
    }

    /// Get total memory footprint (minimum required memory) across non-empty
    /// `PT_LOAD` segments, failing on overflowing segment ranges or invalid
    /// `p_filesz > p_memsz`.
    fn checked_memory_footprint(&self) -> Result<(u64, u64), ElfError> {
        let mut min_addr: Option<u64> = None;
        let mut max_addr = 0u64;

        for seg in &self.load_segments {
            if seg.p_filesz > seg.p_memsz {
                return Err(ElfError::InvalidSegmentFileSize);
            }
            let seg_end = seg
                .p_vaddr
                .checked_add(seg.p_memsz)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            if seg.p_memsz == 0 {
                continue;
            }
            min_addr = Some(min_addr.map_or(seg.p_vaddr, |min| min.min(seg.p_vaddr)));
            if seg_end > max_addr {
                max_addr = seg_end;
            }
        }

        Ok(min_addr.map_or((0, 0), |min| (min, max_addr)))
    }

    /// Coalesce non-empty `PT_LOAD` file ranges into sorted disjoint intervals.
    fn coalesce_file_ranges(segments: &[Elf64Phdr]) -> Result<Vec<(u64, u64)>, ElfError> {
        let mut ranges = Vec::new();
        for seg in segments {
            if seg.p_filesz == 0 {
                continue;
            }
            let end = seg
                .p_offset
                .checked_add(seg.p_filesz)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            ranges.push((seg.p_offset, end));
        }
        ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        Ok(merged)
    }

    /// Load all segments into memory
    /// Memory buffer should be allocated starting from the base address returned by memory_footprint()
    pub fn load_into_memory<R: Read + Seek>(
        &self,
        reader: &mut R,
        mem: &mut [u8],
    ) -> Result<(), ElfError> {
        let (base_addr, _) = self.checked_memory_footprint()?;

        let mut planned = Vec::with_capacity(self.load_segments.len());
        for seg in &self.load_segments {
            self.validate_segment_file_backing(seg)?;
            if seg.p_memsz == 0 {
                continue;
            }
            let mem_offset = seg
                .p_vaddr
                .checked_sub(base_addr)
                .and_then(|offset| usize::try_from(offset).ok())
                .ok_or(ElfError::SegmentOutOfBounds)?;
            let mem_size =
                usize::try_from(seg.p_memsz).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let file_size =
                usize::try_from(seg.p_filesz).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let mem_end = mem_offset
                .checked_add(mem_size)
                .ok_or(ElfError::SegmentOutOfBounds)?;
            if mem_end > mem.len() {
                return Err(ElfError::SegmentOutOfBounds);
            }
            planned.push((mem_offset, mem_end, seg.p_offset, file_size));
        }

        // Stage every coalesced file interval before mutating `mem` so any I/O
        // failure on a later segment leaves the entire caller buffer untouched.
        let file_ranges = Self::coalesce_file_ranges(&self.load_segments)?;
        let mut staged = Vec::with_capacity(file_ranges.len());
        for (start, end) in file_ranges {
            let len = usize::try_from(end - start).map_err(|_| ElfError::SegmentOutOfBounds)?;
            let mut buf = Vec::new();
            buf.try_reserve_exact(len)
                .map_err(|_| ElfError::MemoryAllocationFailed)?;
            buf.resize(len, 0);
            reader
                .seek(SeekFrom::Start(start))
                .map_err(|e| ElfError::IoError(e.to_string()))?;
            reader
                .read_exact(&mut buf)
                .map_err(|e| ElfError::IoError(e.to_string()))?;
            staged.push((start, buf));
        }

        for (mem_offset, mem_end, file_offset, file_size) in planned {
            if file_size > 0 {
                let idx = staged.partition_point(|&(start, _)| start <= file_offset) - 1;
                let (interval_start, ref buf) = staged[idx];
                let rel = usize::try_from(file_offset - interval_start)
                    .map_err(|_| ElfError::SegmentOutOfBounds)?;
                mem[mem_offset..mem_offset + file_size].copy_from_slice(&buf[rel..rel + file_size]);
            }
            mem[mem_offset + file_size..mem_end].fill(0);
        }
        Ok(())
    }
}

/// Load ELF file and return entry point and memory data
pub fn load_elf_file(data: &[u8]) -> Result<LoadedElf, ElfError> {
    let mut cursor = std::io::Cursor::new(data);
    let loader = ElfLoader::load(&mut cursor)?;

    let (base_addr, max_addr) = loader.checked_memory_footprint()?;
    for seg in loader.load_segments() {
        loader.validate_segment_file_backing(seg)?;
    }

    let mem_size = max_addr
        .checked_sub(base_addr)
        .and_then(u64::checked_next_power_of_two)
        .ok_or(ElfError::SegmentOutOfBounds)?
        .max(0x10000);
    if mem_size > MAX_COMPAT_ELF_MEMORY_BYTES {
        return Err(ElfError::MemoryAllocationFailed);
    }
    let mem_size = usize::try_from(mem_size).map_err(|_| ElfError::SegmentOutOfBounds)?;
    let mut mem = Vec::new();
    mem.try_reserve_exact(mem_size)
        .map_err(|_| ElfError::MemoryAllocationFailed)?;
    mem.resize(mem_size, 0);

    // Load segments - they will be placed at offset (p_vaddr - base_addr) in the buffer
    loader.load_into_memory(&mut cursor, &mut mem)?;

    Ok(LoadedElf {
        entry_point: loader.entry_point(),
        memory: mem,
        signature: loader.signature_section().cloned(),
        tohost: loader.tohost_addr(),
        base_addr, // Return base_addr for correct memory loading
    })
}

/// Convert virtual address to file offset for file-backed `PT_LOAD` bytes.
pub fn vaddr_to_offset(loader: &ElfLoader, vaddr: u64) -> Option<u64> {
    for seg in loader.load_segments() {
        if seg.p_filesz > seg.p_memsz || seg.p_vaddr.checked_add(seg.p_memsz).is_none() {
            continue;
        }
        if seg
            .p_offset
            .checked_add(seg.p_filesz)
            .is_none_or(|end| end > loader.file_size)
        {
            continue;
        }
        let Some(delta) = vaddr.checked_sub(seg.p_vaddr) else {
            continue;
        };
        if delta < seg.p_filesz {
            return seg.p_offset.checked_add(delta);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Create a minimal valid 64-bit ELF executable for testing
    fn create_test_elf() -> Vec<u8> {
        let mut elf = Vec::new();

        // ELF Header (64 bytes)
        // Magic + class + data + version + pad
        elf.extend_from_slice(b"\x7fELF"); // e_ident[0..4]
        elf.push(2); // e_ident[4] = ELFCLASS64
        elf.push(1); // e_ident[5] = ELFDATA2LSB (little endian)
        elf.push(1); // e_ident[6] = EV_CURRENT
        elf.push(0); // e_ident[7] = ELFOSABI_NONE
        elf.push(0); // e_ident[8] = abiversion
        elf.extend_from_slice(&[0u8; 7]); // e_ident[9..16] = padding

        // e_type = ET_EXEC (2)
        elf.extend_from_slice(&2u16.to_le_bytes());
        // e_machine = EM_RISCV (243)
        elf.extend_from_slice(&243u16.to_le_bytes());
        // e_version = 1
        elf.extend_from_slice(&1u32.to_le_bytes());
        // e_entry = 0x8000_0000
        elf.extend_from_slice(&0x8000_0000u64.to_le_bytes());
        // e_phoff = 64 (header size)
        elf.extend_from_slice(&64u64.to_le_bytes());
        // e_shoff = 0 (no section headers)
        elf.extend_from_slice(&0u64.to_le_bytes());
        // e_flags = 0
        elf.extend_from_slice(&0u32.to_le_bytes());
        // e_ehsize = 64
        elf.extend_from_slice(&64u16.to_le_bytes());
        // e_phentsize = 56 (Program header entry size for ELF64)
        elf.extend_from_slice(&56u16.to_le_bytes());
        // e_phnum = 2 (2 program headers)
        elf.extend_from_slice(&2u16.to_le_bytes());
        // e_shentsize = 0
        elf.extend_from_slice(&0u16.to_le_bytes());
        // e_shnum = 0
        elf.extend_from_slice(&0u16.to_le_bytes());
        // e_shstrndx = 0
        elf.extend_from_slice(&0u16.to_le_bytes());

        // Program Header 1: LOAD for .text
        // p_type = PT_LOAD (1)
        elf.extend_from_slice(&1u32.to_le_bytes());
        // p_flags = PF_X | PF_R (5)
        elf.extend_from_slice(&5u32.to_le_bytes());
        // p_offset = 0x100 (after headers)
        elf.extend_from_slice(&0x100u64.to_le_bytes());
        // p_vaddr = 0x8000_0000
        elf.extend_from_slice(&0x8000_0000u64.to_le_bytes());
        // p_paddr = 0x8000_0000
        elf.extend_from_slice(&0x8000_0000u64.to_le_bytes());
        // p_filesz = 0x100
        elf.extend_from_slice(&0x100u64.to_le_bytes());
        // p_memsz = 0x100
        elf.extend_from_slice(&0x100u64.to_le_bytes());
        // p_align = 0x1000
        elf.extend_from_slice(&0x1000u64.to_le_bytes());

        // Program Header 2: LOAD for .data
        // p_type = PT_LOAD (1)
        elf.extend_from_slice(&1u32.to_le_bytes());
        // p_flags = PF_R | PF_W (6)
        elf.extend_from_slice(&6u32.to_le_bytes());
        // p_offset = 0x200
        elf.extend_from_slice(&0x200u64.to_le_bytes());
        // p_vaddr = 0x8000_0100
        elf.extend_from_slice(&0x8000_0100u64.to_le_bytes());
        // p_paddr = 0x8000_0100
        elf.extend_from_slice(&0x8000_0100u64.to_le_bytes());
        // p_filesz = 0x100
        elf.extend_from_slice(&0x100u64.to_le_bytes());
        // p_memsz = 0x200 (includes BSS)
        elf.extend_from_slice(&0x200u64.to_le_bytes());
        // p_align = 0x1000
        elf.extend_from_slice(&0x1000u64.to_le_bytes());

        // Padding to reach 0x100 (headers are 64 + 112 = 176 bytes = 0xB0)
        elf.extend_from_slice(&[0u8; 0x100 - 176]);

        // .text segment data (0x100 bytes)
        elf.extend_from_slice(&[0x13u8; 0x100]); // nop instructions

        // Padding to reach 0x200 (already at 0x200, no padding needed)
        // elf.extend_from_slice(&[0u8; 0x100]);

        // .data segment data (0x100 bytes)
        elf.extend_from_slice(&[0x42u8; 0x100]);

        elf
    }

    #[test]
    fn test_elf_load() {
        let elf_data = create_test_elf();
        let mut cursor = Cursor::new(&elf_data);

        let loader = ElfLoader::load(&mut cursor).unwrap();

        assert_eq!(loader.entry_point(), 0x8000_0000);
        assert_eq!(loader.load_segments().len(), 2);

        let (min, max) = loader.memory_footprint();
        assert_eq!(min, 0x8000_0000);
        assert!(max > 0x8000_0200);
    }

    #[test]
    fn test_load_into_memory() {
        let elf_data = create_test_elf();
        let mut cursor = Cursor::new(&elf_data);

        let loader = ElfLoader::load(&mut cursor).unwrap();

        // Create memory buffer
        let mem_size = 0x10000;
        let mut mem = vec![0u8; mem_size];

        loader.load_into_memory(&mut cursor, &mut mem).unwrap();

        // Verify .text loaded at 0x8000_0000
        assert_eq!(mem[0], 0x13);
        assert_eq!(mem[0x100], 0x42);
    }

    #[test]
    fn test_load_elf_file_function() {
        let elf_data = create_test_elf();

        let loaded = load_elf_file(&elf_data).unwrap();

        assert_eq!(loaded.entry_point, 0x8000_0000);
        assert_eq!(loaded.base_addr, 0x8000_0000); // base_addr should be the minimum vaddr
                                                   // Memory should be large enough to hold all segments (0x300 bytes range)
        assert!(loaded.memory.len() >= 0x300);
        // Verify data was loaded correctly
        assert_eq!(loaded.memory[0], 0x13); // .text at offset 0
        assert_eq!(loaded.memory[0x100], 0x42); // .data at offset 0x100
        assert!(loaded.signature.is_none()); // No signature section in test ELF
        assert!(loaded.tohost.is_none()); // No tohost section in test ELF
    }

    /// Test tohost symbol parsing from real ELF file
    /// This test verifies that tohost symbol is correctly extracted from the symbol table
    #[test]
    fn test_tohost_symbol_from_elf() {
        // Read the actual test ELF file
        let elf_path = "tests/bare-metal-riscv-test/rv64i/add.elf";
        let elf_data = std::fs::read(elf_path);

        // Skip test if ELF file doesn't exist (e.g., not built yet)
        if elf_data.is_err() {
            eprintln!("Skipping test: {} not found", elf_path);
            return;
        }

        let elf_data = elf_data.unwrap();
        let loaded = load_elf_file(&elf_data).unwrap();

        // Verify entry point
        assert_eq!(loaded.entry_point, 0x8000_0000);
        assert_eq!(loaded.base_addr, 0x8000_0000);

        // Verify tohost address is correctly parsed from symbol table
        // Expected: 0x80001000 (from readelf -s output)
        assert!(
            loaded.tohost.is_some(),
            "tohost symbol should be found in the ELF file"
        );
        assert_eq!(
            loaded.tohost.unwrap(),
            0x8000_1000,
            "tohost address should be 0x80001000"
        );
    }

    #[test]
    fn test_fib_tohost_address() {
        // Test that fib.elf correctly parses tohost address from .tohost section
        let elf_path = "tests/bare-metal-riscv-test/rv64i/fib.elf";
        let elf_data = std::fs::read(elf_path);

        if elf_data.is_err() {
            eprintln!("Skipping test: {} not found", elf_path);
            return;
        }

        let elf_data = elf_data.unwrap();
        let loaded = load_elf_file(&elf_data).unwrap();

        // Verify entry point
        assert_eq!(loaded.entry_point, 0x8000_0000);
        assert_eq!(loaded.base_addr, 0x8000_0000);

        // Verify tohost address is correctly parsed from .tohost section
        assert!(
            loaded.tohost.is_some(),
            "tohost should be found in the ELF file"
        );
        assert_eq!(
            loaded.tohost.unwrap(),
            0x8000_1000,
            "tohost address should be 0x80001000 (from .tohost section)"
        );
    }

    fn build_sig_test_elf(
        begin_sym: u64,
        end_sym: u64,
        sig_section: Option<(u64, u64)>,
    ) -> Vec<u8> {
        let base_vaddr = 0x8000_0000u64;
        let ehsize = 64u64;
        let phentsize = 56u64;
        let code_off = 0x100u64;
        let code_len = 0x100u64;
        let shstrtab: &[u8] = if sig_section.is_some() {
            b"\0.text\0.symtab\0.strtab\0.shstrtab\0.signature\0"
        } else {
            b"\0.text\0.symtab\0.strtab\0.shstrtab\0"
        };
        let strtab = b"\0begin_signature\0end_signature\0";

        let sym_entry = |name_off: u32, shndx: u16, value: u64| -> [u8; 24] {
            let mut b = [0u8; 24];
            b[0..4].copy_from_slice(&name_off.to_le_bytes());
            b[6..8].copy_from_slice(&shndx.to_le_bytes());
            b[8..16].copy_from_slice(&value.to_le_bytes());
            b
        };
        let mut symtab = Vec::new();
        symtab.extend_from_slice(&[0u8; 24]); // STN_UNDEF
        symtab.extend_from_slice(&sym_entry(1, 1, begin_sym)); // begin_signature
        symtab.extend_from_slice(&sym_entry(17, 1, end_sym)); // end_signature

        let shstrtab_off = code_off + code_len;
        let strtab_off = shstrtab_off + shstrtab.len() as u64;
        let symtab_off = (strtab_off + strtab.len() as u64 + 7) & !7;
        let shoff = (symtab_off + symtab.len() as u64 + 7) & !7;
        let shnum: u16 = if sig_section.is_some() { 6 } else { 5 };

        let mut elf = Vec::new();
        // ELF header
        elf.extend_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
        elf.extend_from_slice(&[0u8; 8]);
        elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf.extend_from_slice(&0xf3u16.to_le_bytes()); // EM_RISCV
        elf.extend_from_slice(&1u32.to_le_bytes());
        elf.extend_from_slice(&base_vaddr.to_le_bytes());
        elf.extend_from_slice(&ehsize.to_le_bytes());
        elf.extend_from_slice(&shoff.to_le_bytes());
        elf.extend_from_slice(&0u32.to_le_bytes());
        elf.extend_from_slice(&(ehsize as u16).to_le_bytes());
        elf.extend_from_slice(&(phentsize as u16).to_le_bytes());
        elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
        elf.extend_from_slice(&64u16.to_le_bytes()); // e_shentsize
        elf.extend_from_slice(&shnum.to_le_bytes()); // e_shnum
        elf.extend_from_slice(&4u16.to_le_bytes()); // e_shstrndx = 4

        // PT_LOAD
        elf.extend_from_slice(&1u32.to_le_bytes());
        elf.extend_from_slice(&7u32.to_le_bytes());
        elf.extend_from_slice(&code_off.to_le_bytes());
        elf.extend_from_slice(&base_vaddr.to_le_bytes());
        elf.extend_from_slice(&base_vaddr.to_le_bytes());
        elf.extend_from_slice(&code_len.to_le_bytes());
        elf.extend_from_slice(&code_len.to_le_bytes());
        elf.extend_from_slice(&0x1000u64.to_le_bytes());

        elf.resize(code_off as usize, 0);
        elf.extend_from_slice(&vec![0x13u8; code_len as usize]);
        elf.extend_from_slice(shstrtab);
        elf.extend_from_slice(strtab);
        elf.resize(symtab_off as usize, 0);
        elf.extend_from_slice(&symtab);
        elf.resize(shoff as usize, 0);

        let push_sh = |buf: &mut Vec<u8>,
                       name: u32,
                       sh_type: u32,
                       flags: u64,
                       addr: u64,
                       off: u64,
                       size: u64| {
            buf.extend_from_slice(&name.to_le_bytes());
            buf.extend_from_slice(&sh_type.to_le_bytes());
            buf.extend_from_slice(&flags.to_le_bytes());
            buf.extend_from_slice(&addr.to_le_bytes());
            buf.extend_from_slice(&off.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&8u64.to_le_bytes());
            buf.extend_from_slice(&0u64.to_le_bytes());
        };
        push_sh(&mut elf, 0, 0, 0, 0, 0, 0); // 0: NULL
        push_sh(&mut elf, 1, 1, 6, base_vaddr, code_off, code_len); // 1: .text
        push_sh(&mut elf, 7, 2, 0, 0, symtab_off, symtab.len() as u64); // 2: .symtab
        push_sh(&mut elf, 15, 3, 0, 0, strtab_off, strtab.len() as u64); // 3: .strtab
        push_sh(&mut elf, 23, 3, 0, 0, shstrtab_off, shstrtab.len() as u64); // 4: .shstrtab
        if let Some((sec_addr, sec_size)) = sig_section {
            push_sh(&mut elf, 33, 1, 3, sec_addr, code_off, sec_size); // 5: .signature
        }
        elf
    }

    #[test]
    fn test_begin_end_signature_symbols_fallback() {
        let elf = build_sig_test_elf(0x8000_0080, 0x8000_00a0, None);
        let loaded = load_elf_file(&elf).unwrap();
        let sig = loaded.signature.expect("begin/end_signature discovered");
        assert_eq!(sig.vaddr, 0x8000_0080);
        assert_eq!(sig.size, 0x20);
    }

    #[test]
    fn test_signature_section_overrides_begin_end_symbols() {
        let elf = build_sig_test_elf(0x8000_0080, 0x8000_00a0, Some((0x8000_0040, 0x10)));
        let loaded = load_elf_file(&elf).unwrap();
        let sig = loaded.signature.expect(".signature section discovered");
        assert_eq!(sig.vaddr, 0x8000_0040);
        assert_eq!(sig.size, 0x10);
    }

    #[test]
    fn test_inverted_begin_end_signature_symbols_ignored() {
        let elf = build_sig_test_elf(0x8000_00a0, 0x8000_0080, None);
        let loaded = load_elf_file(&elf).unwrap();
        assert!(loaded.signature.is_none());
    }
}
