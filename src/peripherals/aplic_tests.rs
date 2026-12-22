use super::*;

const ROOT: AplicDomain = AplicDomain::Root;
const S: AplicDomain = AplicDomain::Supervisor;
const DOMAINCFG: u64 = 0x0000;
const SOURCECFG_BASE: u64 = 0x0004;
const MMSI_LOW: u64 = 0x1BC0;
const MMSI_HIGH: u64 = 0x1BC4;
const SMSI_LOW: u64 = 0x1BC8;
const SMSI_HIGH: u64 = 0x1BCC;
const SETIP: u64 = 0x1C00;
const SETIPNUM: u64 = 0x1CDC;
const IN_CLRIP: u64 = 0x1D00;
const CLRIPNUM: u64 = 0x1DDC;
const SETIE: u64 = 0x1E00;
const SETIENUM: u64 = 0x1EDC;
const CLRIE: u64 = 0x1F00;
const CLRIENUM: u64 = 0x1FDC;
const SETIPNUM_LE: u64 = 0x2000;
const SETIPNUM_BE: u64 = 0x2004;
const GENMSI: u64 = 0x3000;
const TARGET_BASE: u64 = 0x3000;
const IDC_BASE: u64 = 0x4000;

fn sourcecfg(sm: u8) -> u32 {
    u32::from(sm)
}

fn scfg_off(source: u32) -> u64 {
    SOURCECFG_BASE + (u64::from(source) - 1) * 4
}

fn target_off(source: u32) -> u64 {
    TARGET_BASE + u64::from(source) * 4
}

fn idc_off(hart: u32, reg: u64) -> u64 {
    IDC_BASE + u64::from(hart) * 32 + reg
}

fn clear_msi_outbox(app: &mut Aplic) -> Vec<AplicMsiRequest> {
    app.take_msi_requests()
}

fn configure_valid_msi(app: &mut Aplic) {
    // M base PPN 0x24000, LHXW=2, LHXS=0, HHXW=0, HHXS=0.
    app.write_guest_word(ROOT, MMSI_LOW, 0x0002_4000);
    app.write_guest_word(ROOT, MMSI_HIGH, 2 << 12);
    // S base PPN 0x28000, LHXS=3 (32 KiB stride), shares LHXW/HHXW/HHXS.
    app.write_guest_word(ROOT, SMSI_LOW, 0x0002_8000);
    app.write_guest_word(ROOT, SMSI_HIGH, 3 << 20);
}

fn pending_from_setip(app: &mut Aplic, domain: AplicDomain, source: u32) -> bool {
    (app.read_guest_word(domain, SETIP) >> source) & 1 != 0
}

fn in_clrip_bit(app: &mut Aplic, domain: AplicDomain, source: u32) -> bool {
    (app.read_guest_word(domain, IN_CLRIP) >> source) & 1 != 0
}

fn enable_source(app: &mut Aplic, domain: AplicDomain, source: u32) {
    app.write_guest_word(domain, SETIENUM, source);
}

fn set_wire(app: &mut Aplic, source: u32, high: bool) {
    app.apply_source_level(source, high);
}

fn reference_msi_address(
    domain: AplicDomain,
    m_low: u32,
    m_high: u32,
    s_low: u32,
    s_high: u32,
    hart: u16,
    guest: u8,
) -> u64 {
    let hhxs = u64::from((m_high >> 24) & 0x1F);
    let lhxs_m = u64::from((m_high >> 20) & 0x7);
    let hhxw = (m_high >> 16) & 0x7;
    let lhxw = (m_high >> 12) & 0xF;
    let hi = u64::from(hart & 0x3FFF);
    let g = (hi >> lhxw) & ((1u64 << hhxw) - 1);
    let h = hi & ((1u64 << lhxw) - 1);
    let (base, lhxs, guest) = if domain == ROOT {
        (
            u64::from(m_low) | (u64::from(m_high & 0xFFF) << 32),
            lhxs_m,
            0u64,
        )
    } else {
        (
            u64::from(s_low) | (u64::from(s_high & 0xFFF) << 32),
            u64::from((s_high >> 20) & 0x7),
            u64::from(guest & 0x3F),
        )
    };
    let ppn = base | (g << (hhxs + 12)) | (h << lhxs) | guest;
    (ppn << 12) & ((1u64 << 56) - 1)
}

#[test]
fn aplic_reset_and_read_only_identity() {
    let mut aplic = Aplic::new(AplicDeliveryMode::Direct, 2, false);
    assert_eq!(aplic.read_guest_word(ROOT, DOMAINCFG), 0x8000_0000);
    assert_eq!(aplic.read_guest_word(S, DOMAINCFG), 0x8000_0000);
    assert_eq!(aplic.read_guest_word(ROOT, MMSI_LOW), 0);
    assert_eq!(aplic.read_guest_word(ROOT, MMSI_HIGH), 0);
    assert_eq!(aplic.read_guest_word(ROOT, SMSI_LOW), 0);
    assert_eq!(aplic.read_guest_word(ROOT, SMSI_HIGH), 0);
    assert_eq!(aplic.read_guest_word(ROOT, GENMSI), 0);
    assert_eq!(aplic.read_guest_word(S, GENMSI), 0);
    aplic.reset();
    assert_eq!(aplic.read_guest_word(ROOT, DOMAINCFG), 0x8000_0000);
}

#[test]
fn source_mode_pending_table_direct() {
    let mut app = Aplic::new(AplicDeliveryMode::Direct, 2, false);
    let src = 5u32;

    // Inactive: no active state, all writes ignored, in_clrip zero.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(0));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIP, 1 << src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    assert!(!in_clrip_bit(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIENUM, src);
    assert_eq!(app.read_guest_word(ROOT, SETIE), 0);
    assert_eq!(app.read_guest_word(ROOT, target_off(src)), 0);
    set_wire(&mut app, src, false);

    // Detached: wire ignored; setip/setipnum set, clrip/claim clear.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(1));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    assert!(!in_clrip_bit(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIP, 1 << src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, IN_CLRIP, 1 << src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM, src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, CLRIPNUM, src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM_LE, src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM_BE, src);
    app.write_guest_word(ROOT, IN_CLRIP, 1 << src);
    enable_source(&mut app, ROOT, src);
    app.write_guest_word(ROOT, SETIPNUM, src);
    app.write_guest_word(ROOT, idc_off(0, 0), 1); // idelivery
    app.write_guest_word(ROOT, DOMAINCFG, 1 << 8);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x1C)) >> 16, src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);

    // Edge1: rectified rising edge sets; falling keeps pending; claim clears.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(4));
    set_wire(&mut app, src, true);
    assert!(pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, IN_CLRIP, 1 << src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, true);
    let claim = app.read_guest_word(ROOT, idc_off(0, 0x1C));
    assert_eq!(claim >> 16, src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);

    // Edge0: falling wire is rectified rising edge.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(5));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, CLRIPNUM, src);
    assert!(!pending_from_setip(&mut app, ROOT, src));

    // Level1 direct: pending mirrors rectified input; setip/clrip/claim cannot change it.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(6));
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIP, 1 << src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, true);
    assert!(pending_from_setip(&mut app, ROOT, src));
    assert!(in_clrip_bit(&mut app, ROOT, src));
    app.write_guest_word(ROOT, IN_CLRIP, 1 << src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    let claim = app.read_guest_word(ROOT, idc_off(0, 0x1C));
    assert_eq!(claim >> 16, src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(!pending_from_setip(&mut app, ROOT, src));

    // Level0 direct: inverted rectified input mirrors low wire.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(7));
    assert!(pending_from_setip(&mut app, ROOT, src));
    assert!(in_clrip_bit(&mut app, ROOT, src));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(pending_from_setip(&mut app, ROOT, src));
}

#[test]
fn source_mode_pending_table_msi() {
    let mut app = Aplic::new(AplicDeliveryMode::Msi, 2, true);
    configure_valid_msi(&mut app);
    let src = 6u32;
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(1));
    app.write_guest_word(ROOT, target_off(src), 7); // hart 0, eiid 7

    // Detached: wire ignored; setip sets; forward clears and requests once.
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIP, 1 << src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    enable_source(&mut app, ROOT, src);
    app.write_guest_word(ROOT, DOMAINCFG, 1 << 8);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].eiid, 7);
    assert_eq!(reqs[0].source, Some(src as u8));
    assert_eq!(reqs[0].address, 0x2400_0000);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);

    // Edge1: rising edge sets; falling keeps; forward clears.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(4));
    set_wire(&mut app, src, true);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM, src);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    app.write_guest_word(ROOT, SETIPNUM, src);
    app.write_guest_word(ROOT, CLRIPNUM, src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    clear_msi_outbox(&mut app);

    // Edge0: falling wire sets.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(5));
    set_wire(&mut app, src, true);
    assert!(clear_msi_outbox(&mut app).is_empty());
    set_wire(&mut app, src, false);
    assert_eq!(clear_msi_outbox(&mut app).len(), 1);

    // Level1 MSI: low->high sets once; forwarding clears; held high is not re-forwarded.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(6));
    set_wire(&mut app, src, true);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    assert!(in_clrip_bit(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM, src);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1, "setipnum must retrigger a held level source");
    assert!(!pending_from_setip(&mut app, ROOT, src));
    // Disable forwarding only via enable to inspect pending rules at high/low.
    app.write_guest_word(ROOT, CLRIENUM, src);
    app.write_guest_word(ROOT, SETIP, 1 << src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, IN_CLRIP, 1 << src);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM, src);
    assert!(
        !pending_from_setip(&mut app, ROOT, src),
        "setipnum while low is ignored"
    );
    set_wire(&mut app, src, true);
    assert!(pending_from_setip(&mut app, ROOT, src));
    app.write_guest_word(ROOT, SETIPNUM, src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    enable_source(&mut app, ROOT, src);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);

    // Level0 MSI: low wire raises rectified; high wire clears pending.
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(7));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, false);
    assert_eq!(clear_msi_outbox(&mut app).len(), 1);
    // On high wire rectified becomes low and clears pending.
    app.write_guest_word(ROOT, CLRIENUM, src);
    app.write_guest_word(ROOT, SETIPNUM, src);
    assert!(pending_from_setip(&mut app, ROOT, src));
    set_wire(&mut app, src, true);
    assert!(!pending_from_setip(&mut app, ROOT, src));
}

#[test]
fn sourcecfg_activation_and_delegation_from_both_domains() {
    let mut app = Aplic::new(AplicDeliveryMode::Direct, 2, false);
    let src = 9u32;

    // Root activation with wire already high sets pending (ADR-0008 §5.2 choice).
    set_wire(&mut app, src, true);
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(6));
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), 6);
    assert!(pending_from_setip(&mut app, ROOT, src));
    assert_eq!(
        app.read_guest_word(ROOT, target_off(src)),
        DIRECT_DEFAULT_TARGET
    );
    enable_source(&mut app, ROOT, src);
    app.write_guest_word(ROOT, target_off(src), (1 << 18) | 0x80);
    // While not delegated, every S-level source field is read-only zero.
    app.write_guest_word(S, scfg_off(src), sourcecfg(4));
    app.write_guest_word(S, target_off(src), 0x1234_5678);
    app.write_guest_word(S, SETIPNUM, src);
    app.write_guest_word(S, SETIENUM, src);
    assert_eq!(app.read_guest_word(S, scfg_off(src)), 0);
    assert_eq!(app.read_guest_word(S, target_off(src)), 0);
    assert_eq!(app.read_guest_word(S, SETIP), 0);
    assert_eq!(app.read_guest_word(S, SETIE), 0);
    assert!(!in_clrip_bit(&mut app, S, src));

    // Delegating clears root state; child starts with sourcecfg=0 and all fields zero.
    app.write_guest_word(ROOT, scfg_off(src), SOURCECFG_D | 0x3FF);
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), SOURCECFG_D);
    assert_eq!(app.read_guest_word(ROOT, SETIP), 0);
    assert_eq!(app.read_guest_word(ROOT, SETIE), 0);
    assert_eq!(app.read_guest_word(ROOT, target_off(src)), 0);
    assert_eq!(app.read_guest_word(ROOT, IN_CLRIP), 0);
    assert_eq!(app.read_guest_word(S, scfg_off(src)), 0);
    assert_eq!(app.read_guest_word(S, SETIP), 0);
    assert_eq!(app.read_guest_word(S, SETIE), 0);
    assert_eq!(app.read_guest_word(S, target_off(src)), 0);
    // Root writes to delegated source fields are ignored; in_clrip reads zero.
    app.write_guest_word(ROOT, SETIPNUM, src);
    app.write_guest_word(ROOT, SETIENUM, src);
    app.write_guest_word(ROOT, target_off(src), 0x1234);
    assert_eq!(app.read_guest_word(ROOT, SETIP), 0);
    assert_eq!(app.read_guest_word(ROOT, SETIE), 0);
    assert_eq!(app.read_guest_word(ROOT, target_off(src)), 0);
    assert!(!in_clrip_bit(&mut app, ROOT, src));

    // Child activates and owns source; root keeps D bit and zero state.
    app.write_guest_word(S, scfg_off(src), sourcecfg(4));
    assert_eq!(app.read_guest_word(S, scfg_off(src)), 4);
    set_wire(&mut app, src, false);
    set_wire(&mut app, src, true);
    assert!(pending_from_setip(&mut app, S, src));
    assert_eq!(
        app.read_guest_word(S, target_off(src)),
        DIRECT_DEFAULT_TARGET
    );
    enable_source(&mut app, S, src);
    app.write_guest_word(S, target_off(src), (1 << 18) | 1);
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), SOURCECFG_D);

    // Writing root D=1 again while already delegated must not disturb child state.
    app.write_guest_word(ROOT, scfg_off(src), SOURCECFG_D | 0x2AA);
    assert!(pending_from_setip(&mut app, S, src));
    assert_eq!(app.read_guest_word(S, SETIE) & (1 << src), 1 << src);
    assert_eq!(app.read_guest_word(S, target_off(src)), (1 << 18) | 1);

    // Leaf D=1 write stores entire register zero and clears state;
    // delegation from root remains in effect.
    app.write_guest_word(S, scfg_off(src), SOURCECFG_D | sourcecfg(6));
    assert_eq!(app.read_guest_word(S, scfg_off(src)), 0);
    assert_eq!(app.read_guest_word(S, SETIP), 0);
    assert_eq!(app.read_guest_word(S, SETIE), 0);
    assert_eq!(app.read_guest_word(S, target_off(src)), 0);
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), SOURCECFG_D);

    // Reactivate child, set state, then root undelegates with active SM:
    // child loses all state, root starts clean and applies the root write.
    app.write_guest_word(S, scfg_off(src), sourcecfg(1));
    app.write_guest_word(S, SETIPNUM, src);
    enable_source(&mut app, S, src);
    app.write_guest_word(S, target_off(src), (1 << 18) | 3);
    set_wire(&mut app, src, false);
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(6));
    assert_eq!(app.read_guest_word(S, scfg_off(src)), 0);
    assert_eq!(app.read_guest_word(S, SETIP), 0);
    assert_eq!(app.read_guest_word(S, SETIE), 0);
    assert_eq!(app.read_guest_word(S, target_off(src)), 0);
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), 6);
    assert_eq!(
        app.read_guest_word(ROOT, target_off(src)),
        DIRECT_DEFAULT_TARGET
    );
    assert!(!pending_from_setip(&mut app, ROOT, src));

    // Undelegating into Inactive clears root state too.
    app.write_guest_word(ROOT, SETIENUM, src);
    set_wire(&mut app, src, true);
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(0));
    assert_eq!(app.read_guest_word(ROOT, scfg_off(src)), 0);
    assert_eq!(app.read_guest_word(ROOT, SETIP), 0);
    assert_eq!(app.read_guest_word(ROOT, SETIE), 0);
    assert_eq!(app.read_guest_word(ROOT, target_off(src)), 0);
}

#[test]
fn msi_address_formula_nonzero_fields_and_lock() {
    let mut app = Aplic::new(AplicDeliveryMode::Msi, 4, true);
    // Every field nonzero: base PPN low/high, HHXS, LHXS, HHXW, LHXW.
    let m_low = 0x89AB_0000u32;
    let s_low = 0x1234_0000u32;
    let m_high = 0x123u32 | (3u32 << 12) | (2u32 << 16) | (1u32 << 20) | (2u32 << 24);
    let s_high = 0x45u32 | (3u32 << 20);
    app.write_guest_word(ROOT, MMSI_LOW, m_low);
    app.write_guest_word(ROOT, MMSI_HIGH, m_high);
    app.write_guest_word(ROOT, SMSI_LOW, s_low);
    app.write_guest_word(ROOT, SMSI_HIGH, s_high);
    assert_eq!(app.read_guest_word(ROOT, MMSI_LOW), m_low);
    assert_eq!(app.read_guest_word(ROOT, MMSI_HIGH), m_high);
    assert_eq!(app.read_guest_word(ROOT, SMSI_LOW), s_low);
    assert_eq!(app.read_guest_word(ROOT, SMSI_HIGH), s_high);
    // Reserved bits are read-only zero.
    app.write_guest_word(ROOT, MMSI_HIGH, m_high | 0x6088_0000);
    assert_eq!(app.read_guest_word(ROOT, MMSI_HIGH), m_high);
    app.write_guest_word(ROOT, SMSI_HIGH, s_high | 0xFF8F_F000);
    assert_eq!(app.read_guest_word(ROOT, SMSI_HIGH), s_high);

    // Hart index 0x15 has nonzero low Hart Index (5) and high group index (2).
    let hi = 0x15u16;
    let guest = 0x2Au8;
    assert_ne!((hi >> 3) & 3, 0);
    assert_ne!(hi & 7, 0);
    let expected_m = reference_msi_address(ROOT, m_low, m_high, s_low, s_high, hi, 0);
    let expected_s = reference_msi_address(S, m_low, m_high, s_low, s_high, hi, guest);
    assert_ne!(
        expected_m,
        reference_msi_address(ROOT, 0, m_high, s_low, s_high, hi, 0)
    );
    assert_ne!(
        expected_s,
        reference_msi_address(S, m_low, m_high, 0, s_high, hi, 0)
    );

    // Target-based M forwarding carries the nonzero Hart Index fields.
    let src = 4u32;
    app.write_guest_word(ROOT, scfg_off(src), sourcecfg(1));
    app.write_guest_word(ROOT, target_off(src), (u32::from(hi) << 18) | 0x55);
    app.write_guest_word(ROOT, SETIPNUM, src);
    enable_source(&mut app, ROOT, src);
    app.write_guest_word(ROOT, DOMAINCFG, 1 << 8);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].address, expected_m);
    assert_eq!(reqs[0].eiid, 0x55);
    assert_eq!(reqs[0].domain, ROOT);

    // S domain target carries Guest Index too; requires H for the field to exist.
    app.write_guest_word(ROOT, scfg_off(src), SOURCECFG_D);
    app.write_guest_word(S, scfg_off(src), sourcecfg(1));
    app.write_guest_word(
        S,
        target_off(src),
        (u32::from(hi) << 18) | (u32::from(guest) << 12) | 0x123,
    );
    app.write_guest_word(S, SETIPNUM, src);
    enable_source(&mut app, S, src);
    app.write_guest_word(S, DOMAINCFG, 1 << 8);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].address, expected_s);
    assert_eq!(reqs[0].eiid, 0x123);
    assert_eq!(reqs[0].domain, S);

    // S genmsi has no Guest Index and sends immediately even with IE = 0.
    app.write_guest_word(S, DOMAINCFG, 0);
    app.write_guest_word(S, GENMSI, (u32::from(hi) << 18) | 0x77);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].eiid, 0x77);
    assert_eq!(reqs[0].source, None);
    let expected_genmsi = reference_msi_address(S, m_low, m_high, s_low, s_high, hi, 0);
    assert_eq!(reqs[0].address, expected_genmsi);
    assert_eq!(app.read_guest_word(S, GENMSI), (u32::from(hi) << 18) | 0x77);

    // Bits above the 56-bit physical address are discarded.
    app.reset();
    configure_valid_msi(&mut app);
    let high_low = 0xFFFF_FFFFu32;
    let high_m_high = (0xF << 12) | (7 << 16) | (7 << 20) | (0x1F << 24) | 0xFFF;
    app.write_guest_word(ROOT, MMSI_LOW, high_low);
    app.write_guest_word(ROOT, MMSI_HIGH, high_m_high);
    let high_addr = app.msi_address(ROOT, 0x3FFF, 0);
    assert_eq!(high_addr >> 56, 0);
    assert_eq!(
        high_addr,
        reference_msi_address(ROOT, high_low, high_m_high, 0, 0, 0x3FFF, 0)
    );

    // Lock: writing L makes all four registers read-only, values stay readable.
    app.reset();
    configure_valid_msi(&mut app);
    let locked_high = m_high | MSI_CFG_L;
    app.write_guest_word(ROOT, MMSI_HIGH, locked_high);
    assert_eq!(app.read_guest_word(ROOT, MMSI_HIGH), locked_high);
    assert_eq!(app.read_guest_word(ROOT, MMSI_LOW), 0x0002_4000);
    assert_eq!(app.read_guest_word(ROOT, SMSI_LOW), 0x0002_8000);
    assert_eq!(app.read_guest_word(ROOT, SMSI_HIGH), 3 << 20);
    for (off, val) in [(MMSI_LOW, 0), (MMSI_HIGH, 0), (SMSI_LOW, 0), (SMSI_HIGH, 0)] {
        app.write_guest_word(ROOT, off, val);
    }
    assert_eq!(app.read_guest_word(ROOT, MMSI_HIGH), locked_high);
    assert_eq!(app.read_guest_word(ROOT, MMSI_LOW), 0x0002_4000);
    assert_eq!(app.read_guest_word(ROOT, SMSI_LOW), 0x0002_8000);
    app.reset();
    assert_eq!(app.read_guest_word(ROOT, MMSI_HIGH), 0);
    app.write_guest_word(ROOT, MMSI_LOW, 0x1234);
    assert_eq!(app.read_guest_word(ROOT, MMSI_LOW), 0x1234);

    // Direct mode exposes the four roots as read-only zero.
    let mut direct = Aplic::new(AplicDeliveryMode::Direct, 1, false);
    for off in [MMSI_LOW, MMSI_HIGH, SMSI_LOW, SMSI_HIGH] {
        direct.write_guest_word(ROOT, off, 0xFFFF_FFFF);
        assert_eq!(direct.read_guest_word(ROOT, off), 0);
    }
}

#[test]
fn direct_idc_priority_threshold_tie_and_iforce() {
    let mut app = Aplic::new(AplicDeliveryMode::Direct, 2, false);
    // Make sources Detached so test controls pending directly.
    for src in [3u32, 5, 8] {
        app.write_guest_word(ROOT, scfg_off(src), sourcecfg(1));
        enable_source(&mut app, ROOT, src);
        app.write_guest_word(ROOT, SETIPNUM, src);
    }
    // Source 5 priority 2, source 3 priority 2 (tie -> lower id 3),
    // source 8 priority 1 (highest) on hart 1.
    app.write_guest_word(ROOT, target_off(3), 2);
    app.write_guest_word(ROOT, target_off(5), 2);
    app.write_guest_word(ROOT, target_off(8), 1);

    // Hart 0 topi picks priority 1 source 8.
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), (8 << 16) | 1);
    // Raise source 8 priority to 3; tie between 3 and 5 at priority 2 -> source 3.
    app.write_guest_word(ROOT, target_off(8), 3);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), (3 << 16) | 2);
    // Write priority 0 maps to 1 (WARL), so source 8 becomes priority 1 again.
    app.write_guest_word(ROOT, target_off(8), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), (8 << 16) | 1);
    assert_eq!(app.read_guest_word(ROOT, target_off(8)), 1);

    // Threshold blocks priorities >= threshold; equal priority is blocked.
    app.write_guest_word(ROOT, idc_off(0, 0x08), 2);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), (8 << 16) | 1);
    app.write_guest_word(ROOT, idc_off(0, 0x08), 1);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), 0);
    app.write_guest_word(ROOT, idc_off(0, 0x08), 0);

    // topi ignores IE and idelivery; line respects them.
    app.write_guest_word(ROOT, idc_off(0, 0x00), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(0, 0x18)), (8 << 16) | 1);
    assert!(!app.presented_line(ROOT, 0));
    app.write_guest_word(ROOT, idc_off(0, 0x00), 1);
    assert!(!app.presented_line(ROOT, 0), "IE=0 holds the line low");
    app.write_guest_word(ROOT, DOMAINCFG, 1 << 8);
    assert!(app.presented_line(ROOT, 0));
    assert!(!app.presented_line(ROOT, 1));

    // Hart 1 targets: none; IDC slot 1 exists and is writable.
    app.write_guest_word(ROOT, idc_off(1, 0), 1);
    app.write_guest_word(ROOT, CLRIPNUM, 3);
    app.write_guest_word(ROOT, CLRIPNUM, 5);
    app.write_guest_word(ROOT, target_off(8), (1 << 18) | 1);
    assert!(app.presented_line(ROOT, 1));
    assert!(!app.presented_line(ROOT, 0));
    // Invalid Hart slot 2 is read-only zero.
    app.write_guest_word(ROOT, idc_off(2, 0), 1);
    app.write_guest_word(ROOT, idc_off(2, 0x08), 5);
    assert_eq!(app.read_guest_word(ROOT, idc_off(2, 0)), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(2, 0x08)), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(2, 0x18)), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(2, 0x1C)), 0);

    // Claim returns topi and clears Detached pending; claimi zero clears iforce.
    let claim = app.read_guest_word(ROOT, idc_off(1, 0x1C));
    assert_eq!(claim, (8 << 16) | 1);
    assert!(!pending_from_setip(&mut app, ROOT, 8));
    app.write_guest_word(ROOT, idc_off(1, 0x04), 1); // iforce
    app.write_guest_word(ROOT, CLRIENUM, 3);
    app.write_guest_word(ROOT, CLRIENUM, 5);
    assert!(app.presented_line(ROOT, 1));
    assert_eq!(app.read_guest_word(ROOT, idc_off(1, 0x18)), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(1, 0x1C)), 0);
    assert_eq!(app.read_guest_word(ROOT, idc_off(1, 0x04)), 0);
    assert!(!app.presented_line(ROOT, 1), "spurious claim clears iforce");

    // Writes to topi/claimi are ignored.
    app.write_guest_word(ROOT, idc_off(1, 0x18), 0xFFFF_FFFF);
    app.write_guest_word(ROOT, idc_off(1, 0x1C), 0xFFFF_FFFF);
    assert_eq!(app.read_guest_word(ROOT, idc_off(1, 0x18)), 0);

    // MSI mode has no IDC structures at all.
    let mut msi = Aplic::new(AplicDeliveryMode::Msi, 2, true);
    configure_valid_msi(&mut msi);
    msi.write_guest_word(ROOT, DOMAINCFG, 0xFF);
    msi.write_guest_word(ROOT, idc_off(0, 0), 1);
    msi.write_guest_word(ROOT, idc_off(0, 0x08), 7);
    assert_eq!(msi.read_guest_word(ROOT, idc_off(0, 0)), 0);
    assert_eq!(msi.read_guest_word(ROOT, idc_off(0, 0x08)), 0);
    assert_eq!(msi.read_guest_word(ROOT, idc_off(0, 0x18)), 0);
    assert_eq!(msi.read_guest_word(ROOT, idc_off(0, 0x1C)), 0);
    assert!(!msi.presented_line(ROOT, 0));
}

#[test]
fn warl_reserved_registers_and_masks() {
    // Domain configuration: fixed high byte, read-only DM/BE, writable IE.
    let mut direct = Aplic::new(AplicDeliveryMode::Direct, 1, false);
    direct.write_guest_word(ROOT, DOMAINCFG, 0x8000_0105);
    assert_eq!(direct.read_guest_word(ROOT, DOMAINCFG), 0x8000_0100);
    direct.write_guest_word(ROOT, DOMAINCFG, 0);
    assert_eq!(direct.read_guest_word(ROOT, DOMAINCFG), 0x8000_0000);
    let mut msi = Aplic::new(AplicDeliveryMode::Msi, 1, false);
    msi.write_guest_word(ROOT, DOMAINCFG, 0x0000_0100);
    assert_eq!(msi.read_guest_word(ROOT, DOMAINCFG), 0x8000_0104);
    msi.write_guest_word(ROOT, DOMAINCFG, 0);
    assert_eq!(msi.read_guest_word(ROOT, DOMAINCFG), 0x8000_0004);

    // Sourcecfg WARL SM masks reserved modes to Inactive and reserved bits to zero.
    direct.write_guest_word(ROOT, scfg_off(1), 0xFFFF_FFFF);
    assert_eq!(direct.read_guest_word(ROOT, scfg_off(1)), SOURCECFG_D);
    direct.write_guest_word(S, scfg_off(1), 0xFFFF_FFFF);
    assert_eq!(direct.read_guest_word(S, scfg_off(1)), 0);
    direct.write_guest_word(ROOT, scfg_off(1), 0);
    for raw in [2u32, 3] {
        direct.write_guest_word(ROOT, scfg_off(1), raw);
        assert_eq!(direct.read_guest_word(ROOT, scfg_off(1)), 0);
    }
    for sm in [0u32, 1, 4, 5, 6, 7] {
        direct.write_guest_word(ROOT, scfg_off(1), 0xF800_0000 | sm);
        assert_eq!(direct.read_guest_word(ROOT, scfg_off(1)), sm);
    }
    direct.write_guest_word(ROOT, scfg_off(1), 0);
    // Delegation child index nonzero stores zero child index.
    direct.write_guest_word(ROOT, scfg_off(1), SOURCECFG_D | 0x3FF);
    assert_eq!(direct.read_guest_word(ROOT, scfg_off(1)), SOURCECFG_D);
    direct.write_guest_word(ROOT, scfg_off(1), 0);

    // Unimplemented sources/registers read zero and ignore writes.
    for off in [
        scfg_off(32),
        scfg_off(1023),
        target_off(32),
        target_off(1023),
        0x1BC0,
        0x1C80,
        0x1CDC + 4,
        0x3000, // genmsi in direct mode
    ] {
        direct.write_guest_word(ROOT, off, 0xFFFF_FFFF);
        assert_eq!(direct.read_guest_word(ROOT, off), 0);
    }
    for word in 1..32u64 {
        assert_eq!(direct.read_guest_word(ROOT, SETIP + word * 4), 0);
        assert_eq!(direct.read_guest_word(ROOT, IN_CLRIP + word * 4), 0);
        assert_eq!(direct.read_guest_word(ROOT, SETIE + word * 4), 0);
        assert_eq!(direct.read_guest_word(ROOT, CLRIE + word * 4), 0);
    }

    // Target WARL direct: 14-bit Hart index, IPRIO low 8 bits, zero -> 1.
    direct.write_guest_word(ROOT, scfg_off(2), sourcecfg(1));
    direct.write_guest_word(ROOT, target_off(2), 0xFFFF_FFFF);
    assert_eq!(direct.read_guest_word(ROOT, target_off(2)), 0xFFFC_00FF);
    direct.write_guest_word(ROOT, target_off(2), 0x0000_0000);
    assert_eq!(direct.read_guest_word(ROOT, target_off(2)), 1);
    direct.write_guest_word(ROOT, target_off(2), 0xFFFC_0000);
    assert_eq!(direct.read_guest_word(ROOT, target_off(2)), 0xFFFC_0001);

    // Target WARL MSI: 14-bit Hart, 6-bit Guest only at S with H, 11-bit EIID.
    let mut msi_h = Aplic::new(AplicDeliveryMode::Msi, 1, true);
    configure_valid_msi(&mut msi_h);
    msi_h.write_guest_word(ROOT, scfg_off(2), SOURCECFG_D);
    msi_h.write_guest_word(S, scfg_off(2), sourcecfg(1));
    msi_h.write_guest_word(S, target_off(2), 0xFFFF_FFFF);
    assert_eq!(
        msi_h.read_guest_word(S, target_off(2)),
        (0x3FFF << 18) | (0x3F << 12) | 0x7FF
    );
    msi_h.write_guest_word(ROOT, scfg_off(3), sourcecfg(1));
    msi_h.write_guest_word(ROOT, target_off(3), 0xFFFF_FFFF);
    assert_eq!(
        msi_h.read_guest_word(ROOT, target_off(3)),
        (0x3FFF << 18) | 0x7FF
    );
    // H disabled makes S Guest Index read-only zero.
    let mut no_h = Aplic::new(AplicDeliveryMode::Msi, 1, false);
    configure_valid_msi(&mut no_h);
    no_h.write_guest_word(ROOT, scfg_off(2), SOURCECFG_D);
    no_h.write_guest_word(S, scfg_off(2), sourcecfg(1));
    no_h.write_guest_word(S, target_off(2), 0xFFFF_FFFF);
    assert_eq!(
        no_h.read_guest_word(S, target_off(2)),
        (0x3FFF << 18) | 0x7FF
    );

    // Number registers ignore inactive/invalid source numbers and read zero.
    direct.write_guest_word(ROOT, SETIPNUM, 0);
    direct.write_guest_word(ROOT, SETIPNUM, 32);
    direct.write_guest_word(ROOT, SETIPNUM, 0xFFFF_FFFF);
    direct.write_guest_word(ROOT, CLRIPNUM, 32);
    direct.write_guest_word(ROOT, SETIENUM, 32);
    direct.write_guest_word(ROOT, CLRIENUM, 32);
    assert_eq!(direct.read_guest_word(ROOT, SETIPNUM), 0);
    assert_eq!(direct.read_guest_word(ROOT, CLRIPNUM), 0);
    assert_eq!(direct.read_guest_word(ROOT, SETIENUM), 0);
    assert_eq!(direct.read_guest_word(ROOT, CLRIENUM), 0);
    assert_eq!(direct.read_guest_word(ROOT, CLRIE), 0);
    // setipnum_be is read-only zero on little-endian.
    direct.write_guest_word(ROOT, scfg_off(2), sourcecfg(1));
    direct.write_guest_word(ROOT, SETIPNUM_BE, 2);
    assert_eq!(direct.read_guest_word(ROOT, SETIP), 0);
    direct.write_guest_word(ROOT, SETIPNUM_LE, 2);
    assert_eq!(direct.read_guest_word(ROOT, SETIP), 1 << 2);
}

#[test]
fn snapshot_round_trip_and_malformed_rejection() {
    let mut app = Aplic::new(AplicDeliveryMode::Msi, 2, true);
    configure_valid_msi(&mut app);
    let src = 7u32;
    app.write_guest_word(ROOT, scfg_off(src), SOURCECFG_D);
    app.write_guest_word(S, scfg_off(src), sourcecfg(6));
    // Level source asserted and awaiting setipnum after one forward.
    set_wire(&mut app, src, true);
    app.write_guest_word(S, target_off(src), (1 << 18) | (3 << 12) | 12);
    enable_source(&mut app, S, src);
    app.write_guest_word(S, DOMAINCFG, 1 << 8);
    let reqs = clear_msi_outbox(&mut app);
    assert_eq!(reqs.len(), 1);
    assert!(!pending_from_setip(&mut app, S, src));
    // Add an enabled level source pending via setipnum while held high.
    app.write_guest_word(S, SETIPNUM, src);
    assert!(pending_from_setip(&mut app, S, src));
    // Keep one pending by disabling IE before recreate? snapshot outbox must be empty.
    app.write_guest_word(S, DOMAINCFG, 0);
    let snapshot = app.snapshot_state().unwrap();
    let encoded = snapshot.encode();
    let decoded = AplicSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snapshot);
    let mut restored = Aplic::new(AplicDeliveryMode::Msi, 2, true);
    restored.restore_state(&decoded).unwrap();
    assert_eq!(restored.snapshot_state().unwrap(), snapshot);
    // Previous rectified input state is captured: setipnum forwards after restore,
    // while a second setipnum/first check without writing wire still behaves.
    restored.write_guest_word(S, DOMAINCFG, 1 << 8);
    let reqs = clear_msi_outbox(&mut restored);
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        restored.snapshot_state().unwrap().prev_rectified & (1 << src),
        1 << src
    );
    // Edge behavior after restore uses previous rectified high: no new rising edge.
    let mut again = restored.snapshot_state().unwrap();
    again.sourcecfg[1][src as usize] = 4; // Edge1 while rectified is high
    let mut edge_app = Aplic::new(AplicDeliveryMode::Msi, 2, true);
    edge_app.restore_state(&again).unwrap();
    // Restore with Edge1 and prev_rectified high is canonical, then wire low/high edges.
    set_wire(&mut edge_app, src, false);
    assert_eq!(
        edge_app.snapshot_state().unwrap().prev_rectified & (1 << src),
        0
    );
    set_wire(&mut edge_app, src, true);
    assert_ne!(
        edge_app.snapshot_state().unwrap().pending[1] & (1 << src),
        0
    );

    // Malformed sections: wrong version, trailing bytes, shape mismatch, noncanonical bits.
    let mut bad_version = encoded.clone();
    bad_version[0..4].copy_from_slice(&99u32.to_le_bytes());
    assert!(AplicSnapshot::decode(&bad_version).is_err());
    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(AplicSnapshot::decode(&trailing).is_err());
    let mut wrong_shape = Aplic::new(AplicDeliveryMode::Msi, 1, true);
    assert!(wrong_shape.restore_state(&snapshot).is_err());
    let mut wrong_mode = Aplic::new(AplicDeliveryMode::Direct, 2, true);
    assert!(wrong_mode.restore_state(&snapshot).is_err());
    let mut bad_canon = snapshot.clone();
    bad_canon.pending[0] |= 1; // source 0 reserved
    let bytes = bad_canon.encode();
    assert!(AplicSnapshot::decode(&bytes).is_err());
    let mut bad_prev = snapshot.clone();
    bad_prev.prev_rectified ^= 1 << src;
    let bytes = bad_prev.encode();
    assert!(AplicSnapshot::decode(&bytes).is_err());
    let mut bad_target = snapshot.clone();
    bad_target.target[1][src as usize] |= 1 << 11; // reserved target bit
    let bytes = bad_target.encode();
    assert!(AplicSnapshot::decode(&bytes).is_err());
    let mut bad_outbox = app;
    bad_outbox.write_guest_word(ROOT, GENMSI, 1);
    assert!(bad_outbox.snapshot_state().is_err());
}

// ---------------------------------------------------------------------------
// Independent shadow-state model over randomized register and wire operations
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelSm {
    Inactive,
    Detached,
    Edge1,
    Edge0,
    Level1,
    Level0,
}

impl ModelSm {
    fn from_raw(raw: u32) -> Self {
        match raw & 7 {
            1 => Self::Detached,
            4 => Self::Edge1,
            5 => Self::Edge0,
            6 => Self::Level1,
            7 => Self::Level0,
            _ => Self::Inactive,
        }
    }
    fn raw(self) -> u32 {
        match self {
            Self::Inactive => 0,
            Self::Detached => 1,
            Self::Edge1 => 4,
            Self::Edge0 => 5,
            Self::Level1 => 6,
            Self::Level0 => 7,
        }
    }
    fn rectified(self, wire_high: bool) -> bool {
        match self {
            Self::Edge1 | Self::Level1 => wire_high,
            Self::Edge0 | Self::Level0 => !wire_high,
            Self::Detached | Self::Inactive => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelDomain {
    Root = 0,
    Child = 1,
}

impl ModelDomain {
    fn idx(self) -> usize {
        self as usize
    }
    fn domain(self) -> AplicDomain {
        match self {
            Self::Root => AplicDomain::Root,
            Self::Child => AplicDomain::Supervisor,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ModelSource {
    delegated: bool,
    root_mode: ModelSm,
    child_mode: ModelSm,
    root_pending: bool,
    root_enable: bool,
    root_target: u32,
    child_pending: bool,
    child_enable: bool,
    child_target: u32,
    prev_rect: bool,
}

impl Default for ModelSource {
    fn default() -> Self {
        Self {
            delegated: false,
            root_mode: ModelSm::Inactive,
            child_mode: ModelSm::Inactive,
            root_pending: false,
            root_enable: false,
            root_target: 0,
            child_pending: false,
            child_enable: false,
            child_target: 0,
            prev_rect: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelRequest {
    domain: AplicDomain,
    address: u64,
    eiid: u16,
    source: Option<u8>,
}

struct ModelCov {
    root_modes: [bool; 6],
    child_modes: [bool; 6],
    delegated: bool,
    undelegated: bool,
    leaf_d: bool,
    set_pending: bool,
    clear_pending: bool,
    claim_cleared: bool,
    claim_kept_level: bool,
    iforce_spurious: bool,
    threshold_blocked: bool,
    tie_pick: bool,
    prio_zero: bool,
    forwarded: bool,
    multi_forward: bool,
    level_awaiting_setip: bool,
    genmsi: bool,
    msi_lock: bool,
    guest_nonzero: bool,
    direct_while_msi: bool,
}

struct Model {
    mode: AplicDeliveryMode,
    harts: u32,
    has_h: bool,
    ie: [bool; 2],
    sources: [ModelSource; 32],
    idelivery: [u32; 2],
    iforce: [u32; 2],
    ithreshold: [[u8; 32]; 2],
    msi_cfg: [u32; 4],
    genmsi: [u32; 2],
    wires: u32,
    outbox: Vec<ModelRequest>,
    cov: ModelCov,
}

impl Model {
    fn new(mode: AplicDeliveryMode, harts: u32, has_h: bool) -> Self {
        Self {
            mode,
            harts,
            has_h,
            ie: [false; 2],
            sources: [ModelSource::default(); 32],
            idelivery: [0; 2],
            iforce: [0; 2],
            ithreshold: [[0; 32]; 2],
            msi_cfg: [0; 4],
            genmsi: [0; 2],
            wires: 0,
            outbox: Vec::new(),
            cov: ModelCov {
                root_modes: [false; 6],
                child_modes: [false; 6],
                delegated: false,
                undelegated: false,
                leaf_d: false,
                set_pending: false,
                clear_pending: false,
                claim_cleared: false,
                claim_kept_level: false,
                iforce_spurious: false,
                threshold_blocked: false,
                tie_pick: false,
                prio_zero: false,
                forwarded: false,
                multi_forward: false,
                level_awaiting_setip: false,
                genmsi: false,
                msi_lock: false,
                guest_nonzero: false,
                direct_while_msi: false,
            },
        }
    }

    fn reset(&mut self) {
        let mode = self.mode;
        let harts = self.harts;
        let has_h = self.has_h;
        let cov = std::mem::replace(&mut self.cov, Self::new(mode, harts, has_h).cov);
        *self = Self::new(mode, harts, has_h);
        self.cov = cov;
    }

    fn wire_high(&self, src: u8) -> bool {
        self.wires & (1u32 << src) != 0
    }

    fn owner(&self, src: u8) -> Option<ModelDomain> {
        if !(1..=31).contains(&src) {
            return None;
        }
        let s = &self.sources[src as usize];
        if s.delegated {
            (s.child_mode != ModelSm::Inactive).then_some(ModelDomain::Child)
        } else {
            (s.root_mode != ModelSm::Inactive).then_some(ModelDomain::Root)
        }
    }

    fn mode_in(&self, domain: ModelDomain, src: u8) -> Option<ModelSm> {
        let s = &self.sources[src as usize];
        match domain {
            ModelDomain::Root => {
                (!s.delegated && s.root_mode != ModelSm::Inactive).then_some(s.root_mode)
            }
            ModelDomain::Child => {
                (s.delegated && s.child_mode != ModelSm::Inactive).then_some(s.child_mode)
            }
        }
    }

    fn pending_get(&self, domain: ModelDomain, src: u8) -> bool {
        let s = &self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_pending,
            ModelDomain::Child => s.child_pending,
        }
    }
    fn pending_set(&mut self, domain: ModelDomain, src: u8, value: bool) {
        let s = &mut self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_pending = value,
            ModelDomain::Child => s.child_pending = value,
        }
    }
    fn enable_get(&self, domain: ModelDomain, src: u8) -> bool {
        let s = &self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_enable,
            ModelDomain::Child => s.child_enable,
        }
    }
    fn enable_set(&mut self, domain: ModelDomain, src: u8, value: bool) {
        let s = &mut self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_enable = value,
            ModelDomain::Child => s.child_enable = value,
        }
    }
    fn target_get(&self, domain: ModelDomain, src: u8) -> u32 {
        let s = &self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_target,
            ModelDomain::Child => s.child_target,
        }
    }
    fn target_set(&mut self, domain: ModelDomain, src: u8, target: u32) {
        let s = &mut self.sources[src as usize];
        match domain {
            ModelDomain::Root => s.root_target = target,
            ModelDomain::Child => s.child_target = target,
        }
    }

    fn rectified_now(&self, src: u8) -> bool {
        let Some(owner) = self.owner(src) else {
            return false;
        };
        let Some(mode) = self.mode_in(owner, src) else {
            return false;
        };
        mode.rectified(self.wire_high(src))
    }

    fn note_modes(&mut self, domain: ModelDomain, mode: ModelSm) {
        let idx = match mode {
            ModelSm::Inactive => 0,
            ModelSm::Detached => 1,
            ModelSm::Edge1 => 2,
            ModelSm::Edge0 => 3,
            ModelSm::Level1 => 4,
            ModelSm::Level0 => 5,
        };
        match domain {
            ModelDomain::Root => self.cov.root_modes[idx] = true,
            ModelDomain::Child => self.cov.child_modes[idx] = true,
        }
    }

    fn transition_active(
        &mut self,
        domain: ModelDomain,
        src: u8,
        old: ModelSm,
        new: ModelSm,
        old_cfg: u32,
        was_delegated: bool,
    ) {
        let wire = self.wire_high(src);
        let new_rect = new.rectified(wire);
        let old_active = old != ModelSm::Inactive && !(old_cfg & SOURCECFG_D != 0 && was_delegated);
        if new == ModelSm::Inactive {
            self.pending_set(domain, src, false);
            self.enable_set(domain, src, false);
            self.target_set(domain, src, 0);
            self.sources[src as usize].prev_rect = false;
            return;
        }
        if !old_active {
            self.pending_set(domain, src, false);
            self.enable_set(domain, src, false);
            let default = match self.mode {
                AplicDeliveryMode::Direct => 1,
                AplicDeliveryMode::Msi => 0,
            };
            self.target_set(domain, src, default);
            if new_rect {
                self.pending_set(domain, src, true);
            }
        } else {
            match new {
                ModelSm::Level1 | ModelSm::Level0 => match self.mode {
                    AplicDeliveryMode::Direct => {
                        self.pending_set(domain, src, new_rect);
                    }
                    AplicDeliveryMode::Msi => {
                        if !new_rect {
                            self.pending_set(domain, src, false);
                        }
                    }
                },
                _ => {}
            }
        }
        self.sources[src as usize].prev_rect = new_rect;
    }

    fn write_sourcecfg(&mut self, domain: ModelDomain, src: u8, value: u32) {
        if !(1..=31).contains(&src) {
            return;
        }
        let slot = src as usize;
        match domain {
            ModelDomain::Root => {
                let was_delegated = self.sources[slot].delegated;
                if value & SOURCECFG_D != 0 {
                    self.sources[slot].delegated = true;
                    self.sources[slot].root_mode = ModelSm::Inactive;
                    self.sources[slot].root_pending = false;
                    self.sources[slot].root_enable = false;
                    self.sources[slot].root_target = 0;
                    if !was_delegated {
                        self.cov.delegated = true;
                        self.sources[slot].child_mode = ModelSm::Inactive;
                        self.sources[slot].child_pending = false;
                        self.sources[slot].child_enable = false;
                        self.sources[slot].child_target = 0;
                        self.sources[slot].prev_rect = false;
                    }
                } else {
                    let new = ModelSm::from_raw(value);
                    if was_delegated {
                        self.cov.undelegated = true;
                        self.sources[slot].delegated = false;
                        self.sources[slot].child_mode = ModelSm::Inactive;
                        self.sources[slot].child_pending = false;
                        self.sources[slot].child_enable = false;
                        self.sources[slot].child_target = 0;
                        self.sources[slot].root_pending = false;
                        self.sources[slot].root_enable = false;
                        self.sources[slot].root_target = 0;
                        self.sources[slot].root_mode = new;
                        self.transition_active(
                            ModelDomain::Root,
                            src,
                            ModelSm::Inactive,
                            new,
                            0,
                            false,
                        );
                    } else {
                        let old = self.sources[slot].root_mode;
                        self.sources[slot].root_mode = new;
                        self.transition_active(ModelDomain::Root, src, old, new, old.raw(), false);
                    }
                    self.note_modes(ModelDomain::Root, new);
                }
            }
            ModelDomain::Child => {
                if !self.sources[slot].delegated {
                    return;
                }
                if value & SOURCECFG_D != 0 {
                    self.cov.leaf_d = true;
                    self.sources[slot].child_mode = ModelSm::Inactive;
                    self.sources[slot].child_pending = false;
                    self.sources[slot].child_enable = false;
                    self.sources[slot].child_target = 0;
                    self.sources[slot].prev_rect = false;
                } else {
                    let old = self.sources[slot].child_mode;
                    let new = ModelSm::from_raw(value);
                    self.sources[slot].child_mode = new;
                    self.transition_active(ModelDomain::Child, src, old, new, old.raw(), false);
                    self.note_modes(ModelDomain::Child, new);
                }
            }
        }
    }

    fn apply_wire(&mut self, src: u8, high: bool) {
        let bit = 1u32 << src;
        let was = self.wire_high(src);
        if was == high {
            return;
        }
        if high {
            self.wires |= bit;
        } else {
            self.wires &= !bit;
        }
        let prev = self.sources[src as usize].prev_rect;
        let Some(owner) = self.owner(src) else {
            self.sources[src as usize].prev_rect = false;
            return;
        };
        let mode = self.mode_in(owner, src).unwrap();
        let rect = mode.rectified(high);
        match mode {
            ModelSm::Edge1 | ModelSm::Edge0 => {
                if !prev && rect {
                    self.pending_set(owner, src, true);
                }
            }
            ModelSm::Level1 | ModelSm::Level0 => match self.mode {
                AplicDeliveryMode::Direct => self.pending_set(owner, src, rect),
                AplicDeliveryMode::Msi => {
                    if !prev && rect {
                        self.pending_set(owner, src, true);
                    } else if !rect {
                        self.pending_set(owner, src, false);
                    }
                }
            },
            ModelSm::Detached | ModelSm::Inactive => {}
        }
        self.sources[src as usize].prev_rect = rect;
    }

    fn active_in(&self, domain: ModelDomain, src: u8) -> Option<ModelSm> {
        self.mode_in(domain, src)
    }

    fn try_set_pending(&mut self, domain: ModelDomain, src: u8, from_wire: bool) {
        let Some(mode) = self.active_in(domain, src) else {
            return;
        };
        match mode {
            ModelSm::Detached | ModelSm::Edge1 | ModelSm::Edge0 => {
                self.pending_set(domain, src, true);
                self.cov.set_pending = true;
            }
            ModelSm::Level1 | ModelSm::Level0 => {
                if self.mode == AplicDeliveryMode::Msi && self.rectified_now(src) {
                    self.pending_set(domain, src, true);
                    self.cov.set_pending = true;
                    if !from_wire {
                        self.cov.level_awaiting_setip = true;
                    }
                }
            }
            ModelSm::Inactive => {}
        }
    }

    fn try_clear_pending(&mut self, domain: ModelDomain, src: u8, via_claim: bool) {
        let Some(mode) = self.active_in(domain, src) else {
            return;
        };
        match mode {
            ModelSm::Level1 | ModelSm::Level0 if self.mode == AplicDeliveryMode::Direct => {
                if via_claim {
                    self.cov.claim_kept_level = true;
                }
            }
            _ => {
                if self.pending_get(domain, src) {
                    self.cov.clear_pending = true;
                }
                if via_claim {
                    self.cov.claim_cleared = true;
                }
                self.pending_set(domain, src, false);
            }
        }
    }

    fn canonical_target(&mut self, domain: ModelDomain, value: u32) -> u32 {
        let hart = (value >> 18) & 0x3FFF;
        match self.mode {
            AplicDeliveryMode::Direct => {
                let mut prio = value & 0xFF;
                if prio == 0 {
                    self.cov.prio_zero = true;
                    prio = 1;
                }
                (hart << 18) | prio
            }
            AplicDeliveryMode::Msi => {
                let guest = if domain == ModelDomain::Child && self.has_h {
                    (value >> 12) & 0x3F
                } else {
                    0
                };
                if guest != 0 {
                    self.cov.guest_nonzero = true;
                }
                (hart << 18) | (guest << 12) | (value & 0x7FF)
            }
        }
    }

    fn address_of(&self, domain: AplicDomain, hart: u16, guest: u8) -> u64 {
        let m_lo = u128::from(self.msi_cfg[0]);
        let m_hi = u128::from(self.msi_cfg[1]);
        let s_lo = u128::from(self.msi_cfg[2]);
        let s_hi = u128::from(self.msi_cfg[3]);
        let hhxs = (m_hi >> 24) & 0x1F;
        let lhxs_m = (m_hi >> 20) & 0x7;
        let hhxw = (m_hi >> 16) & 0x7;
        let lhxw = (m_hi >> 12) & 0xF;
        let hi = u128::from(hart & 0x3FFF);
        let group = (hi >> lhxw) & ((1u128 << hhxw) - 1);
        let low = hi & ((1u128 << lhxw) - 1);
        let (base, lhxs, guest_bits) = match domain {
            AplicDomain::Root => (m_lo | ((m_hi & 0xFFF) << 32), lhxs_m, 0u128),
            AplicDomain::Supervisor => (
                s_lo | ((s_hi & 0xFFF) << 32),
                (s_hi >> 20) & 0x7,
                u128::from(guest & 0x3F),
            ),
        };
        let ppn = base | (group << (hhxs + 12)) | (low << lhxs) | guest_bits;
        ((ppn << 12) & ((1u128 << 56) - 1)) as u64
    }

    fn write_word(&mut self, domain: ModelDomain, offset: u64, value: u32) {
        if (IDC_BASE..IDC_BASE + 0x4000).contains(&offset) {
            if self.mode != AplicDeliveryMode::Direct {
                self.cov.direct_while_msi = true;
                return;
            }
            let rel = offset - IDC_BASE;
            let hart = (rel / 32) as u32;
            if hart >= self.harts {
                return;
            }
            let reg = rel % 32;
            let bit = 1u32 << hart;
            let d = domain.idx();
            match reg {
                0 => {
                    if value == 1 {
                        self.idelivery[d] |= bit;
                    } else {
                        self.idelivery[d] &= !bit;
                    }
                }
                4 => {
                    if value == 1 {
                        self.iforce[d] |= bit;
                    } else {
                        self.iforce[d] &= !bit;
                    }
                }
                8 => self.ithreshold[d][hart as usize] = value as u8,
                _ => {}
            }
            return;
        }
        if offset == DOMAINCFG {
            self.ie[domain.idx()] = value & 0x100 != 0;
        } else if (0x4..=0xFFC).contains(&offset) && offset.is_multiple_of(4) {
            self.write_sourcecfg(domain, (offset / 4) as u8, value);
        } else if (MMSI_LOW..=SMSI_HIGH).contains(&offset)
            && offset.is_multiple_of(4)
            && self.mode == AplicDeliveryMode::Msi
            && domain == ModelDomain::Root
        {
            if self.msi_cfg[1] & 0x8000_0000 == 0 {
                match offset {
                    MMSI_LOW => self.msi_cfg[0] = value,
                    MMSI_HIGH => self.msi_cfg[1] = value & 0x9F77_FFFF,
                    SMSI_LOW => self.msi_cfg[2] = value,
                    SMSI_HIGH => self.msi_cfg[3] = value & 0x0070_0FFF,
                    _ => {}
                }
                if self.msi_cfg[1] & 0x8000_0000 != 0 {
                    self.cov.msi_lock = true;
                }
            }
        } else if offset == SETIP {
            for src in 1..=31u8 {
                if value & (1 << src) != 0 {
                    self.try_set_pending(domain, src, false);
                }
            }
        } else if offset == IN_CLRIP {
            for src in 1..=31u8 {
                if value & (1 << src) != 0 {
                    self.try_clear_pending(domain, src, false);
                }
            }
        } else if offset == SETIE {
            for src in 1..=31u8 {
                if value & (1 << src) != 0 && self.active_in(domain, src).is_some() {
                    self.enable_set(domain, src, true);
                }
            }
        } else if offset == CLRIE {
            for src in 1..=31u8 {
                if value & (1 << src) != 0 && self.active_in(domain, src).is_some() {
                    self.enable_set(domain, src, false);
                }
            }
        } else if offset == SETIPNUM || offset == SETIPNUM_LE {
            if (1..=31).contains(&value) {
                self.try_set_pending(domain, value as u8, false);
            }
        } else if offset == CLRIPNUM {
            if (1..=31).contains(&value) {
                self.try_clear_pending(domain, value as u8, false);
            }
        } else if offset == SETIENUM {
            if (1..=31).contains(&value) {
                let src = value as u8;
                if self.active_in(domain, src).is_some() {
                    self.enable_set(domain, src, true);
                }
            }
        } else if offset == CLRIENUM {
            if (1..=31).contains(&value) {
                let src = value as u8;
                if self.active_in(domain, src).is_some() {
                    self.enable_set(domain, src, false);
                }
            }
        } else if (TARGET_BASE + 4..=TARGET_END).contains(&offset) && offset.is_multiple_of(4) {
            let src = ((offset - TARGET_BASE) / 4) as u8;
            if self.active_in(domain, src).is_some() {
                let canonical = self.canonical_target(domain, value);
                self.target_set(domain, src, canonical);
            }
        } else if offset == GENMSI && self.mode == AplicDeliveryMode::Msi {
            let masked = value & 0xFFFC_07FF;
            self.genmsi[domain.idx()] = masked;
            let hart = ((masked >> 18) & 0x3FFF) as u16;
            let eiid = (masked & 0x7FF) as u16;
            let address = self.address_of(domain.domain(), hart, 0);
            self.outbox.push(ModelRequest {
                domain: domain.domain(),
                address,
                eiid,
                source: None,
            });
            self.cov.genmsi = true;
        }
    }

    fn topi(&mut self, domain: ModelDomain, hart: u32) -> u32 {
        if hart >= self.harts {
            return 0;
        }
        let threshold = self.ithreshold[domain.idx()][hart as usize];
        let mut candidates: Vec<(u8, u8)> = Vec::new();
        for src in 1..=31u8 {
            let Some(_mode) = self.active_in(domain, src) else {
                continue;
            };
            if !self.pending_get(domain, src) || !self.enable_get(domain, src) {
                continue;
            }
            let target = self.target_get(domain, src);
            if (target >> 18) & 0x3FFF != hart {
                continue;
            }
            let priority = (target & 0xFF) as u8;
            if priority == 0 {
                continue;
            }
            if threshold != 0 && priority >= threshold {
                self.cov.threshold_blocked = true;
                continue;
            }
            if candidates.iter().any(|&(p, _)| p == priority) {
                self.cov.tie_pick = true;
            }
            candidates.push((priority, src));
        }
        candidates.sort_by_key(|&(priority, src)| (priority, src));
        match candidates.first() {
            Some(&(priority, src)) => (u32::from(src) << 16) | u32::from(priority),
            None => 0,
        }
    }

    fn read_word(&mut self, domain: ModelDomain, offset: u64) -> u32 {
        if (IDC_BASE..IDC_BASE + 0x4000).contains(&offset) {
            if self.mode != AplicDeliveryMode::Direct {
                return 0;
            }
            let rel = offset - IDC_BASE;
            let hart = (rel / 32) as u32;
            if hart >= self.harts {
                return 0;
            }
            let reg = rel % 32;
            let bit = 1u32 << hart;
            let d = domain.idx();
            return match reg {
                0 => u32::from(self.idelivery[d] & bit != 0),
                4 => u32::from(self.iforce[d] & bit != 0),
                8 => u32::from(self.ithreshold[d][hart as usize]),
                0x18 => self.topi(domain, hart),
                0x1C => {
                    let value = self.topi(domain, hart);
                    if value != 0 {
                        let src = ((value >> 16) & 0x3FF) as u8;
                        self.try_clear_pending(domain, src, true);
                    } else if self.iforce[d] & bit != 0 {
                        self.iforce[d] &= !bit;
                        self.cov.iforce_spurious = true;
                    }
                    value
                }
                _ => 0,
            };
        }
        if offset == DOMAINCFG {
            let dm = if self.mode == AplicDeliveryMode::Msi {
                4
            } else {
                0
            };
            return 0x8000_0000 | (u32::from(self.ie[domain.idx()]) << 8) | dm;
        }
        if (0x4..=0xFFC).contains(&offset) && offset.is_multiple_of(4) {
            let src = (offset / 4) as u8;
            if !(1..=31).contains(&src) {
                return 0;
            }
            let s = &self.sources[src as usize];
            return match domain {
                ModelDomain::Root => {
                    if s.delegated {
                        SOURCECFG_D
                    } else {
                        s.root_mode.raw()
                    }
                }
                ModelDomain::Child => {
                    if s.delegated {
                        s.child_mode.raw()
                    } else {
                        0
                    }
                }
            };
        }
        if (MMSI_LOW..=SMSI_HIGH).contains(&offset)
            && offset.is_multiple_of(4)
            && self.mode == AplicDeliveryMode::Msi
            && domain == ModelDomain::Root
        {
            return match offset {
                MMSI_LOW => self.msi_cfg[0],
                MMSI_HIGH => self.msi_cfg[1],
                SMSI_LOW => self.msi_cfg[2],
                SMSI_HIGH => self.msi_cfg[3],
                _ => 0,
            };
        }
        if offset == SETIP {
            let mut v = 0;
            for src in 1..=31u8 {
                if self.owner(src) == Some(domain) && self.pending_get(domain, src) {
                    v |= 1 << src;
                }
            }
            return v;
        }
        if offset == SETIE {
            let mut v = 0;
            for src in 1..=31u8 {
                if self.owner(src) == Some(domain) && self.enable_get(domain, src) {
                    v |= 1 << src;
                }
            }
            return v;
        }
        if offset == IN_CLRIP {
            let mut v = 0;
            for src in 1..=31u8 {
                if let Some(mode) = self.active_in(domain, src) {
                    if mode.rectified(self.wire_high(src)) {
                        v |= 1 << src;
                    }
                }
            }
            return v;
        }
        if (TARGET_BASE + 4..=TARGET_END).contains(&offset) && offset.is_multiple_of(4) {
            let src = ((offset - TARGET_BASE) / 4) as u8;
            if self.active_in(domain, src).is_some() {
                return self.target_get(domain, src);
            }
            return 0;
        }
        if offset == GENMSI && self.mode == AplicDeliveryMode::Msi {
            return self.genmsi[domain.idx()];
        }
        0
    }

    fn take_msi(&mut self) -> Vec<ModelRequest> {
        if self.mode != AplicDeliveryMode::Msi {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut pending_sources = Vec::new();
        for src in 1..=31u8 {
            if let Some(domain) = self.owner(src) {
                if self.ie[domain.idx()]
                    && self.pending_get(domain, src)
                    && self.enable_get(domain, src)
                {
                    pending_sources.push((src, domain));
                }
            }
        }
        if pending_sources.len() > 1 {
            self.cov.multi_forward = true;
        }
        for (src, domain) in pending_sources {
            let target = self.target_get(domain, src);
            let hart = ((target >> 18) & 0x3FFF) as u16;
            let guest = if domain == ModelDomain::Child && self.has_h {
                ((target >> 12) & 0x3F) as u8
            } else {
                0
            };
            let eiid = (target & 0x7FF) as u16;
            let address = self.address_of(domain.domain(), hart, guest);
            self.pending_set(domain, src, false);
            if self.sources[src as usize].prev_rect {
                // Held level sources need setipnum to be forwarded again.
                self.cov.level_awaiting_setip = self.cov.level_awaiting_setip || true;
            }
            self.cov.forwarded = true;
            out.push(ModelRequest {
                domain: domain.domain(),
                address,
                eiid,
                source: Some(src),
            });
        }
        out.append(&mut self.outbox);
        out
    }
}

fn next_rand(state: &mut u64) -> u32 {
    // SplitMix64-ish low bits, deterministic.
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z ^ (z >> 31)) >> 32) as u32
}

fn run_model(mode: AplicDeliveryMode, seed: u64) {
    let mut app = Aplic::new(mode, 2, true);
    configure_valid_msi(&mut app);
    let mut model = Model::new(mode, 2, true);
    model.write_word(ModelDomain::Root, MMSI_LOW, 0x0002_4000);
    model.write_word(ModelDomain::Root, MMSI_HIGH, 2 << 12);
    model.write_word(ModelDomain::Root, SMSI_LOW, 0x0002_8000);
    model.write_word(ModelDomain::Root, SMSI_HIGH, 3 << 20);
    if mode == AplicDeliveryMode::Direct {
        // Deterministic prologue biases direct IDC priority ties, threshold
        // blocking, priority-zero WARL, claim retention and spurious iforce.
        let d = ModelDomain::Root;
        let seq = [
            (scfg_off(1), 1u32),
            (scfg_off(2), 1u32),
            (scfg_off(3), 1u32),
            (scfg_off(4), 6u32),
            (target_off(1), 2u32),
            (target_off(2), 2u32),
            (target_off(3), 3u32),
            (target_off(4), 1u32),
        ];
        for (off, value) in seq {
            app.write_guest_word(AplicDomain::Root, off, value);
            model.write_word(d, off, value);
        }
        for src in 1..=4u32 {
            app.write_guest_word(AplicDomain::Root, SETIENUM, src);
            model.write_word(d, SETIENUM, src);
        }
        for src in 1..=3u32 {
            app.write_guest_word(AplicDomain::Root, SETIPNUM, src);
            model.write_word(d, SETIPNUM, src);
        }
        app.apply_source_level(4, true);
        model.apply_wire(4, true);
        for (off, value) in [
            (idc_off(0, 0x00), 1u32),
            (idc_off(0, 0x04), 1u32),
            (idc_off(0, 0x08), 3u32),
            (DOMAINCFG, 1u32 << 8),
        ] {
            app.write_guest_word(AplicDomain::Root, off, value);
            model.write_word(d, off, value);
        }
        let topi = app.read_guest_word(AplicDomain::Root, idc_off(0, 0x18));
        assert_eq!(topi, model.read_word(d, idc_off(0, 0x18)));
        let _ = app.read_guest_word(AplicDomain::Root, idc_off(0, 0x1C));
        let _ = model.read_word(d, idc_off(0, 0x1C));
        app.apply_source_level(4, false);
        model.apply_wire(4, false);
        for _ in 0..4 {
            let got = app.read_guest_word(AplicDomain::Root, idc_off(0, 0x1C));
            let expected = model.read_word(d, idc_off(0, 0x1C));
            assert_eq!(got, expected);
        }
        let got = app.read_guest_word(AplicDomain::Root, idc_off(0, 0x18));
        let expected = model.read_word(d, idc_off(0, 0x18));
        assert_eq!(got, expected);
        let got = app.read_guest_word(AplicDomain::Root, idc_off(0, 0x1C));
        let expected = model.read_word(d, idc_off(0, 0x1C));
        assert_eq!(got, expected);
        // Priority zero maps to 1.
        app.write_guest_word(AplicDomain::Root, target_off(1), 0);
        model.write_word(d, target_off(1), 0);
    }
    if mode == AplicDeliveryMode::Msi {
        let modes = [0u32, 1, 4, 5, 6, 7];
        for (idx, sm) in modes.into_iter().enumerate() {
            let src = (idx + 1) as u32;
            app.write_guest_word(AplicDomain::Root, scfg_off(src), SOURCECFG_D);
            model.write_word(ModelDomain::Root, scfg_off(src), SOURCECFG_D);
            app.write_guest_word(AplicDomain::Supervisor, scfg_off(src), sm);
            model.write_word(ModelDomain::Child, scfg_off(src), sm);
        }
        // Root held Level1 source, forwarding and setipnum retrigger.
        let lvl_src = 10u32;
        macro_rules! w {
            ($off:expr, $val:expr) => {{
                app.write_guest_word(AplicDomain::Root, $off, $val);
                model.write_word(ModelDomain::Root, $off, $val);
            }};
        }
        w!(scfg_off(lvl_src), 6);
        w!(target_off(lvl_src), 5);
        w!(SETIENUM, lvl_src);
        w!(DOMAINCFG, 1 << 8);
        app.apply_source_level(lvl_src, true);
        model.apply_wire(lvl_src as u8, true);
        let got: Vec<ModelRequest> = app
            .take_msi_requests()
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(got, model.take_msi());
        w!(SETIPNUM, lvl_src);
        let got: Vec<ModelRequest> = app
            .take_msi_requests()
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(got, model.take_msi());
        // Two sources eligible together forward in ascending order.
        w!(DOMAINCFG, 0);
        for (src, eiid) in [(11u32, 33u32), (12u32, 22u32)] {
            w!(scfg_off(src), 1);
            w!(target_off(src), eiid);
            w!(SETIENUM, src);
            w!(SETIPNUM, src);
        }
        w!(DOMAINCFG, 1 << 8);
        let got: Vec<ModelRequest> = app
            .take_msi_requests()
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(got, model.take_msi());
        // S guest index nonzero.
        w!(scfg_off(13), SOURCECFG_D);
        app.write_guest_word(AplicDomain::Supervisor, scfg_off(13), 1);
        model.write_word(ModelDomain::Child, scfg_off(13), 1);
        app.write_guest_word(AplicDomain::Supervisor, target_off(13), (1 << 12) | 7);
        model.write_word(ModelDomain::Child, target_off(13), (1 << 12) | 7);
        app.write_guest_word(AplicDomain::Supervisor, SETIENUM, 13);
        model.write_word(ModelDomain::Child, SETIENUM, 13);
        app.write_guest_word(AplicDomain::Supervisor, DOMAINCFG, 1 << 8);
        model.write_word(ModelDomain::Child, DOMAINCFG, 1 << 8);
        app.write_guest_word(AplicDomain::Supervisor, SETIPNUM, 13);
        model.write_word(ModelDomain::Child, SETIPNUM, 13);
        let got: Vec<ModelRequest> = app
            .take_msi_requests()
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(got, model.take_msi());
        // Extempore genmsi and MSI configuration lock.
        w!(GENMSI, 9);
        let got: Vec<ModelRequest> = app
            .take_msi_requests()
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(got, model.take_msi());
        w!(MMSI_HIGH, 0x8000_0000 | (2 << 12));
        assert_eq!(
            app.read_guest_word(AplicDomain::Root, MMSI_HIGH),
            model.read_word(ModelDomain::Root, MMSI_HIGH)
        );
        // Reset so randomized MSI configuration remains writable; coverage persists.
        app.reset();
        model.reset();
        app.write_guest_word(AplicDomain::Root, MMSI_LOW, 0x0002_4000);
        model.write_word(ModelDomain::Root, MMSI_LOW, 0x0002_4000);
        app.write_guest_word(AplicDomain::Root, MMSI_HIGH, 2 << 12);
        model.write_word(ModelDomain::Root, MMSI_HIGH, 2 << 12);
        app.write_guest_word(AplicDomain::Root, SMSI_LOW, 0x0002_8000);
        model.write_word(ModelDomain::Root, SMSI_LOW, 0x0002_8000);
        app.write_guest_word(AplicDomain::Root, SMSI_HIGH, 3 << 20);
        model.write_word(ModelDomain::Root, SMSI_HIGH, 3 << 20);
    }
    let mut rng = seed;
    let domains = [ModelDomain::Root, ModelDomain::Child];
    for step in 0..5000 {
        let action = next_rand(&mut rng) % 20;
        let domain = domains[(next_rand(&mut rng) % 2) as usize];
        let src = 1 + (next_rand(&mut rng) % 4) as u8;
        match action {
            0..=2 => {
                let high = next_rand(&mut rng) & 1 != 0;
                app.apply_source_level(u32::from(src), high);
                model.apply_wire(src, high);
            }
            3..=5 => {
                let r = next_rand(&mut rng);
                let value = if r.is_multiple_of(11)
                    || (domain == ModelDomain::Child && r.is_multiple_of(3))
                {
                    SOURCECFG_D | (r & 0x3FF)
                } else {
                    [0u32, 1, 4, 5, 6, 7, 2, 3][(r % 8) as usize]
                        | if r & 0x100 != 0 { 0xF800_0000 } else { 0 }
                };
                app.write_guest_word(domain.domain(), scfg_off(u32::from(src)), value);
                model.write_word(domain, scfg_off(u32::from(src)), value);
            }
            6..=7 => {
                let value = rng_target(&mut rng);
                app.write_guest_word(domain.domain(), target_off(u32::from(src)), value);
                model.write_word(domain, target_off(u32::from(src)), value);
            }
            8 => {
                app.write_guest_word(domain.domain(), DOMAINCFG, 1 << 8);
                model.write_word(domain, DOMAINCFG, 1 << 8);
            }
            9 => {
                let value = 1u32 << src;
                let offset = match next_rand(&mut rng) % 4 {
                    0 => SETIP,
                    1 => IN_CLRIP,
                    2 => SETIE,
                    _ => CLRIE,
                };
                app.write_guest_word(domain.domain(), offset, value);
                model.write_word(domain, offset, value);
            }
            10 => {
                let (offset, value) = match next_rand(&mut rng) % 6 {
                    0 => (SETIPNUM, u32::from(src)),
                    1 => (CLRIPNUM, u32::from(src)),
                    2 => (SETIENUM, u32::from(src)),
                    3 => (CLRIENUM, u32::from(src)),
                    4 => (SETIPNUM_LE, u32::from(src)),
                    _ => (SETIPNUM_BE, u32::from(src)),
                };
                app.write_guest_word(domain.domain(), offset, value);
                model.write_word(domain, offset, value);
            }
            11 => {
                let offset = match next_rand(&mut rng) % 4 {
                    0 => MMSI_LOW,
                    1 => MMSI_HIGH,
                    2 => SMSI_LOW,
                    _ => SMSI_HIGH,
                };
                let mut value = next_rand(&mut rng);
                if next_rand(&mut rng).is_multiple_of(23) {
                    value |= 0x8000_0000;
                }
                app.write_guest_word(domain.domain(), offset, value);
                model.write_word(domain, offset, value);
            }
            12 => {
                let value = (next_rand(&mut rng) & 0x3FFF) << 18 | (next_rand(&mut rng) & 0x7FF);
                app.write_guest_word(domain.domain(), GENMSI, value);
                model.write_word(domain, GENMSI, value);
            }
            13..=15 => {
                let hart = next_rand(&mut rng) % 3;
                let reg = match next_rand(&mut rng) % 5 {
                    0 => 0x00,
                    1 => 0x04,
                    2 => 0x08,
                    3 => 0x18,
                    _ => 0x1C,
                };
                let value = match reg {
                    0 | 0x04 => next_rand(&mut rng) % 3,
                    0x08 => next_rand(&mut rng) % 5,
                    _ => 0xFFFF_FFFF,
                };
                let offset = idc_off(hart, reg);
                app.write_guest_word(domain.domain(), offset, value);
                model.write_word(domain, offset, value);
            }
            16..=18 => {}
            _ => {
                app.reset();
                model.reset();
            }
        }
        // Random reads compare observable register state, including claimi side effects.
        for _ in 0..6 {
            let read_domain = domains[(next_rand(&mut rng) % 2) as usize];
            let r = next_rand(&mut rng) % 14;
            let offset = match r {
                0 => DOMAINCFG,
                1 => scfg_off(u32::from(src)),
                2 => target_off(u32::from(src)),
                3 => SETIP,
                4 => SETIE,
                5 => IN_CLRIP,
                6 => MMSI_LOW,
                7 => MMSI_HIGH,
                8 => GENMSI,
                9 if mode == AplicDeliveryMode::Direct => idc_off(next_rand(&mut rng) % 3, 0x18),
                10 if mode == AplicDeliveryMode::Direct => idc_off(next_rand(&mut rng) % 3, 0x1C),
                11 if mode == AplicDeliveryMode::Direct => idc_off(next_rand(&mut rng) % 3, 0x08),
                12 if mode == AplicDeliveryMode::Direct => idc_off(next_rand(&mut rng) % 3, 0x00),
                _ => 0x1BC8,
            };
            let got = app.read_guest_word(read_domain.domain(), offset);
            let expected = model.read_word(read_domain, offset);
            assert_eq!(
                got, expected,
                "mode={mode:?} step={step} action={action} domain={read_domain:?} offset={offset:#x} src={src}"
            );
        }
        let got = app.take_msi_requests();
        let expected = model.take_msi();
        let got_requests: Vec<ModelRequest> = got
            .into_iter()
            .map(|r| ModelRequest {
                domain: r.domain,
                address: r.address,
                eiid: r.eiid,
                source: r.source,
            })
            .collect();
        assert_eq!(
            got_requests, expected,
            "mode={mode:?} step={step} action={action} MSI requests differ"
        );
    }
    let cov = model.cov;
    for (i, label) in ["inactive", "detached", "edge1", "edge0", "level1", "level0"]
        .iter()
        .enumerate()
    {
        assert!(
            cov.root_modes[i],
            "missing root mode {label} in {mode:?} run"
        );
    }
    if mode == AplicDeliveryMode::Msi {
        for (i, label) in ["inactive", "detached", "edge1", "edge0", "level1", "level0"]
            .iter()
            .enumerate()
        {
            assert!(
                cov.child_modes[i],
                "missing child mode {label} in {mode:?} run"
            );
        }
        assert!(
            cov.delegated && cov.undelegated,
            "delegation transitions missing"
        );
        assert!(cov.leaf_d, "leaf D=1 writes missing");
        assert!(
            cov.set_pending && cov.clear_pending,
            "pending set/clear coverage missing"
        );
        assert!(
            cov.forwarded && cov.multi_forward,
            "forwarding coverage missing"
        );
        assert!(
            cov.level_awaiting_setip,
            "held level awaiting setipnum missing"
        );
        assert!(cov.genmsi, "genmsi coverage missing");
        assert!(cov.msi_lock, "MSI lock coverage missing");
        assert!(cov.guest_nonzero, "guest index coverage missing");
        assert!(
            cov.direct_while_msi,
            "IDC write in MSI mode coverage missing"
        );
    } else {
        assert!(
            cov.delegated && cov.undelegated,
            "delegation transitions missing"
        );
        assert!(cov.leaf_d, "leaf D=1 writes missing");
        assert!(
            cov.set_pending && cov.clear_pending,
            "pending set/clear coverage missing"
        );
        assert!(cov.claim_cleared, "claim clearing missing");
        assert!(cov.claim_kept_level, "direct level claim retention missing");
        assert!(cov.iforce_spurious, "iforce spurious claim missing");
        assert!(cov.threshold_blocked, "threshold blocking missing");
        assert!(cov.tie_pick, "priority tie coverage missing");
        assert!(cov.prio_zero, "priority-zero WARL coverage missing");
        assert!(!cov.direct_while_msi);
    }
}

fn rng_target(rng: &mut u64) -> u32 {
    let hart = next_rand(rng) % 2;
    let guest = next_rand(rng) % 2;
    let eiid = next_rand(rng) % 8;
    let prio = match next_rand(rng) % 4 {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    };
    (hart << 18) | (guest << 12) | (eiid << 8) | prio | (next_rand(rng) & 0x7FF)
}

#[test]
fn aplic_matches_independent_shadow_model_randomized() {
    run_model(AplicDeliveryMode::Direct, 0x1234_5678_9ABC_DEF0);
    run_model(AplicDeliveryMode::Msi, 0x0FED_CBA9_8765_4321);
}

#[test]
fn registers_of_unimplemented_sources_never_alias_implemented_ones() {
    for mode in [AplicDeliveryMode::Direct, AplicDeliveryMode::Msi] {
        for domain in [AplicDomain::Root, AplicDomain::Supervisor] {
            let mut app = Aplic::new(mode, 1, true);
            for source in 1..=APLIC_NUM_SOURCES {
                if domain == AplicDomain::Supervisor {
                    app.write_guest_word(AplicDomain::Root, scfg_off(source), SOURCECFG_D);
                }
                app.write_guest_word(domain, scfg_off(source), sourcecfg(1));
                app.write_guest_word(domain, target_off(source), source);
            }
            let before = app.snapshot_state().unwrap();
            for source in APLIC_SOURCE_BOUND..=1023 {
                for offset in [scfg_off(source), target_off(source)] {
                    app.write_guest_word(domain, offset, 0x0004_0006);
                    assert_eq!(app.read_guest_word(domain, offset), 0, "source {source}");
                }
            }
            assert_eq!(app.snapshot_state().unwrap(), before);
        }
    }
}

#[test]
fn direct_mode_snapshot_round_trips_live_idc_state() {
    let mut app = Aplic::new(AplicDeliveryMode::Direct, 2, true);
    for domain in [AplicDomain::Root, AplicDomain::Supervisor] {
        app.write_guest_word(domain, idc_off(1, 0x00), 1);
        app.write_guest_word(domain, idc_off(1, 0x04), 1);
        app.write_guest_word(domain, idc_off(1, 0x08), 7);
    }
    let snapshot = app.snapshot_state().unwrap();
    let decoded = AplicSnapshot::decode(&snapshot.encode()).unwrap();
    assert_eq!(decoded, snapshot);
    let mut restored = Aplic::new(AplicDeliveryMode::Direct, 2, true);
    restored.restore_state(&decoded).unwrap();
    assert_eq!(restored.snapshot_state().unwrap(), snapshot);

    // MSI-only state is still impossible in direct mode.
    let mut bad = snapshot.clone();
    bad.genmsi[0] = 1;
    assert!(AplicSnapshot::decode(&bad.encode()).is_err());
    let mut bad = snapshot;
    bad.msi_cfg[0] = 1;
    assert!(AplicSnapshot::decode(&bad.encode()).is_err());
}

#[test]
fn snapshot_rejects_impossible_level_pending_bits() {
    for (mode, wire, pending, legal) in [
        (AplicDeliveryMode::Direct, false, true, false),
        (AplicDeliveryMode::Direct, true, false, false),
        (AplicDeliveryMode::Direct, true, true, true),
        (AplicDeliveryMode::Msi, false, true, false),
        (AplicDeliveryMode::Msi, true, false, true),
        (AplicDeliveryMode::Msi, true, true, true),
    ] {
        let mut app = Aplic::new(mode, 1, false);
        app.write_guest_word(AplicDomain::Root, scfg_off(3), sourcecfg(6));
        app.write_guest_word(AplicDomain::Root, target_off(3), 1);
        set_wire(&mut app, 3, wire);
        let mut snapshot = app.snapshot_state().unwrap();
        snapshot.pending[0] = u32::from(pending) << 3;
        assert_eq!(
            AplicSnapshot::decode(&snapshot.encode()).is_ok(),
            legal,
            "{mode:?} wire={wire} pending={pending}"
        );
    }
}
