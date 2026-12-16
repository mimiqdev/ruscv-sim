//! Unit tests for ADR-0005 E1: extension registry, base oracle, space/length/budget validation.

use super::oracle::{
    bounded_turn_transaction_limit, find_base_encoding_collision, is_base_csr_occupied,
    is_custom_csr_address, worst_case_fetch_transactions,
};
use super::*;
use crate::isa::MaxPagingMode;
use crate::machine::IsaProfile;

#[derive(Debug)]
struct DummyExt {
    desc: ExtensionDescriptor,
}

impl DummyExt {
    fn custom(
        name: &str,
        encodings: Vec<EncodingClaim>,
        csrs: Vec<CsrRange>,
        budget: TransactionBudget,
    ) -> Arc<dyn IsaExtension> {
        Arc::new(Self {
            desc: ExtensionDescriptor {
                id: ExtensionId::new(name, "1.0"),
                class: ExtensionClass::Custom,
                encodings,
                csrs,
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget,
            },
        })
    }

    fn draft(
        name: &str,
        encodings: Vec<EncodingClaim>,
        csrs: Vec<CsrRange>,
        budget: TransactionBudget,
        misa_bit: Option<u8>,
    ) -> Arc<dyn IsaExtension> {
        Arc::new(Self {
            desc: ExtensionDescriptor {
                id: ExtensionId::new(name, "0.1-draft"),
                class: ExtensionClass::StandardOrDraft {
                    spec_name: name.to_string(),
                    spec_version: "0.1".to_string(),
                    ratified: false,
                    misa_bit,
                },
                encodings,
                csrs,
                has_state: false,
                context_status: ContextStatusClass::None,
                program_buffer_eligible: true,
                budget,
            },
        })
    }
}

impl IsaExtension for DummyExt {
    fn descriptor(&self) -> &ExtensionDescriptor {
        &self.desc
    }
}

#[test]
fn disjoint_custom_and_draft_registration_succeeds() {
    let custom = DummyExt::custom(
        "vendor_a",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_000B)], // custom-0, funct7=0, funct3=0
        vec![CsrRange::inclusive(0x800, 0x803)],
        TransactionBudget {
            max_data_translations: 1,
            max_data_transactions: 1,
        },
    );
    let draft = DummyExt::draft(
        "p_draft",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)], // OP major opcode, unclaimed funct7=0x02, funct3=0
        vec![CsrRange::single(0x7A0)],                         // Sdtrig-like standard CSR
        TransactionBudget::ZERO,
        None,
    );

    let reg = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![custom, draft],
    )
    .expect("disjoint custom + draft extensions must compose");
    assert_eq!(reg.len(), 2);
    assert_ne!(reg.composed_misa() & crate::csr::MISA_X_BIT, 0);
    assert_eq!(reg.lookup_csr_owner(0x800), Some(0));
    assert_eq!(reg.lookup_csr_owner(0x7A0), Some(1));
    assert_eq!(reg.lookup_csr_owner(0x804), None);
}

#[test]
fn draft_extension_alone_leaves_misa_x_clear() {
    let draft = DummyExt::draft(
        "p_draft",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    let reg = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![draft],
    )
    .unwrap();
    assert_eq!(reg.composed_misa() & crate::csr::MISA_X_BIT, 0);
    assert_eq!(reg.composed_misa(), IsaProfile::Rv64imafdc.misa_value());
}

#[test]
fn rejects_custom_opcode_outside_custom_0_to_3() {
    // Attempt to claim unclaimed OP sub-encoding as Custom (not StandardOrDraft).
    let bad_op = DummyExt::custom(
        "bad_op",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)],
        vec![],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![bad_op]
        ),
        Err(ExtensionConfigError::CustomOpcodeOutOfSpace { .. })
    ));

    // Attempt to claim disabled FP opcode (FLW) on rv64ima as Custom.
    let bad_disabled_fp = DummyExt::custom(
        "bad_fp",
        vec![EncodingClaim::new_32(0x0000_707F, 0x0000_2007)],
        vec![],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64ima,
            CompositionRoute::Bounded,
            vec![bad_disabled_fp]
        ),
        Err(ExtensionConfigError::CustomOpcodeOutOfSpace { .. })
    ));

    // Attempt to claim RV64I HINT (ORI rd=x0) as Custom.
    let bad_hint = DummyExt::custom(
        "bad_hint",
        vec![EncodingClaim::new_32(0x0000_7FFF, 0x0000_6013)],
        vec![],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![bad_hint]
        ),
        Err(ExtensionConfigError::CustomOpcodeOutOfSpace { .. })
    ));
}

#[test]
fn rejects_custom_16bit_and_ialign32_16bit_and_mixed_length_masks() {
    // Custom 16-bit claim on RV64 is always rejected.
    let custom_16 = DummyExt::custom(
        "c16",
        vec![EncodingClaim::new_16(0xE003, 0x0000)],
        vec![],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![custom_16]
        ),
        Err(ExtensionConfigError::CustomCompressedNotAllowed { .. })
    ));

    // Standard/draft 16-bit claim on IALIGN=32 profile (rv64ima, rv64imafd) is rejected.
    // 0x0000 is illegal in RV64C (all-zeros), so pick an unclaimed 16-bit slot: 0x0000.
    let draft_16 = DummyExt::draft(
        "d16",
        vec![EncodingClaim::new_16(0xFFFF, 0x0000)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    for ialign32 in [IsaProfile::Rv64ima, IsaProfile::Rv64imafd] {
        assert!(matches!(
            ExtensionRegistry::build(ialign32, CompositionRoute::Bounded, vec![draft_16.clone()]),
            Err(ExtensionConfigError::CompressedOnIalign32 { .. })
        ));
    }

    // Mixed-length 16-bit mask allowing bits[1:0] == 0b11.
    let mixed_16 = DummyExt::draft(
        "mixed16",
        vec![EncodingClaim::new_16(0x0001, 0x0001)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![mixed_16]
        ),
        Err(ExtensionConfigError::InvalidLengthPrefix { .. })
    ));

    // Mixed-length 32-bit mask not constraining bits[1:0] == 0b11.
    let mixed_32_low2 = DummyExt::draft(
        "mixed32a",
        vec![EncodingClaim::new_32(0x0000_007E, 0x0000_000A)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![mixed_32_low2]
        ),
        Err(ExtensionConfigError::InvalidLengthPrefix { .. })
    ));

    // 32-bit mask allowing bits[4:2] == 0b111 (>32-bit length prefix).
    let mixed_32_gt32 = DummyExt::draft(
        "mixed32b",
        vec![EncodingClaim::new_32(0x0000_001F, 0x0000_001F)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![mixed_32_gt32]
        ),
        Err(ExtensionConfigError::InvalidLengthPrefix { .. })
    ));
}

#[test]
fn rejects_invalid_csr_space_debug_trigger_hvs_and_base_collisions() {
    // Custom CSR cannot claim debug/trigger CSRs 0x7A0..=0x7BF or standard CSRs.
    for addr in [0x7A0u16, 0x7B0, 0x300, 0x200] {
        let ext = DummyExt::custom(
            "bad_csr",
            vec![],
            vec![CsrRange::single(addr)],
            TransactionBudget::ZERO,
        );
        assert!(
            matches!(
                ExtensionRegistry::build(
                    IsaProfile::Rv64imafdc,
                    CompositionRoute::Bounded,
                    vec![ext]
                ),
                Err(ExtensionConfigError::CsrOutOfSpace { .. })
            ),
            "custom CSR {addr:#x} must be rejected"
        );
    }

    // Standard/draft cannot claim Debug Module CSRs 0x7B0..=0x7BF or H/VS CSRs (addr[9:8] == 0b10).
    for addr in [0x7B0u16, 0x7B3, 0x200, 0x600, 0xA00, 0xE00] {
        let ext = DummyExt::draft(
            "bad_std_csr",
            vec![],
            vec![CsrRange::single(addr)],
            TransactionBudget::ZERO,
            None,
        );
        assert!(
            matches!(
                ExtensionRegistry::build(
                    IsaProfile::Rv64imafdc,
                    CompositionRoute::Bounded,
                    vec![ext]
                ),
                Err(ExtensionConfigError::CsrOutOfSpace { .. })
            ),
            "standard/draft CSR {addr:#x} must be rejected"
        );
    }

    // Standard/draft cannot claim base-occupied CSR (e.g., mstatus 0x300 or fcsr 0x003 on FP profile).
    let base_csr = DummyExt::draft(
        "base_csr",
        vec![],
        vec![CsrRange::single(0x300)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![base_csr]
        ),
        Err(ExtensionConfigError::BaseCsrCollision { addr: 0x300, .. })
    ));

    // Standard/draft cannot claim base-occupied encoding (e.g., ADD or RV64I HINT ORI rd=x0).
    let base_add = DummyExt::draft(
        "base_add",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_0033)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![base_add]
        ),
        Err(ExtensionConfigError::BaseEncodingCollision { .. })
    ));

    let base_hint = DummyExt::draft(
        "base_hint",
        vec![EncodingClaim::new_32(0x0000_7FFF, 0x0000_6013)], // ORI rd=x0
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![base_hint]
        ),
        Err(ExtensionConfigError::BaseEncodingCollision { .. })
    ));
}

#[test]
fn rejects_pairwise_encoding_and_csr_overlap_regardless_of_order() {
    let a = DummyExt::custom(
        "ext_a",
        vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
        vec![CsrRange::single(0x800)],
        TransactionBudget::ZERO,
    );
    let b = DummyExt::custom(
        "ext_b",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0200_000B)], // overlaps ext_a
        vec![CsrRange::single(0x801)],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![a.clone(), b.clone()]
        ),
        Err(ExtensionConfigError::EncodingConflict { .. })
    ));
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![b, a]
        ),
        Err(ExtensionConfigError::EncodingConflict { .. })
    ));

    let c1 = DummyExt::custom(
        "csr_a",
        vec![],
        vec![CsrRange::inclusive(0x800, 0x805)],
        TransactionBudget::ZERO,
    );
    let c2 = DummyExt::custom(
        "csr_b",
        vec![],
        vec![CsrRange::single(0x803)],
        TransactionBudget::ZERO,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![c1, c2]
        ),
        Err(ExtensionConfigError::CsrConflict { addr: 0x803, .. })
    ));
}

#[test]
fn enforces_transaction_budget_on_bounded_routes_including_repeated_same_page_walks() {
    // ADR-0005 §6.1 example: three independent loads on one page on IALIGN=32 (rv64ima)
    // cost 6 + 3 * 5 + 3 = 24 > 18 -> MUST be rejected on bounded route!
    let three_loads = DummyExt::custom(
        "three_loads",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_000B)],
        vec![],
        TransactionBudget {
            max_data_translations: 3,
            max_data_transactions: 3,
        },
    );
    assert_eq!(worst_case_fetch_transactions(IsaProfile::Rv64ima), 6);
    assert_eq!(bounded_turn_transaction_limit(IsaProfile::Rv64ima), 18);
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64ima,
            CompositionRoute::Bounded,
            vec![three_loads.clone()]
        ),
        Err(ExtensionConfigError::TransactionBudgetExceeded {
            total: Some(24),
            limit: 18,
            ..
        })
    ));

    // Same extension on rva23-scalar (IALIGN=16 -> fetch 12, + 18 = 30 <= 33) succeeds!
    assert_eq!(worst_case_fetch_transactions(IsaProfile::Rva23Scalar), 12);
    assert_eq!(bounded_turn_transaction_limit(IsaProfile::Rva23Scalar), 33);
    assert!(ExtensionRegistry::build(
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        vec![three_loads.clone()]
    )
    .is_ok());

    // On unbounded native route, even over-budget extensions are allowed when explicitly requested.
    assert!(ExtensionRegistry::build(
        IsaProfile::Rv64ima,
        CompositionRoute::UnboundedNative,
        vec![three_loads]
    )
    .is_ok());

    // Resumable extension raises composition turn bound to 54 (RVV_BOUNDED_MAX_GUEST_TRANSACTIONS_PER_TURN)
    // for its own per-element budget and TurnCompletionBound::new_for_composition, while
    // scalar AtomicInstruction extensions still remain capped at 18 / 33.
    let resumable_ok = Arc::new(DummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("resumable_ok", "1.0"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: "RVV".into(),
                spec_version: "1.0".into(),
                ratified: true,
                misa_bit: Some(b'V' - b'A'),
            },
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_0057)
                .with_atomicity(ExecutionAtomicity::ElementResumable)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::VectorVs,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 2,
                max_data_transactions: 32,
            },
        },
    });
    let reg = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![resumable_ok],
    )
    .unwrap();
    assert!(reg.has_resumable_claims());
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_composition(IsaProfile::Rv64ima, Some(&reg)),
        54
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_composition(IsaProfile::Rv64imafdc, None),
        18
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_composition(IsaProfile::Rva23Scalar, None),
        33
    );
}

#[test]
fn base_oracle_distinguishes_profile_specific_encodings_and_csrs() {
    // FLW (LOAD-FP funct3=2): base-occupied on rv64imafd, NOT occupied on rv64ima.
    let flw_claim = EncodingClaim::new_32(0x0000_707F, 0x0000_2007);
    assert!(find_base_encoding_collision(IsaProfile::Rv64imafd, flw_claim).is_some());
    assert!(find_base_encoding_collision(IsaProfile::Rv64ima, flw_claim).is_none());

    // All RVA23 scalar extensions (including Zfhmin fmv.x.h, Zicbom cbo.zero, Zcb c.lbu,
    // Zcmop c.mop.1) are now plugin-owned rather than base-oracle occupied.
    let fmv_x_h_claim = EncodingClaim::new_32(0xFFF0_707F, 0xE400_0053);
    assert!(find_base_encoding_collision(IsaProfile::Rva23Scalar, fmv_x_h_claim).is_none());
    assert!(find_base_encoding_collision(IsaProfile::Rv64imafdc, fmv_x_h_claim).is_none());
    // Composing a conflicting claim on Rva23Scalar fails deterministically against the built-in plugin.
    let dup_fmv_x_h = DummyExt::draft(
        "dup-fmv-x-h",
        vec![fmv_x_h_claim],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rva23Scalar,
            CompositionRoute::Bounded,
            vec![dup_fmv_x_h]
        ),
        Err(ExtensionConfigError::EncodingConflict { .. })
    ));

    // Custom CSR ranges check.
    assert!(is_custom_csr_address(0x800));
    assert!(is_custom_csr_address(0xCC0));
    assert!(is_custom_csr_address(0x5C0));
    assert!(is_custom_csr_address(0x7C0));
    assert!(is_custom_csr_address(0xFC0));
    assert!(!is_custom_csr_address(0x7A0));
    assert!(!is_custom_csr_address(0x7B0));
    assert!(!is_custom_csr_address(0x300));

    // FP CSRs occupied iff profile has FP.
    assert!(is_base_csr_occupied(IsaProfile::Rv64imafd, 0x003));
    assert!(!is_base_csr_occupied(IsaProfile::Rv64ima, 0x003));
}

#[test]
fn rejects_draft_misa_bit_missing_spec_and_standard_claims_in_custom_space() {
    // Draft extension cannot claim a standard misa letter bit (ADR-0005 §2.1.7).
    let draft_with_misa = DummyExt::draft(
        "p_draft_misa",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)],
        vec![],
        TransactionBudget::ZERO,
        Some(15), // 'P' bit
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![draft_with_misa]
        ),
        Err(ExtensionConfigError::DraftMisaBitNotAllowed { bit: 15, .. })
    ));

    // Standard/draft extension must cite non-empty spec_name and spec_version.
    let missing_spec = Arc::new(DummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("no_spec", "0.1"),
            class: ExtensionClass::StandardOrDraft {
                spec_name: String::new(),
                spec_version: "0.1".to_string(),
                ratified: false,
                misa_bit: None,
            },
            encodings: vec![EncodingClaim::new_32(0xFE00_707F, 0x0400_0033)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: true,
            budget: TransactionBudget::ZERO,
        },
    });
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![missing_spec]
        ),
        Err(ExtensionConfigError::MissingSpecCitation { .. })
    ));

    // Standard/draft extension cannot claim custom-0..3 opcode space.
    let std_in_custom_op = DummyExt::draft(
        "std_custom_op",
        vec![EncodingClaim::new_32(0xFE00_707F, 0x0000_000B)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![std_in_custom_op]
        ),
        Err(ExtensionConfigError::StandardOpcodeInCustomSpace {
            example_opcode: 0x0B,
            ..
        })
    ));

    // Standard/draft extension cannot claim Privileged §2.1 custom CSR ranges.
    let std_in_custom_csr = DummyExt::draft(
        "std_custom_csr",
        vec![],
        vec![CsrRange::single(0x800)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build(
            IsaProfile::Rv64imafdc,
            CompositionRoute::Bounded,
            vec![std_in_custom_csr]
        ),
        Err(ExtensionConfigError::CsrOutOfSpace { addr: 0x800, .. })
    ));
}

fn linear_lookup_reference(
    registry: &ExtensionRegistry,
    raw: u32,
    length_bytes: u8,
) -> Option<MatchedExtension> {
    let target_len = if length_bytes == 2 {
        InstructionLength::Len16
    } else {
        InstructionLength::Len32
    };
    for (ext_index, ext) in registry.extensions().iter().enumerate() {
        for (claim_index, &claim) in ext.descriptor().encodings.iter().enumerate() {
            if claim.length == target_len && claim.matches(raw) {
                return Some(MatchedExtension {
                    ext_index,
                    claim_index,
                    claim,
                });
            }
        }
    }
    None
}

#[test]
fn indexed_lookup_instruction_matches_linear_scan_across_rvv_rva23_and_wildcard_claims() {
    // Registry 1: Rva23Scalar + RVV 1.0 + custom wildcard-opcode claim (mask does not fix bits 0..7).
    let wildcard_opcode_ext = DummyExt::custom(
        "wildcard-opcode",
        vec![EncodingClaim::new_32(0x0000_005F, 0x0000_000B)],
        vec![],
        TransactionBudget::ZERO,
    );
    let reg_rvv = ExtensionRegistry::build(
        IsaProfile::Rva23Scalar,
        CompositionRoute::Bounded,
        vec![super::rvv_extension_128(), wildcard_opcode_ext],
    )
    .expect("Rva23Scalar + RVV + wildcard custom-0/1 should compose");

    // Verify all declared claim match_bits (16-bit and 32-bit) and bit-flipped neighbors.
    for ext in reg_rvv.extensions() {
        for claim in &ext.descriptor().encodings {
            let len_bytes = match claim.length {
                InstructionLength::Len16 => 2,
                InstructionLength::Len32 => 4,
            };
            let base = claim.match_bits;
            assert_eq!(
                reg_rvv.lookup_instruction(base, len_bytes),
                linear_lookup_reference(&reg_rvv, base, len_bytes),
                "mismatch at claim match_bits={base:#010x}"
            );
            for bit in 0..32 {
                let probe = base ^ (1u32 << bit);
                assert_eq!(
                    reg_rvv.lookup_instruction(probe, len_bytes),
                    linear_lookup_reference(&reg_rvv, probe, len_bytes),
                    "mismatch at probe={probe:#010x} (base={base:#010x}, bit={bit})"
                );
            }
        }
    }

    // Sweep OP-V (0x57) space across all funct3, funct6, vm, and representative vs1/vs2 values.
    for funct3 in 0u32..8 {
        for funct6 in 0u32..64 {
            for vm in 0u32..2 {
                for vs1 in [0u32, 1, 2, 7, 16, 17, 31] {
                    for vs2 in [0u32, 1, 15, 31] {
                        let raw = (funct6 << 26)
                            | (vm << 25)
                            | (vs2 << 20)
                            | (vs1 << 15)
                            | (funct3 << 12)
                            | (3 << 7)
                            | 0x57;
                        assert_eq!(
                            reg_rvv.lookup_instruction(raw, 4),
                            linear_lookup_reference(&reg_rvv, raw, 4),
                            "OP-V mismatch at raw={raw:#010x}"
                        );
                    }
                }
            }
        }
    }

    // Sweep wildcard-opcode custom space (0x0B and 0x2B) and unrelated opcodes.
    for opcode in [0x07u32, 0x0B, 0x13, 0x27, 0x2B, 0x33, 0x53, 0x57, 0x73] {
        for funct3 in 0u32..8 {
            let raw = (0x1234 << 15) | (funct3 << 12) | (5 << 7) | opcode;
            assert_eq!(
                reg_rvv.lookup_instruction(raw, 4),
                linear_lookup_reference(&reg_rvv, raw, 4),
                "opcode={opcode:#04x} raw={raw:#010x}"
            );
        }
    }

    // Registry 2: standard/draft 0x57 claim whose mask does not fix all 3 bits of funct3 -> fallback bucket.
    let partial_opv_ext = DummyExt::draft(
        "partial-opv",
        vec![EncodingClaim::new_32(0x0000_307F, 0x0000_0057)],
        vec![],
        TransactionBudget::ZERO,
        None,
    );
    let reg_partial_opv = ExtensionRegistry::build(
        IsaProfile::Rv64imafdc,
        CompositionRoute::Bounded,
        vec![partial_opv_ext],
    )
    .expect("custom partial-funct3 0x57 claim should compose");
    for funct3 in 0u32..8 {
        let raw = (funct3 << 12) | 0x57;
        assert_eq!(
            reg_partial_opv.lookup_instruction(raw, 4),
            linear_lookup_reference(&reg_partial_opv, raw, 4),
            "partial-opv mismatch for funct3={funct3}"
        );
    }
}

#[test]
fn rvv_state_in_place_undo_commit_and_rollback_preserve_exact_state() {
    let mut state = RvvState::new_validated(256);
    assert!(state.supports_in_place_undo());

    // Seed non-zero register and CSR baseline across all 32 registers.
    for reg in 0u8..32 {
        let fill = [reg.wrapping_mul(17).wrapping_add(1); 32];
        state.write_vreg(reg, &fill);
    }
    state.set_vstart(3);
    state.set_vxsat(true);
    state.set_vxrm(2);
    state.set_vl_vtype(5, 0xD0);

    // Rollback outside active transaction is a no-op returning false.
    assert!(!state.rollback_undo());

    // 1. Rollback restores touched vregs (via vreg_mut and write_elem_*) and all 5 scalar CSRs.
    let before_rollback = state.clone();
    state.begin_undo();
    state.vreg_mut(0).fill(0xAA);
    state.write_elem_u8(5, 7, 0xEE);
    state.write_elem_u16(5, 17, 0xBEEF); // crosses into v6 (LMUL>1 style indexing)
    state.write_elem_u32(12, 3, 0xDEAD_C0DE);
    state.write_elem_u64(31, 2, 0x0123_4567_89AB_CDEF);
    state.write_elem_bytes(20, 1, 4, &[1, 2, 3, 4]);
    state.set_vstart(0);
    state.set_vxsat(false);
    state.set_vxrm(1);
    state.set_vl_vtype(11, 0xD8);
    assert_ne!(state, before_rollback);
    assert!(state.rollback_undo());
    assert_eq!(state, before_rollback);

    // 2. Commit preserves mutated vregs/CSRs and clears dirty mask cleanly.
    state.begin_undo();
    state.vreg_mut(3).fill(0x55);
    state.write_elem_u64(8, 1, 0xCAFE_BABE_1234_5678);
    state.set_vstart(0);
    state.set_vxsat(false);
    state.set_vl_vtype(9, 0xC8);
    state.commit_undo();
    let after_commit = state.clone();
    assert_eq!(after_commit.vstart(), 0);
    assert!(!after_commit.vxsat());
    assert_eq!(after_commit.vxrm(), 2);
    assert_eq!(after_commit.vl(), 9);
    assert_eq!(after_commit.vtype(), 0xC8);
    assert_eq!(after_commit.vreg(3), &[0x55; 32]);
    assert_eq!(after_commit.read_elem_u64(8, 1), 0xCAFE_BABE_1234_5678);

    // 3. Subsequent transaction after commit sees zero stale dirty bits and rolls back only new writes.
    state.begin_undo();
    state.vreg_mut(1).fill(0x99);
    state.set_vstart(4);
    assert!(state.rollback_undo());
    assert_eq!(state, after_commit);
    assert_eq!(state.vreg(3), &[0x55; 32]);
}

#[test]
fn hart_extension_in_place_undo_rolls_back_rvv_and_custom_fallback_on_failure_and_trap() {
    use std::any::Any;
    use std::sync::{Arc, Mutex};

    use crate::core::trap::ExceptionCause;
    use crate::core::{RiscvCore, StepOutcome};
    use crate::csr::mstatus;
    use crate::ext::rvv::{rvv_extension_128, RvvState};
    use crate::memory::{MemoryError, MemoryInterface, SimpleMemory};

    const BASE: u64 = 0x8000_0000;

    // 1. Custom stateful extension using default `clone_box()` fallback rolls back
    //    GPR, FPR, fcsr, mstatus, PC, and extension state atomically on trap.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CustomState(u64);
    impl ExtensionState for CustomState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }
    #[derive(Debug)]
    struct MutateThenTrapExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for MutateThenTrapExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CustomState(42))
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.write_gpr(11, 0xDEAD_BEEF);
            host.write_fpr(3, 0xCAFE_BABE);
            host.accrue_fflags(0x1f);
            host.set_next_pc(BASE + 0x100)?;
            host.state_mut()
                .as_any_mut()
                .downcast_mut::<CustomState>()
                .unwrap()
                .0 = 999;
            Err(ExtensionExecError::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: None,
            })
        }
    }

    let custom_ext = Arc::new(MutateThenTrapExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("mutate-trap", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let ram1 = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core1 = RiscvCore::new(ram1.clone(), ram1.clone());
    core1
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![custom_ext],
            CompositionRoute::Bounded,
        )
        .unwrap();
    core1.reset(BASE, BASE);
    core1
        .state_mut()
        .csr
        .write(crate::csr::machine::MTVEC, BASE + 0x400)
        .unwrap();
    core1
        .state_mut()
        .csr
        .write(crate::csr::machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core1.state_mut().regs[11] = 123;
    core1
        .state_mut()
        .fpr
        .write(3, crate::fpu::Fpr::from_bits(456));
    ram1.lock().unwrap().write_word(0, 0x0000_000B).unwrap();

    let t1 = core1.step_transition(true);
    assert!(matches!(t1.outcome, StepOutcome::TrapEntered(_)));
    assert_eq!(core1.state().regs[11], 123);
    assert_eq!(core1.state().fpr.read(3).bits(), 456);
    assert_eq!(core1.state().fcsr.read(), 0);
    assert_eq!(
        core1.state().csr.mstatus() & mstatus::FS,
        mstatus::FS_INITIAL
    );
    assert_eq!(
        core1
            .ext_state(0)
            .as_any()
            .downcast_ref::<CustomState>()
            .unwrap()
            .0,
        42
    );

    // 2. Real RvvExtension (`RvvState` in-place undo): UnknownCompletion after element 0..2
    //    writes rolls back `RvvState::vregs` without `CoreState::clone()`.
    struct InjectUnknownMem {
        inner: SimpleMemory,
        unknown_addr: u64,
    }
    impl MemoryInterface for InjectUnknownMem {
        fn read_byte(&self, addr: u64) -> Result<u8, MemoryError> {
            self.inner.read_byte(addr)
        }
        fn read_half(&self, addr: u64) -> Result<u16, MemoryError> {
            self.inner.read_half(addr)
        }
        fn read_word(&self, addr: u64) -> Result<u32, MemoryError> {
            if addr == self.unknown_addr {
                return Err(MemoryError::Unknown("injected unknown".into()));
            }
            self.inner.read_word(addr)
        }
        fn read_dword(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_dword(addr)
        }
        fn read_word_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_word_zext(addr)
        }
        fn read_half_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_half_zext(addr)
        }
        fn read_byte_zext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_byte_zext(addr)
        }
        fn read_word_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_word_sext(addr)
        }
        fn read_half_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_half_sext(addr)
        }
        fn read_byte_sext(&self, addr: u64) -> Result<u64, MemoryError> {
            self.inner.read_byte_sext(addr)
        }
        fn write_byte(&mut self, addr: u64, value: u8) -> Result<(), MemoryError> {
            self.inner.write_byte(addr, value)
        }
        fn write_half(&mut self, addr: u64, value: u16) -> Result<(), MemoryError> {
            self.inner.write_half(addr, value)
        }
        fn write_word(&mut self, addr: u64, value: u32) -> Result<(), MemoryError> {
            self.inner.write_word(addr, value)
        }
        fn write_dword(&mut self, addr: u64, value: u64) -> Result<(), MemoryError> {
            self.inner.write_dword(addr, value)
        }
        fn size(&self) -> usize {
            self.inner.size()
        }
    }

    let mut mem = InjectUnknownMem {
        inner: SimpleMemory::new(0x4000),
        unknown_addr: 0x1008,
    };
    mem.write_word(0, (0x0D0u32 << 20) | (7 << 12) | (5 << 7) | 0x57)
        .unwrap(); // vsetvli x5, x0, e32, m1, ta, ma
    mem.write_word(
        4,
        (0b010111u32 << 26) | (1 << 25) | (7 << 15) | (0b011 << 12) | (2 << 7) | 0x57,
    )
    .unwrap(); // vmv.v.i v2, 7
    mem.write_word(
        8,
        (1u32 << 25) | (10 << 15) | (0b110 << 12) | (2 << 7) | 0x07,
    )
    .unwrap(); // vle32.v v2, (x10)
    mem.write_word(0x1000, 0x1111_1111).unwrap();
    mem.write_word(0x1004, 0x2222_2222).unwrap();
    mem.write_word(0x1008, 0x3333_3333).unwrap();
    mem.write_word(0x100C, 0x4444_4444).unwrap();

    let ram2 = Arc::new(Mutex::new(mem));
    let mut core2 = RiscvCore::new(ram2.clone(), ram2);
    core2
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![rvv_extension_128()],
            CompositionRoute::Bounded,
        )
        .unwrap();
    core2.set_ram_window(BASE, 0x4000);
    core2.reset(BASE, BASE);
    core2
        .state_mut()
        .csr
        .write(crate::csr::machine::MSTATUS, mstatus::VS_INITIAL)
        .unwrap();
    core2.state_mut().regs[10] = BASE + 0x1000;

    assert!(matches!(
        core2.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert!(matches!(
        core2.step_outcome(),
        StepOutcome::InstructionRetired(_)
    ));
    assert!(matches!(
        core2.step_outcome(),
        StepOutcome::SimulatorFailure(_)
    ));
    let rvv = core2
        .ext_state(0)
        .as_any()
        .downcast_ref::<RvvState>()
        .unwrap();
    for elem in 0..4 {
        assert_eq!(rvv.read_elem_u32(2, elem), 7);
    }
    assert_eq!(rvv.vstart(), 0);
}

#[test]
fn in_place_undo_rolls_back_state_when_descriptor_claims_has_state_false() {
    use crate::core::trap::ExceptionCause;
    use crate::core::{RiscvCore, StepOutcome};
    use crate::csr::mstatus;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::any::Any;
    use std::sync::Mutex;

    const BASE: u64 = 0x8000_0000;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CustomState(u64);
    impl ExtensionState for CustomState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[derive(Debug)]
    struct MutateThenTrapFalseFlagExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for MutateThenTrapFalseFlagExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CustomState(42))
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.write_gpr(11, 0xDEAD_BEEF);
            host.write_fpr(3, 0xCAFE_BABE);
            host.accrue_fflags(0x1f);
            host.state_mut()
                .as_any_mut()
                .downcast_mut::<CustomState>()
                .unwrap()
                .0 = 999;
            Err(ExtensionExecError::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: None,
            })
        }
    }

    let custom_ext = Arc::new(MutateThenTrapFalseFlagExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("mutate-trap-has-state-false", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![custom_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(BASE, BASE);
    core.state_mut()
        .csr
        .write(crate::csr::machine::MTVEC, BASE + 0x400)
        .unwrap();
    core.state_mut()
        .csr
        .write(crate::csr::machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core.state_mut().regs[11] = 123;
    core.state_mut()
        .fpr
        .write(3, crate::fpu::Fpr::from_bits(456));
    ram.lock().unwrap().write_word(0, 0x0000_000B).unwrap();

    let t = core.step_transition(true);
    assert!(matches!(t.outcome, StepOutcome::TrapEntered(_)));
    assert_eq!(core.state().regs[11], 123);
    assert_eq!(core.state().fpr.read(3).bits(), 456);
    assert_eq!(core.state().fcsr.read(), 0);
    assert_eq!(
        core.state().csr.mstatus() & mstatus::FS,
        mstatus::FS_INITIAL
    );
    assert_eq!(
        core.ext_state(0)
            .as_any()
            .downcast_ref::<CustomState>()
            .unwrap()
            .0,
        42
    );
}

#[test]
fn cbo_delegated_trap_preserves_registers_mstatus_state_and_observation() {
    use crate::core::{RiscvCore, StepOutcome};
    use crate::csr::mstatus;
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::any::Any;
    use std::sync::Mutex;

    const BASE: u64 = 0x8000_0000;
    const OUTSIDE_RAM: u64 = BASE + 0x20000;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CustomState(u64);
    impl ExtensionState for CustomState {
        fn clone_box(&self) -> Box<dyn ExtensionState> {
            Box::new(self.clone())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    // Case A: `write_fpr` before `execute_cache_block_op`, then `write_gpr` after.
    // The sole-operation precheck rejects CBO before entering a trap and rolls back
    // all staged register/mstatus changes cleanly.
    #[derive(Debug)]
    struct PreFprThenCboExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for PreFprThenCboExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CustomState(42))
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.write_fpr(3, 203);
            let _ = host.execute_cache_block_op(CacheBlockOp::Zero, OUTSIDE_RAM);
            host.write_gpr(11, 0xDEAD_BEEF);
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext_a = Arc::new(PreFprThenCboExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("pre-fpr-cbo", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 1,
                max_data_transactions: 8,
            },
        },
    });
    let ram_a = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core_a = RiscvCore::new(ram_a.clone(), ram_a.clone());
    core_a
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![ext_a],
            CompositionRoute::UnboundedNative,
        )
        .unwrap();
    core_a.set_ram_window(BASE, 0x4000);
    core_a.reset(BASE, BASE);
    core_a
        .state_mut()
        .csr
        .write(crate::csr::machine::MTVEC, BASE + 0x400)
        .unwrap();
    core_a
        .state_mut()
        .csr
        .write(crate::csr::machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core_a.state_mut().regs[11] = 123;
    core_a
        .state_mut()
        .fpr
        .write(3, crate::fpu::Fpr::from_bits(456));
    ram_a.lock().unwrap().write_word(0, 0x0000_000B).unwrap();

    let ta = core_a.step_transition(true);
    assert!(matches!(ta.outcome, StepOutcome::SimulatorFailure(_)));
    assert_eq!(core_a.state().regs[11], 123);
    assert_eq!(core_a.state().fpr.read(3).bits(), 456);
    assert_eq!(core_a.state().fcsr.read(), 0);
    assert_eq!(
        core_a.state().csr.mstatus() & mstatus::FS,
        mstatus::FS_INITIAL
    );

    // Case B: `execute_cache_block_op` traps (delegated StoreAccessFault), and the
    // handler subsequently attempts `write_gpr`, `write_fpr`, `accrue_fflags`, and
    // `state_mut` before returning `Ok(Retired)`.
    #[derive(Debug)]
    struct CboTrapThenMutateExt {
        desc: ExtensionDescriptor,
    }
    impl IsaExtension for CboTrapThenMutateExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn init_state(&self) -> Box<dyn ExtensionState> {
            Box::new(CustomState(42))
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.execute_cache_block_op(CacheBlockOp::Zero, OUTSIDE_RAM)?;
            host.write_gpr(11, 0xDEAD_BEEF);
            host.write_fpr(3, 203);
            host.accrue_fflags(0x1f);
            host.state_mut()
                .as_any_mut()
                .downcast_mut::<CustomState>()
                .unwrap()
                .0 = 999;
            Ok(ExtensionExecOutcome::default())
        }
    }

    let ext_b = Arc::new(CboTrapThenMutateExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("cbo-trap-then-mutate", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: true,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 1,
                max_data_transactions: 8,
            },
        },
    });
    let ram_b = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core_b = RiscvCore::new(ram_b.clone(), ram_b.clone());
    core_b
        .compose_isa(
            IsaProfile::Rv64imafdc,
            vec![ext_b],
            CompositionRoute::UnboundedNative,
        )
        .unwrap();
    core_b.set_ram_window(BASE, 0x4000);
    core_b.reset(BASE, BASE);
    core_b
        .state_mut()
        .csr
        .write(crate::csr::machine::MTVEC, BASE + 0x400)
        .unwrap();
    core_b
        .state_mut()
        .csr
        .write(crate::csr::machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core_b.state_mut().regs[11] = 123;
    core_b
        .state_mut()
        .fpr
        .write(3, crate::fpu::Fpr::from_bits(456));
    ram_b.lock().unwrap().write_word(0, 0x0000_000B).unwrap();

    let tb = core_b.step_transition(true);
    assert!(matches!(tb.outcome, StepOutcome::TrapEntered(_)));
    let Some(crate::core::observation::Observation::Trap(record)) = tb.observation else {
        panic!("expected Trap observation, got {:?}", tb.observation);
    };
    assert!(record.effects.fpr.is_empty());
    assert!(record.effects.gpr.is_empty());
    assert!(record.effects.fcsr.is_none());
    assert_eq!(core_b.state().regs[11], 123);
    assert_eq!(core_b.state().fpr.read(3).bits(), 456);
    assert_eq!(core_b.state().fcsr.read(), 0);
    assert_eq!(
        core_b.state().csr.mstatus() & mstatus::FS,
        mstatus::FS_INITIAL
    );
    assert_eq!(
        core_b
            .ext_state(0)
            .as_any()
            .downcast_ref::<CustomState>()
            .unwrap()
            .0,
        42
    );
}

#[test]
fn paging_mode_parameterizes_fetch_data_and_turn_transaction_limits() {
    use crate::isa::MaxPagingMode;

    // Sv39 bounds preserve exact ADR-0004 values (18 / 33 / 54).
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv39),
        6
    );
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv39
        ),
        12
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv39),
        18
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv39
        ),
        33
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_with_resumable_and_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv39,
            true
        ),
        54
    );

    // Sv48 bounds: w = 6 (14 fetch compressed, 21 / 37 / 58 turn limits).
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv48),
        7
    );
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv48
        ),
        14
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv48),
        21
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv48
        ),
        37
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_with_resumable_and_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv48,
            true
        ),
        58
    );

    // Sv57 bounds: w = 7 (16 fetch compressed, 24 / 41 / 62 turn limits).
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv57),
        8
    );
    assert_eq!(
        oracle::worst_case_fetch_transactions_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv57
        ),
        16
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(IsaProfile::Rv64ima, MaxPagingMode::Sv57),
        24
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv57
        ),
        41
    );
    assert_eq!(
        oracle::bounded_turn_transaction_limit_with_resumable_and_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv57,
            true
        ),
        62
    );

    // RVV (2*w + 32 data) + Rva23Scalar (Sv57 default) passes ExtensionRegistry::build cleanly: 16 + 46 = 62 <= 62.
    let rvv_reg = ExtensionRegistry::build_with_paging(
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv57,
        CompositionRoute::Bounded,
        vec![crate::ext::rvv_extension_128()],
    )
    .expect("RVV 1.0 fits exact 62-transaction Sv57 bound");
    assert_eq!(
        oracle::bounded_turn_transaction_limit_for_composition_with_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv57,
            Some(&rvv_reg),
        ),
        62
    );

    // One transaction over the Sv57 resumable bound (16 + 2*7 + 33 = 63 > 62) must be rejected.
    let over_budget = Arc::new(DummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.over.sv57", "0.1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_000B)
                .with_atomicity(ExecutionAtomicity::ElementResumable)
                .with_memory_access()],
            csrs: Vec::new(),
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 2,
                max_data_transactions: 33,
            },
        },
    });
    assert!(matches!(
        ExtensionRegistry::build_with_paging(
            IsaProfile::Rva23Scalar,
            MaxPagingMode::Sv57,
            CompositionRoute::Bounded,
            vec![over_budget],
        ),
        Err(ExtensionConfigError::TransactionBudgetExceeded {
            total: Some(63),
            limit: 62,
            ..
        })
    ));
}

#[test]
fn set_max_paging_mode_revalidates_bounded_extension_registry() {
    use crate::isa::MaxPagingMode;

    // 4 data translations + 1 data tx:
    // - At Sv39 (Rva23Scalar): 12 + 4*5 + 1 = 33 <= 33 (accepted)
    // - At Sv57 (Rva23Scalar): 16 + 4*7 + 1 = 45 > 41 (rejected)
    let four_walk_ext = Arc::new(DummyExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("custom.four.walk", "0.1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_007F, 0x0000_000B).with_memory_access()],
            csrs: Vec::new(),
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget {
                max_data_translations: 4,
                max_data_transactions: 1,
            },
        },
    });

    let mem: Arc<std::sync::Mutex<dyn crate::memory::MemoryInterface + Send + Sync>> = Arc::new(
        std::sync::Mutex::new(crate::memory::SimpleMemory::new(0x1000)),
    );
    let mut core = crate::core::RiscvCore::new(mem.clone(), mem);
    core.compose_isa_with_paging(
        IsaProfile::Rva23Scalar,
        MaxPagingMode::Sv39,
        vec![four_walk_ext],
        CompositionRoute::Bounded,
    )
    .expect("fits Sv39 Rva23Scalar 33-transaction bound");
    assert_eq!(core.max_paging_mode(), MaxPagingMode::Sv39);

    let err = core
        .set_max_paging_mode(MaxPagingMode::Sv57)
        .expect_err("raising to Sv57 must revalidate and reject 45 > 41");
    assert!(matches!(
        err,
        ExtensionConfigError::TransactionBudgetExceeded {
            total: Some(45),
            limit: 41,
            ..
        }
    ));
    // Transactional rollback: capability remains Sv39.
    assert_eq!(core.max_paging_mode(), MaxPagingMode::Sv39);
    assert_eq!(core.state().csr.max_paging_mode(), MaxPagingMode::Sv39);
}

#[test]
fn stateen_and_sscofpmf_oracle_rejects_shadowed_csrs_only_when_enabled() {
    use crate::ext::oracle::is_base_csr_occupied_with_capabilities;
    use crate::isa::MaxPagingMode;

    for addr in [
        crate::csr::machine::MSTATEEN0,
        crate::csr::machine::MSTATEEN3,
        crate::csr::supervisor::SSTATEEN0,
        crate::csr::supervisor::SSTATEEN3,
    ] {
        assert!(!is_base_csr_occupied(IsaProfile::Rv64imafdc, addr));
        assert!(is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            true,
            false,
            addr
        ));
    }
    for addr in [
        crate::csr::supervisor::SCOUNTOVF,
        crate::csr::unprivileged::HPMCOUNTER3,
        crate::csr::unprivileged::HPMCOUNTER31,
    ] {
        assert!(!is_base_csr_occupied(IsaProfile::Rv64imafdc, addr));
        assert!(is_base_csr_occupied_with_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            true,
            addr
        ));
    }

    let stateen_ext = DummyExt::draft(
        "draft.stateen",
        Vec::new(),
        vec![CsrRange::single(crate::csr::supervisor::SSTATEEN0)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(ExtensionRegistry::build_with_privileged_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        false,
        CompositionRoute::Bounded,
        vec![stateen_ext.clone()],
    )
    .is_ok());
    assert!(matches!(
        ExtensionRegistry::build_with_privileged_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            false,
            true,
            false,
            CompositionRoute::Bounded,
            vec![stateen_ext],
        ),
        Err(ExtensionConfigError::BaseCsrCollision {
            addr: crate::csr::supervisor::SSTATEEN0,
            ..
        })
    ));

    let scountovf_ext = DummyExt::draft(
        "draft.scountovf",
        Vec::new(),
        vec![CsrRange::single(crate::csr::supervisor::SCOUNTOVF)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(ExtensionRegistry::build_with_privileged_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        false,
        CompositionRoute::Bounded,
        vec![scountovf_ext.clone()],
    )
    .is_ok());
    assert!(matches!(
        ExtensionRegistry::build_with_privileged_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            false,
            false,
            true,
            CompositionRoute::Bounded,
            vec![scountovf_ext],
        ),
        Err(ExtensionConfigError::BaseCsrCollision {
            addr: crate::csr::supervisor::SCOUNTOVF,
            ..
        })
    ));
}

#[test]
fn hypervisor_oracle_rejects_shadowed_csrs_and_sets_misa_h() {
    use crate::ext::oracle::is_base_csr_occupied_with_all_capabilities;
    use crate::isa::MaxPagingMode;

    for addr in [
        crate::csr::machine::MTINST,
        crate::csr::machine::MTVAL2,
        crate::csr::hypervisor::HSTATUS,
        crate::csr::hypervisor::HEDELEG,
        crate::csr::hypervisor::HIDELEG,
        crate::csr::hypervisor::HGATP,
        crate::csr::virtualization::VSSTATUS,
        crate::csr::virtualization::VSATP,
        crate::csr::virtualization::VSTIMECMP,
    ] {
        assert!(!is_base_csr_occupied_with_all_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            false,
            false,
            addr,
        ));
        assert!(is_base_csr_occupied_with_all_capabilities(
            IsaProfile::Rv64imafdc,
            false,
            false,
            true,
            addr,
        ));
    }

    let reg = ExtensionRegistry::build_with_all_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        false,
        true,
        CompositionRoute::Bounded,
        Vec::new(),
    )
    .unwrap();
    assert_ne!(reg.composed_misa() & crate::csr::MISA_H_BIT, 0);

    let custom_vs_ext = DummyExt::draft(
        "draft.hcsr",
        Vec::new(),
        vec![CsrRange::single(crate::csr::hypervisor::HSTATUS)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(matches!(
        ExtensionRegistry::build_with_all_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            false,
            false,
            false,
            false,
            CompositionRoute::Bounded,
            vec![custom_vs_ext.clone()],
        ),
        Err(ExtensionConfigError::CsrOutOfSpace {
            addr: crate::csr::hypervisor::HSTATUS,
            ..
        })
    ));
    assert!(matches!(
        ExtensionRegistry::build_with_all_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            false,
            false,
            false,
            true,
            CompositionRoute::Bounded,
            vec![custom_vs_ext],
        ),
        Err(ExtensionConfigError::BaseCsrCollision {
            addr: crate::csr::hypervisor::HSTATUS,
            ..
        })
    ));

    let mtval2_ext = DummyExt::draft(
        "draft.mtval2",
        Vec::new(),
        vec![CsrRange::single(crate::csr::machine::MTVAL2)],
        TransactionBudget::ZERO,
        None,
    );
    assert!(ExtensionRegistry::build_with_all_capabilities(
        IsaProfile::Rv64imafdc,
        MaxPagingMode::Sv39,
        false,
        false,
        false,
        false,
        CompositionRoute::Bounded,
        vec![mtval2_ext.clone()],
    )
    .is_ok());
    assert!(matches!(
        ExtensionRegistry::build_with_all_capabilities(
            IsaProfile::Rv64imafdc,
            MaxPagingMode::Sv39,
            false,
            false,
            false,
            true,
            CompositionRoute::Bounded,
            vec![mtval2_ext],
        ),
        Err(ExtensionConfigError::BaseCsrCollision {
            addr: crate::csr::machine::MTVAL2,
            ..
        })
    ));
}

#[test]
fn atomic_extension_rollback_in_vs_mode_restores_vsstatus_fs_and_sd() {
    use crate::core::{PrivilegeMode, RiscvCore, StepOutcome};
    use crate::csr::{machine, mstatus, virtualization};
    use crate::memory::{MemoryInterface, SimpleMemory};
    use std::sync::Mutex;

    const BASE: u64 = 0x8000_0000;

    #[derive(Debug)]
    struct VsTrapFpExt {
        desc: ExtensionDescriptor,
    }

    impl IsaExtension for VsTrapFpExt {
        fn descriptor(&self) -> &ExtensionDescriptor {
            &self.desc
        }
        fn execute(
            &self,
            _instr: ExtensionInstruction,
            host: &mut dyn ExtensionHost,
        ) -> Result<ExtensionExecOutcome, ExtensionExecError> {
            host.write_fpr(3, 0xCAFE_BABE);
            host.accrue_fflags(0x1f);
            Err(ExtensionExecError::Trap {
                cause: ExceptionCause::IllegalInstruction,
                tval: None,
            })
        }
    }

    let custom_ext = Arc::new(VsTrapFpExt {
        desc: ExtensionDescriptor {
            id: ExtensionId::new("vs-trap-fp-rollback", "1.0"),
            class: ExtensionClass::Custom,
            encodings: vec![EncodingClaim::new_32(0x0000_707F, 0x0000_000B)],
            csrs: vec![],
            has_state: false,
            context_status: ContextStatusClass::None,
            program_buffer_eligible: false,
            budget: TransactionBudget::ZERO,
        },
    });
    let ram = Arc::new(Mutex::new(SimpleMemory::new(0x4000)));
    let mut core = RiscvCore::new(ram.clone(), ram.clone());
    core.set_hypervisor(true).unwrap();
    core.compose_isa(
        IsaProfile::Rv64imafdc,
        vec![custom_ext],
        CompositionRoute::Bounded,
    )
    .unwrap();
    core.reset(BASE, BASE);
    core.write_csr_as_machine(machine::MTVEC, BASE + 0x400)
        .unwrap();
    core.write_csr_as_machine(machine::MSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core.write_csr_as_machine(virtualization::VSSTATUS, mstatus::FS_INITIAL)
        .unwrap();
    core.state_mut().privilege = PrivilegeMode::Supervisor;
    core.state_mut().virtualized = true;
    core.state_mut()
        .csr
        .set_privilege(PrivilegeMode::Supervisor);
    core.state_mut().csr.set_virtualized(true);
    core.state_mut()
        .fpr
        .write(3, crate::fpu::Fpr::from_bits(0x1234_5678));
    ram.lock().unwrap().write_word(0, 0x0000_000B).unwrap();

    let tr = core.step_transition(true);
    assert!(matches!(tr.outcome, StepOutcome::TrapEntered(_)));
    assert_eq!(core.state().fpr.read(3).bits(), 0x1234_5678);
    assert_eq!(core.state().fcsr.read(), 0);
    assert_eq!(
        core.state().csr.mstatus() & (mstatus::FS | mstatus::SD),
        mstatus::FS_INITIAL,
        "mstatus must remain FS=Initial, SD=0 after VS-mode extension trap rollback"
    );
    assert_eq!(
        core.state().csr.vsstatus() & (mstatus::FS | mstatus::SD),
        mstatus::FS_INITIAL,
        "vsstatus must remain FS=Initial, SD=0 after VS-mode extension trap rollback"
    );
}

#[test]
fn base_oracle_rejects_hypervisor_and_hypervisor_svinval_encodings_when_enabled() {
    let h_claims = [
        ("hfence.vvma", 0xFE00_7FFF, 0x2200_0073),
        ("hfence.gvma", 0xFE00_7FFF, 0x6200_0073),
        ("hlv.b", 0xFFF0_707F, 0x6000_4073),
        ("hlv.bu", 0xFFF0_707F, 0x6010_4073),
        ("hlv.h", 0xFFF0_707F, 0x6400_4073),
        ("hlv.hu", 0xFFF0_707F, 0x6410_4073),
        ("hlvx.hu", 0xFFF0_707F, 0x6430_4073),
        ("hlv.w", 0xFFF0_707F, 0x6800_4073),
        ("hlv.wu", 0xFFF0_707F, 0x6810_4073),
        ("hlvx.wu", 0xFFF0_707F, 0x6830_4073),
        ("hlv.d", 0xFFF0_707F, 0x6C00_4073),
        ("hsv.b", 0xFE00_7FFF, 0x6200_4073),
        ("hsv.h", 0xFE00_7FFF, 0x6600_4073),
        ("hsv.w", 0xFE00_7FFF, 0x6A00_4073),
        ("hsv.d", 0xFE00_7FFF, 0x6E00_4073),
    ];
    for (name, mask, match_bits) in h_claims {
        let claim = EncodingClaim::new_32(mask, match_bits);
        assert!(
            oracle::find_base_encoding_collision_with_capabilities(
                IsaProfile::Rva23Scalar,
                false,
                false,
                claim,
            )
            .is_none(),
            "{name} must be free when hypervisor == false"
        );
        assert!(
            oracle::find_base_encoding_collision_with_capabilities(
                IsaProfile::Rva23Scalar,
                false,
                true,
                claim,
            )
            .is_some(),
            "{name} must collide when hypervisor == true"
        );
    }

    let hinval_claims = [
        ("hinval.vvma", 0xFE00_7FFF, 0x2600_0073),
        ("hinval.gvma", 0xFE00_7FFF, 0x6600_0073),
    ];
    for (name, mask, match_bits) in hinval_claims {
        let claim = EncodingClaim::new_32(mask, match_bits);
        for (svinval, hyp, expected_hit) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            let hit = oracle::find_base_encoding_collision_with_capabilities(
                IsaProfile::Rva23Scalar,
                svinval,
                hyp,
                claim,
            )
            .is_some();
            assert_eq!(hit, expected_hit, "{name} svinval={svinval} hyp={hyp}");
        }
    }
}

#[test]
fn adr0004_two_stage_paging_bounds_scale_for_hypervisor_and_preserve_non_h() {
    assert_eq!(
        MaxPagingMode::Sv39.max_walk_transactions_for_hypervisor(false),
        5
    );
    assert_eq!(
        MaxPagingMode::Sv48.max_walk_transactions_for_hypervisor(false),
        6
    );
    assert_eq!(
        MaxPagingMode::Sv57.max_walk_transactions_for_hypervisor(false),
        7
    );

    assert_eq!(
        MaxPagingMode::Sv39.max_walk_transactions_for_hypervisor(true),
        30
    );
    assert_eq!(
        MaxPagingMode::Sv48.max_walk_transactions_for_hypervisor(true),
        42
    );
    assert_eq!(
        MaxPagingMode::Sv57.max_walk_transactions_for_hypervisor(true),
        56
    );

    let cases = [
        (MaxPagingMode::Sv39, 62u64, 93u64, 133u64, 154u64),
        (MaxPagingMode::Sv48, 86u64, 129u64, 181u64, 202u64),
        (MaxPagingMode::Sv57, 114u64, 171u64, 237u64, 258u64),
    ];
    for (mode, exp_fetch, exp_base, exp_scalar, exp_rvv) in cases {
        assert_eq!(
            oracle::worst_case_fetch_transactions_for_paging_and_hypervisor(
                IsaProfile::Rv64imac,
                mode,
                true,
            ),
            exp_fetch
        );
        assert_eq!(
            oracle::bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
                IsaProfile::Rv64imac,
                mode,
                true,
                false,
            ),
            exp_base
        );
        assert_eq!(
            oracle::bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
                IsaProfile::Rva23Scalar,
                mode,
                true,
                false,
            ),
            exp_scalar
        );
        assert_eq!(
            oracle::bounded_turn_transaction_limit_with_resumable_and_paging_and_hypervisor(
                IsaProfile::Rva23U64,
                mode,
                true,
                true,
            ),
            exp_rvv
        );
    }

    // RVV still composes cleanly with hypervisor enabled under Sv39/Sv48/Sv57.
    for mode in [
        MaxPagingMode::Sv39,
        MaxPagingMode::Sv48,
        MaxPagingMode::Sv57,
    ] {
        ExtensionRegistry::build_with_all_capabilities(
            IsaProfile::Rva23U64,
            mode,
            true,
            true,
            true,
            true,
            CompositionRoute::Bounded,
            vec![],
        )
        .expect("Rva23U64 + H must fit exact two-stage bound");
    }
}
