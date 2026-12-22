//! JSON header records and canonical container constants for checkpoint files.
//!
//! All serde types live in the machine layer and are separate from the live
//! simulator structs; every header struct rejects unknown fields.

use serde::{Deserialize, Serialize};

pub(crate) const CHECKPOINT_MAGIC: &[u8; 8] = b"RSCVCKP1";
pub(crate) const CHECKPOINT_CONTAINER_VERSION: u32 = 1;
pub(crate) const CHECKPOINT_HEADER_VERSION: u32 = 1;

pub(crate) const BOARD_BOOT_ROM_SECTION_VERSION: u32 = 1;
pub(crate) const BOARD_BOOT_FLASH_SECTION_VERSION: u32 = 1;
pub(crate) const PLATFORM_FLAT_SECTION_VERSION: u32 = 1;
pub(crate) const RAM_SECTION_TAG: &str = "platform.ram";
pub(crate) const LR_WATCH_SECTION_TAG: &str = "platform.lr_watch";
pub(crate) const CLINT_SECTION_TAG: &str = "platform.clint";
pub(crate) const PLIC_SECTION_TAG: &str = "platform.plic";
pub(crate) const APLIC_SECTION_TAG: &str = "platform.aplic";
pub(crate) const HTIF_SECTION_TAG: &str = "platform.htif";
pub(crate) const FLAT_SECTION_TAG: &str = "platform.flat";
pub(crate) const SCHEDULER_SECTION_TAG: &str = "machine.scheduler";
pub(crate) const BOARD_BOOT_ROM_SECTION_TAG: &str = "board.boot_rom";
pub(crate) const BOARD_BOOT_FLASH_SECTION_TAG: &str = "board.boot_flash";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IrqRecord {
    pub(crate) local_irq_bit: u8,
    pub(crate) plic_source: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoardDeviceRecord {
    pub(crate) name: String,
    pub(crate) base: u64,
    pub(crate) size: u64,
    pub(crate) dma_policy: String,
    pub(crate) irq_bindings: Vec<IrqRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExtensionRecord {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) schema_version: u32,
    pub(crate) capability_fingerprint: String,
    pub(crate) origin: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VirtioBlkRecord {
    pub(crate) capacity_sectors: u64,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AiaRecord {
    pub(crate) mode: String,
    pub(crate) geilen: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EffectiveConfigRecord {
    pub(crate) platform: String,
    pub(crate) transport_native: bool,
    pub(crate) dmi: bool,
    pub(crate) quantum: u64,
    pub(crate) devices_none: bool,
    pub(crate) record_replay_active: bool,
    pub(crate) board_id: String,
    pub(crate) board_plic_num_sources: u32,
    pub(crate) board_secondary_hart_reset_policy: String,
    pub(crate) board_has_explicit_reset_policy: bool,
    pub(crate) board_reset_vector: Option<u64>,
    pub(crate) board_fixed_ram_base: Option<u64>,
    pub(crate) board_warm_reboot_on_syscon_reset: bool,
    pub(crate) board_boot_rom_len: Option<u64>,
    pub(crate) board_boot_rom_sha256: Option<String>,
    pub(crate) board_boot_flash_len: Option<u64>,
    pub(crate) board_boot_flash_sha256: Option<String>,
    pub(crate) board_boot_straps: u64,
    pub(crate) board_devices: Vec<BoardDeviceRecord>,
    pub(crate) num_harts: u32,
    pub(crate) smp_slice_turns: u64,
    pub(crate) max_consecutive_idle_jumps: u64,
    pub(crate) tick_period_fs: u64,
    pub(crate) secondary_hart_reset_policy: String,
    pub(crate) boot_regs: Option<[u64; 2]>,
    pub(crate) boot_a2: Option<u64>,
    pub(crate) reset_pc: u64,
    pub(crate) ram_base: u64,
    pub(crate) ram_size: u64,
    pub(crate) selected_tohost: u64,
    pub(crate) selected_fromhost: Option<u64>,
    pub(crate) image_and_blob_manifest_sha256: String,
    pub(crate) isa: String,
    pub(crate) max_paging_mode: String,
    pub(crate) pmp_entries: u8,
    pub(crate) pointer_masking: bool,
    pub(crate) svinval: bool,
    pub(crate) svnapot: bool,
    pub(crate) svade: bool,
    pub(crate) svadu: bool,
    pub(crate) ssstateen: bool,
    pub(crate) sscofpmf: bool,
    pub(crate) hypervisor: bool,
    pub(crate) rvv_enabled: bool,
    pub(crate) rvv_vlen: Option<u32>,
    pub(crate) rvv_zvbb: bool,
    pub(crate) rvv_zvfhmin: bool,
    pub(crate) allow_unbounded_native_extensions: bool,
    pub(crate) extensions: Vec<ExtensionRecord>,
    pub(crate) virtio_blk: Option<VirtioBlkRecord>,
    pub(crate) verbose: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) aia: Option<AiaRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignatureRecord {
    pub(crate) vaddr: u64,
    pub(crate) size: u64,
    pub(crate) file_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageMetadataRecord {
    pub(crate) entry_point: u64,
    pub(crate) base_addr: u64,
    pub(crate) memory_size: u64,
    pub(crate) tohost: Option<u64>,
    pub(crate) fromhost: Option<u64>,
    pub(crate) signature: Option<SignatureRecord>,
    pub(crate) manifest_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TriggerRecord {
    pub(crate) kind: String,
    pub(crate) virtual_time_target: Option<u64>,
    pub(crate) uart_pattern_hex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BoundaryRecord {
    pub(crate) virtual_time: u64,
    pub(crate) mtime: u64,
    pub(crate) completed_turns: Vec<u64>,
    pub(crate) retired_instructions: Vec<u64>,
    pub(crate) source_generation: u64,
    pub(crate) deferral_steps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SectionTableEntry {
    pub(crate) tag: String,
    pub(crate) schema_version: u32,
    pub(crate) length: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckpointHeader {
    pub(crate) header_version: u32,
    pub(crate) effective_config: EffectiveConfigRecord,
    pub(crate) image: ImageMetadataRecord,
    pub(crate) trigger: TriggerRecord,
    pub(crate) boundary: BoundaryRecord,
    pub(crate) sections: Vec<SectionTableEntry>,
}

pub(crate) fn bytes_to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(hex.len() / 2);
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let (pairs, _) = bytes.as_chunks::<2>();
    for pair in pairs {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}
