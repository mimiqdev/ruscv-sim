//! Milestone 10-B part 1 component proofs at the Machine/Platform boundary.

use super::*;
use crate::csr::AiaMode;
use crate::physical::{
    PhysicalAccessKind, PhysicalRequest, PhysicalTargetRejectionReason, PhysicalWidth,
};
use crate::platform::{
    MmioTraceFilter, MmioTraceRecord, MmioTraceResult, MmioTraceSink, PresentedInterruptLines,
    SYSTEM_BUS_APLIC_ROOT_BASE, SYSTEM_BUS_APLIC_S_BASE, SYSTEM_BUS_PLIC_GATEWAY,
    SYSTEM_BUS_UART_BASE,
};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

const BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 0x2_0000;
const TOHOST: u64 = BASE + 0x1000;
const ROOT_BASE: u64 = SYSTEM_BUS_APLIC_ROOT_BASE;
const S_BASE: u64 = SYSTEM_BUS_APLIC_S_BASE;

const DOMAINCFG: u64 = 0x0000;
const SOURCECFG_BASE: u64 = 0x0004;
const MMSI_LOW: u64 = 0x1BC0;
const MMSI_HIGH: u64 = 0x1BC4;
const SMSI_LOW: u64 = 0x1BC8;
const SMSI_HIGH: u64 = 0x1BCC;
const SETIP: u64 = 0x1C00;
const SETIPNUM: u64 = 0x1CDC;
const IN_CLRIP: u64 = 0x1D00;
const SETIENUM: u64 = 0x1EDC;
const TARGET_BASE: u64 = 0x3000;
const IDC_BASE: u64 = 0x4000;

const SOURCECFG_D: u32 = 1 << 10;

fn loop_image() -> Arc<LoadImage> {
    let code: [u32; 2] = [0x0010_8093, 0xffdf_f06f];
    let raw: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    Arc::new(LoadImage::from_raw_binary(BASE, BASE, &raw).unwrap())
}

fn aplic_machine(
    mode: AiaMode,
    geilen: u8,
    hypervisor: bool,
    num_harts: u32,
    trace: Option<Arc<dyn MmioTraceSink>>,
) -> Machine {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(mode)
        .with_geilen(geilen)
        .with_hypervisor(hypervisor)
        .with_num_harts(num_harts)
        .with_smp_slice_turns(NonZeroU64::new(64).unwrap());
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    cfg.mmio_trace = trace;
    let machine = Machine::new(cfg);
    machine.install(loop_image()).unwrap();
    machine.resume().unwrap();
    machine
}

fn data_port(machine: &Machine) -> crate::core::SharedDataAccess {
    let domain = machine.inner.installed.lock().unwrap();
    domain.as_ref().unwrap().platform.data.clone()
}

fn write_word(machine: &Machine, addr: u64, value: u32) -> Result<(), String> {
    let port = data_port(machine);
    let bytes = value.to_le_bytes();
    let req = PhysicalRequest::data_write(addr, PhysicalWidth::Word, &bytes)
        .map_err(|e| e.to_string())?;
    let result = port
        .lock()
        .unwrap()
        .access(req)
        .map(|_| ())
        .map_err(|e| e.to_string());
    result
}

fn read_word(machine: &Machine, addr: u64) -> Result<u32, String> {
    let port = data_port(machine);
    let req = PhysicalRequest::data_read(addr, PhysicalWidth::Word).map_err(|e| e.to_string())?;
    let resp = port
        .lock()
        .unwrap()
        .access(req)
        .map_err(|e| e.to_string())?;
    let bytes = resp.read_bytes().ok_or("no read bytes")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn write_byte(machine: &Machine, addr: u64, value: u8) -> Result<(), String> {
    let port = data_port(machine);
    let bytes = [value];
    let req = PhysicalRequest::data_write(addr, PhysicalWidth::Byte, &bytes)
        .map_err(|e| e.to_string())?;
    let result = port
        .lock()
        .unwrap()
        .access(req)
        .map(|_| ())
        .map_err(|e| e.to_string());
    result
}

fn lines(machine: &Machine, hart: u32) -> PresentedInterruptLines {
    let domain = machine.inner.installed.lock().unwrap();
    domain
        .as_ref()
        .unwrap()
        .platform
        .interrupt_lines_for_hart(hart)
        .unwrap()
}

fn sourcecfg_off(source: u32) -> u64 {
    SOURCECFG_BASE + (u64::from(source) - 1) * 4
}

fn target_off(source: u32) -> u64 {
    TARGET_BASE + u64::from(source) * 4
}

fn idc_off(hart: u32, reg: u64) -> u64 {
    IDC_BASE + u64::from(hart) * 32 + reg
}

struct CaptureSink {
    filter: MmioTraceFilter,
    records: Mutex<Vec<MmioTraceRecord>>,
}

impl CaptureSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            filter: MmioTraceFilter::All,
            records: Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<MmioTraceRecord> {
        std::mem::take(&mut *self.records.lock().unwrap())
    }

    fn take_platform_msis(&self) -> Vec<MmioTraceRecord> {
        self.take()
            .into_iter()
            .filter(|record| record.hart_id.is_none())
            .collect()
    }
}

impl MmioTraceSink for CaptureSink {
    fn filter(&self) -> &MmioTraceFilter {
        &self.filter
    }

    fn record(&self, record: &MmioTraceRecord) {
        self.records.lock().unwrap().push(record.clone());
    }
}

fn configure_valid_msi(machine: &Machine, m_low: u32, m_high: u32, s_low: u32, s_high: u32) {
    write_word(machine, ROOT_BASE + MMSI_LOW, m_low).unwrap();
    write_word(machine, ROOT_BASE + MMSI_HIGH, m_high).unwrap();
    write_word(machine, ROOT_BASE + SMSI_LOW, s_low).unwrap();
    write_word(machine, ROOT_BASE + SMSI_HIGH, s_high).unwrap();
}

fn default_msi_config(machine: &Machine) {
    // M base PPN 0x24000, LHXW=2, LHXS=0, HHXW=0, HHXS=0.
    // S base PPN 0x28000, LHXS=3 (guest page stride); S shares LHXW.
    configure_valid_msi(machine, 0x0002_4000, 2 << 12, 0x0002_8000, 3 << 20);
}

fn msi_target(hart: u32, guest: u32, eiid: u32) -> u32 {
    (hart << 18) | (guest << 12) | eiid
}

#[test]
fn aplic_direct_lines_mmio_rules_host_uart_and_gateway() {
    let machine = aplic_machine(AiaMode::Aplic, 0, false, 2, None);

    // Root Level1 source 5 -> Hart 1 with IDC enabled and IE set.
    write_word(&machine, ROOT_BASE + sourcecfg_off(5), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(5), (1 << 18) | 1).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 5).unwrap();
    write_word(&machine, ROOT_BASE + idc_off(1, 0), 1).unwrap();
    write_word(&machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
    machine.set_external_irq(5, true).unwrap();
    assert!(lines(&machine, 1).meip);
    assert!(!lines(&machine, 0).meip);
    assert_eq!(read_word(&machine, ROOT_BASE + SETIP).unwrap(), 1 << 5);
    // Claim reports source and priority; direct Level pending stays asserted.
    assert_eq!(
        read_word(&machine, ROOT_BASE + idc_off(1, 0x1C)).unwrap(),
        (5 << 16) | 1
    );
    assert!(lines(&machine, 1).meip);
    assert_eq!(read_word(&machine, ROOT_BASE + SETIP).unwrap(), 1 << 5);
    machine.set_external_irq(5, false).unwrap();
    assert!(!lines(&machine, 1).meip);
    assert_eq!(read_word(&machine, ROOT_BASE + SETIP).unwrap(), 0);

    // Delegated S-level Level1 source 7 -> Hart 0 SEIP.
    write_word(&machine, ROOT_BASE + sourcecfg_off(7), SOURCECFG_D).unwrap();
    write_word(&machine, S_BASE + sourcecfg_off(7), 6).unwrap();
    write_word(&machine, S_BASE + target_off(7), 1).unwrap();
    write_word(&machine, S_BASE + SETIENUM, 7).unwrap();
    write_word(&machine, S_BASE + idc_off(0, 0), 1).unwrap();
    write_word(&machine, S_BASE + DOMAINCFG, 1 << 8).unwrap();
    machine.set_external_irq(7, true).unwrap();
    assert!(lines(&machine, 0).seip);
    assert!(!lines(&machine, 0).meip);
    assert_eq!(read_word(&machine, S_BASE + SETIP).unwrap(), 1 << 7);
    assert_eq!(read_word(&machine, ROOT_BASE + SETIP).unwrap(), 0);
    machine.set_external_irq(7, false).unwrap();
    assert!(!lines(&machine, 0).seip);

    // Source gateway aperture drives source 1 into the APLIC and back out.
    write_word(&machine, ROOT_BASE + sourcecfg_off(1), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(1), 1).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 1).unwrap();
    write_word(&machine, ROOT_BASE + idc_off(0, 0), 1).unwrap();
    write_word(&machine, SYSTEM_BUS_PLIC_GATEWAY, 1).unwrap();
    assert!(lines(&machine, 0).meip);
    write_word(&machine, SYSTEM_BUS_PLIC_GATEWAY, 0).unwrap();
    assert!(!lines(&machine, 0).meip);

    // In-tree UART receive is a real level source 10.
    write_byte(&machine, SYSTEM_BUS_UART_BASE + 4, 0x08).unwrap(); // MCR OUT2
    write_byte(&machine, SYSTEM_BUS_UART_BASE + 1, 0x01).unwrap(); // IER ERBFI
    write_word(&machine, ROOT_BASE + sourcecfg_off(10), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(10), 1).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 10).unwrap();
    machine.receive_uart(b'Z').unwrap();
    assert!(lines(&machine, 0).meip);
    // Reading RBR clears the UART interrupt line and Level pending.
    let port = data_port(&machine);
    let req = PhysicalRequest::data_read(SYSTEM_BUS_UART_BASE, PhysicalWidth::Byte).unwrap();
    let _ = port.lock().unwrap().access(req).unwrap();
    write_word(&machine, ROOT_BASE + idc_off(0, 0), 1).unwrap();
    assert!(!lines(&machine, 0).meip);

    // MMIO access validation: wrong width, fetch, misalignment, atomics rejected.
    let port = data_port(&machine);
    for width in [
        PhysicalWidth::Byte,
        PhysicalWidth::Halfword,
        PhysicalWidth::Doubleword,
    ] {
        let req = PhysicalRequest::data_read(ROOT_BASE, width).unwrap();
        assert!(port.lock().unwrap().access(req).is_err());
    }
    let misaligned = PhysicalRequest::data_read(ROOT_BASE + 1, PhysicalWidth::Word).unwrap();
    assert!(port.lock().unwrap().access(misaligned).is_err());
    let fetch = PhysicalRequest::new(
        PhysicalAccessKind::Fetch,
        ROOT_BASE,
        PhysicalWidth::Word,
        None,
    )
    .unwrap();
    assert!(port.lock().unwrap().access(fetch).is_err());
    let atomic = crate::physical::AtomicRequest::load_reserved(
        ROOT_BASE,
        PhysicalWidth::Word,
        crate::physical::AtomicOrdering::default(),
    )
    .unwrap();
    assert!(port.lock().unwrap().access_atomic(atomic).is_err());
    // Reserved register offsets read zero and ignore writes.
    write_word(&machine, ROOT_BASE + 0x1C80, 0xFFFF_FFFF).unwrap();
    assert_eq!(read_word(&machine, ROOT_BASE + 0x1C80).unwrap(), 0);
    // Window bounds: end of root region is not decoded as child.
    assert!(read_word(&machine, ROOT_BASE + 0x8000).is_err());
    assert!(read_word(&machine, S_BASE + 0x8000).is_err());
}

#[test]
fn aplic_msi_delivery_trace_ordering_uart_and_dropped() {
    let sink = CaptureSink::new();
    let machine = aplic_machine(
        AiaMode::AplicImsic,
        1,
        true,
        2,
        Some(sink.clone() as Arc<dyn MmioTraceSink>),
    );
    default_msi_config(&machine);
    sink.take();

    // Root Level1 source 5 -> Hart 1 M file EIID 9.
    write_word(&machine, ROOT_BASE + sourcecfg_off(5), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(5), msi_target(1, 0, 9)).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 5).unwrap();
    write_word(&machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
    machine.set_external_irq(5, true).unwrap();
    {
        let domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_ref().unwrap();
        let csr = &installed.harts[1].core.state().csr;
        assert_ne!(csr.aia().unwrap().m_file.eip[0] & (1 << 9), 0);
        let bus = installed.platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
    let records = sink.take_platform_msis();
    assert_eq!(
        records.len(),
        1,
        "one trace record per APLIC MSI: {records:?}"
    );
    let rec = &records[0];
    assert_eq!(rec.device, "imsic-m");
    assert_eq!(rec.hart_id, None);
    assert_eq!(rec.initiating_pc, None);
    assert_eq!(rec.privilege, None);
    assert_eq!(rec.access, crate::platform::MmioTraceAccess::Write);
    assert_eq!(rec.width, 4);
    assert_eq!(rec.value, 9);
    assert_eq!(rec.paddr, 0x2400_0000 + 0x1000);
    assert_eq!(rec.result, MmioTraceResult::Ok);

    // Source pending cleared after forwarding; UART source stays asserted.
    assert_eq!(
        read_word(&machine, ROOT_BASE + SETIP).unwrap() & (1 << 5),
        0
    );
    assert_eq!(
        read_word(&machine, ROOT_BASE + IN_CLRIP).unwrap() & (1 << 5),
        1 << 5
    );
    // Re-asserting the same high level does not forward again.
    machine.set_external_irq(5, true).unwrap();
    assert!(sink.take_platform_msis().is_empty());
    // setipnum while held high re-arms and forwards exactly once.
    write_word(&machine, ROOT_BASE + SETIPNUM, 5).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].value, 9);

    // Simultaneous eligibility forwards in ascending source order.
    write_word(&machine, ROOT_BASE + DOMAINCFG, 0).unwrap();
    for (src, eiid) in [(6u32, 33u32), (2u32, 22u32)] {
        write_word(&machine, ROOT_BASE + sourcecfg_off(src), 1).unwrap();
        write_word(
            &machine,
            ROOT_BASE + target_off(src),
            msi_target(0, 0, eiid),
        )
        .unwrap();
        write_word(&machine, ROOT_BASE + SETIENUM, src).unwrap();
        write_word(&machine, ROOT_BASE + SETIPNUM, src).unwrap();
    }
    sink.take();
    write_word(&machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].value, 22);
    assert_eq!(records[1].value, 33);
    assert_eq!(records[0].device, "imsic-m");
    assert_eq!(records[0].paddr, 0x2400_0000);

    // UART source 10 through APLIC MSI with real in-tree UART level.
    write_byte(&machine, SYSTEM_BUS_UART_BASE + 4, 0x08).unwrap();
    write_byte(&machine, SYSTEM_BUS_UART_BASE + 1, 0x01).unwrap();
    write_word(&machine, ROOT_BASE + sourcecfg_off(10), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(10), msi_target(0, 0, 11)).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 10).unwrap();
    sink.take();
    machine.receive_uart(b'A').unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].value, 11);
    assert_ne!(
        machine
            .inspect()
            .unwrap()
            .hart
            .csr
            .aia()
            .map(|a| a.m_file.eip[0] & (1 << 11))
            .unwrap_or(0),
        0
    );
    // Drain UART RX: source goes low and re-arms for the next assertion.
    let port = data_port(&machine);
    let req = PhysicalRequest::data_read(SYSTEM_BUS_UART_BASE, PhysicalWidth::Byte).unwrap();
    let _ = port.lock().unwrap().access(req).unwrap();
    sink.take();
    machine.receive_uart(b'B').unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].value, 11);

    // Dropped MSI: invalid EIID 0 clears pending and emits Fault(PermissionDenied).
    write_word(&machine, ROOT_BASE + sourcecfg_off(4), 1).unwrap();
    write_word(&machine, ROOT_BASE + target_off(4), msi_target(0, 0, 0)).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 4).unwrap();
    write_word(&machine, ROOT_BASE + SETIPNUM, 4).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].result,
        MmioTraceResult::Fault(PhysicalTargetRejectionReason::PermissionDenied)
    );
    assert_eq!(
        read_word(&machine, ROOT_BASE + SETIP).unwrap() & (1 << 4),
        0
    );

    // Dropped MSI: misprogrammed base points at RAM; pending cleared, no RAM write.
    machine.write_mem(0x2000, &[0xAAu8; 8]).unwrap();
    configure_valid_msi(&machine, 0x0008_0000, 2 << 12, 0x0002_8000, 3 << 20);
    write_word(&machine, ROOT_BASE + target_off(4), msi_target(0, 0, 7)).unwrap();
    sink.take();
    write_word(&machine, ROOT_BASE + SETIPNUM, 4).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].result,
        MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped)
    );
    assert_eq!(records[0].paddr, 0x8000_0000);
    assert_eq!(machine.read_mem(0x2000, 8).unwrap(), vec![0xAAu8; 8]);
    assert_eq!(
        read_word(&machine, ROOT_BASE + SETIP).unwrap() & (1 << 4),
        0
    );

    // Dropped MSI: unimplemented guest file (guest index 2, GEILEN = 1).
    default_msi_config(&machine);
    write_word(&machine, ROOT_BASE + sourcecfg_off(8), SOURCECFG_D).unwrap();
    write_word(&machine, S_BASE + sourcecfg_off(8), 1).unwrap();
    write_word(&machine, S_BASE + target_off(8), msi_target(0, 2, 12)).unwrap();
    write_word(&machine, S_BASE + SETIENUM, 8).unwrap();
    write_word(&machine, S_BASE + DOMAINCFG, 1 << 8).unwrap();
    sink.take();
    write_word(&machine, S_BASE + SETIPNUM, 8).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].device, "imsic-s");
    assert_eq!(
        records[0].result,
        MmioTraceResult::Fault(PhysicalTargetRejectionReason::Unmapped)
    );
    // Valid guest index 1 reaches Hart 0 guest file 1 on the S aperture.
    write_word(&machine, S_BASE + target_off(8), msi_target(0, 1, 12)).unwrap();
    sink.take();
    write_word(&machine, S_BASE + SETIPNUM, 8).unwrap();
    let records = sink.take_platform_msis();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].result, MmioTraceResult::Ok);
    assert_eq!(records[0].paddr, 0x2800_0000 + 0x1000);
    {
        let mut domain = machine.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        installed.transfer_deposits();
        let csr = &installed.harts[0].core.state().csr;
        assert_ne!(csr.aia().unwrap().guest_files[0].eip[0] & (1 << 12), 0);
    }
}

#[test]
fn aplic_checkpoint_restores_level_awaiting_setipnum_and_rejects_bad_section() {
    let machine = aplic_machine(AiaMode::AplicImsic, 1, true, 1, None);
    default_msi_config(&machine);
    write_word(&machine, ROOT_BASE + sourcecfg_off(5), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(5), msi_target(0, 0, 5)).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 5).unwrap();
    write_word(&machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
    machine.set_external_irq(5, true).unwrap();
    // First MSI was forwarded; source remains asserted and awaits setipnum.
    assert_eq!(read_word(&machine, ROOT_BASE + SETIP).unwrap(), 0);
    assert_eq!(read_word(&machine, ROOT_BASE + IN_CLRIP).unwrap(), 1 << 5);
    machine.request_quiesce().unwrap();
    let report = machine.try_drain().unwrap();
    assert!(report.events.is_empty());
    let mut bytes = Vec::new();
    machine.checkpoint(&mut bytes).unwrap();
    let digest = machine.architectural_digest().unwrap();

    let restored = Machine::restore(std::io::Cursor::new(&bytes), RestoreHosts::default()).unwrap();
    assert_eq!(restored.architectural_digest().unwrap(), digest);
    // APLIC state incl. previous rectified input survived.
    assert_eq!(read_word(&restored, ROOT_BASE + IN_CLRIP).unwrap(), 1 << 5);
    assert_eq!(read_word(&restored, ROOT_BASE + SETIP).unwrap(), 0);
    restored.resume().unwrap();
    // Same wire level does not create a new MSI after restore.
    restored.set_external_irq(5, true).unwrap();
    {
        let domain = restored.inner.installed.lock().unwrap();
        let bus = domain.as_ref().unwrap().platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
    // setipnum re-arms and forwards synchronously into a deposit, then transfers.
    write_word(&restored, ROOT_BASE + SETIPNUM, 5).unwrap();
    {
        let mut domain = restored.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        let bus = installed.platform.native_bus().unwrap();
        assert!(!bus.lock().unwrap().imsic_deposits_empty());
        installed.transfer_deposits();
        let csr = &installed.harts[0].core.state().csr;
        assert_ne!(csr.aia().unwrap().m_file.eip[0] & (1 << 5), 0);
    }

    // Corrupt the APLIC section payload while keeping the container digest valid.
    fn sha256_hex(bytes: &[u8]) -> String {
        use super::replay::{to_hex, Sha256};
        to_hex(&Sha256::digest(bytes))
    }
    let header_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let mut header: serde_json::Value =
        serde_json::from_slice(&bytes[16..16 + header_len]).unwrap();
    let sections = header["sections"].as_array().unwrap().clone();
    let mut offset = 16 + header_len;
    let mut aplic_index = None;
    for (i, entry) in sections.iter().enumerate() {
        let len = entry["length"].as_u64().unwrap() as usize;
        if entry["tag"] == "platform.aplic" {
            aplic_index = Some((i, offset, len));
            break;
        }
        offset += len;
    }
    let (index, payload_offset, payload_len) = aplic_index.expect("APLIC section present");
    // Inner snapshot version sits after outer version (4) + length prefix (8).
    let inner_version_offset = payload_offset + 12;
    let mut corrupted = bytes.clone();
    corrupted[inner_version_offset..inner_version_offset + 4].copy_from_slice(&99u32.to_le_bytes());
    let payload = &corrupted[payload_offset..payload_offset + payload_len];
    let new_sha = sha256_hex(payload);
    header["sections"][index]["sha256"] = serde_json::Value::String(new_sha);
    let new_header = serde_json::to_vec(&header).unwrap();
    assert_eq!(new_header.len(), header_len);
    let mut body = Vec::new();
    body.extend_from_slice(&corrupted[..16]);
    body.extend_from_slice(&new_header);
    body.extend_from_slice(&corrupted[16 + header_len..corrupted.len() - 32]);
    let trailer = sha256_hex(&body);
    let digest_bytes = {
        // Reconstruct trailer bytes from hex digest.
        let raw = trailer.as_bytes();
        let mut out = Vec::with_capacity(32);
        for pair in raw.chunks(2) {
            let s = std::str::from_utf8(pair).unwrap();
            out.push(u8::from_str_radix(s, 16).unwrap());
        }
        out
    };
    body.extend_from_slice(&digest_bytes);
    let err = match Machine::restore(std::io::Cursor::new(&body), RestoreHosts::default()) {
        Ok(_) => panic!("malformed APLIC section must be rejected"),
        Err(err) => err.to_string(),
    };
    assert!(
        err.contains("platform.aplic"),
        "expected APLIC section rejection, got {err}"
    );
}

fn owned_port(owned: &OwnedMachine) -> crate::core::SharedDataAccess {
    owned.test_domain().platform.data.clone()
}

fn port_write_word(port: &crate::core::SharedDataAccess, addr: u64, value: u32) {
    let bytes = value.to_le_bytes();
    let req = PhysicalRequest::data_write(addr, PhysicalWidth::Word, &bytes).unwrap();
    port.lock().unwrap().access(req).unwrap();
}

fn port_write_byte(port: &crate::core::SharedDataAccess, addr: u64, value: u8) {
    let bytes = [value];
    let req = PhysicalRequest::data_write(addr, PhysicalWidth::Byte, &bytes).unwrap();
    port.lock().unwrap().access(req).unwrap();
}

fn owned_msi_machine() -> OwnedMachine {
    let mut cfg = MachineConfig::new(PlatformKind::Native)
        .with_aia(AiaMode::AplicImsic)
        .with_hypervisor(true);
    cfg.ram_size_override = Some(RAM_SIZE);
    cfg.tohost_override = Some(TOHOST);
    OwnedMachine::new(cfg, loop_image()).unwrap()
}

fn configure_owned_msi_root(owned: &OwnedMachine, source: u32, sm: u32, eiid: u32) {
    let port = owned_port(owned);
    port_write_word(&port, ROOT_BASE + MMSI_LOW, 0x0002_4000);
    port_write_word(&port, ROOT_BASE + MMSI_HIGH, 1 << 12);
    port_write_word(&port, ROOT_BASE + SMSI_LOW, 0x0002_8000);
    port_write_word(&port, ROOT_BASE + SMSI_HIGH, 3 << 20);
    port_write_word(&port, ROOT_BASE + sourcecfg_off(source), sm);
    port_write_word(&port, ROOT_BASE + target_off(source), eiid);
    port_write_word(&port, ROOT_BASE + SETIENUM, source);
    port_write_word(&port, ROOT_BASE + DOMAINCFG, 1 << 8);
}

#[test]
fn owned_host_inputs_transfer_aplic_msi_before_return() {
    let mut owned = owned_msi_machine();
    // UART source 10: enable UART IER first so the host byte raises the wire now.
    configure_owned_msi_root(&owned, 10, 6, 10);
    let port = owned_port(&owned);
    port_write_byte(&port, SYSTEM_BUS_UART_BASE + 4, 0x08);
    port_write_byte(&port, SYSTEM_BUS_UART_BASE + 1, 0x01);
    owned.receive_uart(b'X').unwrap();
    {
        let csr = &owned.test_domain().harts[0].core.state().csr;
        assert_ne!(
            csr.aia().unwrap().m_file.eip[0] & (1 << 10),
            0,
            "OwnedMachine::receive_uart must transfer the APLIC MSI deposit before returning"
        );
        let bus = owned.test_domain().platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
    // set_external_irq source 5 Edge1 -> APLIC MSI deposited and transferred immediately.
    configure_owned_msi_root(&owned, 5, 4, 5);
    owned.set_external_irq(5, true).unwrap();
    {
        let csr = &owned.test_domain().harts[0].core.state().csr;
        assert_ne!(
            csr.aia().unwrap().m_file.eip[0] & (1 << 5),
            0,
            "OwnedMachine::set_external_irq must transfer the APLIC MSI deposit before returning"
        );
        let bus = owned.test_domain().platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
}

#[test]
fn debugger_sba_and_program_buffer_aplic_writes_transfer_deposits() {
    // SBA write to APLIC setipnum triggers an APLIC MSI that must be transferred
    // before the DMI transaction returns.
    let mut owned = owned_msi_machine();
    configure_owned_msi_root(&owned, 6, 1, 6);
    let setipnum = ROOT_BASE + 0x1CDC;
    owned.dmi_write(0x10, 0x0000_0001).unwrap(); // dmactive
    owned.dmi_write(0x38, 2 << 17).unwrap(); // sbcs: sbaccess=2 (32-bit)
    owned.dmi_write(0x39, setipnum as u32).unwrap();
    owned.dmi_write(0x3A, (setipnum >> 32) as u32).unwrap();
    owned.dmi_write(0x3C, 6).unwrap();
    owned.debug_boundary(false).unwrap();
    {
        let csr = &owned.test_domain().harts[0].core.state().csr;
        assert_ne!(
            csr.aia().unwrap().m_file.eip[0] & (1 << 6),
            0,
            "SBA APLIC write must transfer its APLIC MSI deposit before returning"
        );
        let bus = owned.test_domain().platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }

    // Program-buffer instruction writing APLIC setipnum for source 7.
    let mut owned = owned_msi_machine();
    configure_owned_msi_root(&owned, 7, 1, 7);
    owned.dmi_write(0x10, 0x0000_0001 | (1 << 31)).unwrap(); // dmactive | haltreq
    let _ = owned.step(false).unwrap();
    let setipnum = ROOT_BASE + 0x1CDC;
    // Access Register write x5 = setipnum, x6 = 7.
    let write_gpr = |owned: &mut OwnedMachine, reg: u32, value: u64| {
        owned.dmi_write(0x04, value as u32).unwrap();
        owned.dmi_write(0x05, (value >> 32) as u32).unwrap();
        owned
            .dmi_write(0x17, (3 << 20) | (1 << 17) | (1 << 16) | 0x1000 | reg)
            .unwrap();
    };
    write_gpr(&mut owned, 5, setipnum);
    write_gpr(&mut owned, 6, 7);
    // sw x6, 0(x5); nop, started by Access Register postexec.
    let sw = (6u32 << 20) | (5u32 << 15) | (2 << 12) | 0x23;
    owned.dmi_write(0x20, sw).unwrap();
    owned.dmi_write(0x21, 0x0000_0013).unwrap();
    owned.dmi_write(0x17, (3 << 20) | (1 << 18)).unwrap();
    for _ in 0..4 {
        owned.debug_boundary(false).unwrap();
        if !owned.debug_command_busy().unwrap() {
            break;
        }
    }
    assert!(!owned.debug_command_busy().unwrap());
    {
        let csr = &owned.test_domain().harts[0].core.state().csr;
        assert_ne!(
            csr.aia().unwrap().m_file.eip[0] & (1 << 7),
            0,
            "program-buffer APLIC write must transfer its APLIC MSI deposit after the instruction"
        );
        let bus = owned.test_domain().platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
}

#[test]
fn replay_admission_transfers_aplic_msi_before_events() {
    let tmp = tempfile::tempdir().unwrap();
    let replay_path = tmp.path().join("aplic_uart_replay.jsonl");
    // Record one UART event at tick 0 with the APLIC/UART configured so live
    // host admission creates and transfers an APLIC MSI deposit.
    let rec_cfg = {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_aia(AiaMode::AplicImsic)
            .with_hypervisor(true)
            .with_record_inputs(&replay_path);
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.tohost_override = Some(TOHOST);
        cfg
    };
    let recorded = Machine::new(rec_cfg);
    recorded.install(loop_image()).unwrap();
    recorded.resume().unwrap();
    configure_machine_msi_root(&recorded, 10, 6, 10);
    {
        let port = data_port(&recorded);
        let req =
            PhysicalRequest::data_write(SYSTEM_BUS_UART_BASE + 4, PhysicalWidth::Byte, &[0x08])
                .unwrap();
        port.lock().unwrap().access(req).unwrap();
        let req =
            PhysicalRequest::data_write(SYSTEM_BUS_UART_BASE + 1, PhysicalWidth::Byte, &[0x01])
                .unwrap();
        port.lock().unwrap().access(req).unwrap();
    }
    recorded.receive_uart(b'R').unwrap();
    drop(recorded);

    let rep_cfg = {
        let mut cfg = MachineConfig::new(PlatformKind::Native)
            .with_aia(AiaMode::AplicImsic)
            .with_hypervisor(true)
            .with_replay_inputs(&replay_path);
        cfg.ram_size_override = Some(RAM_SIZE);
        cfg.tohost_override = Some(TOHOST);
        cfg
    };
    let replayed = Machine::new(rep_cfg);
    replayed.install(loop_image()).unwrap();
    replayed.resume().unwrap();
    configure_machine_msi_root(&replayed, 10, 6, 10);
    {
        let port = data_port(&replayed);
        let req =
            PhysicalRequest::data_write(SYSTEM_BUS_UART_BASE + 4, PhysicalWidth::Byte, &[0x08])
                .unwrap();
        port.lock().unwrap().access(req).unwrap();
        let req =
            PhysicalRequest::data_write(SYSTEM_BUS_UART_BASE + 1, PhysicalWidth::Byte, &[0x01])
                .unwrap();
        port.lock().unwrap().access(req).unwrap();
    }
    {
        let mut domain = replayed.inner.installed.lock().unwrap();
        let installed = domain.as_mut().unwrap();
        installed.admit_due_replay_inputs(0).unwrap();
        let csr = &installed.harts[0].core.state().csr;
        assert_ne!(
            csr.aia().unwrap().m_file.eip[0] & (1 << 10),
            0,
            "replay admission must transfer APLIC MSI deposits before the next step"
        );
        let bus = installed.platform.native_bus().unwrap();
        assert!(bus.lock().unwrap().imsic_deposits_empty());
    }
}

fn configure_machine_msi_root(machine: &Machine, source: u32, sm: u32, eiid: u32) {
    write_word(machine, ROOT_BASE + MMSI_LOW, 0x0002_4000).unwrap();
    write_word(machine, ROOT_BASE + MMSI_HIGH, 1 << 12).unwrap();
    write_word(machine, ROOT_BASE + SMSI_LOW, 0x0002_8000).unwrap();
    write_word(machine, ROOT_BASE + SMSI_HIGH, 3 << 20).unwrap();
    write_word(machine, ROOT_BASE + sourcecfg_off(source), sm).unwrap();
    write_word(machine, ROOT_BASE + target_off(source), eiid).unwrap();
    write_word(machine, ROOT_BASE + SETIENUM, source).unwrap();
    write_word(machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
}

#[test]
fn direct_mode_checkpoint_restores_enabled_idc_and_pending_source() {
    let machine = aplic_machine(AiaMode::Aplic, 0, true, 1, None);
    write_word(&machine, ROOT_BASE + sourcecfg_off(5), 6).unwrap();
    write_word(&machine, ROOT_BASE + target_off(5), 3).unwrap();
    write_word(&machine, ROOT_BASE + SETIENUM, 5).unwrap();
    write_word(&machine, ROOT_BASE + DOMAINCFG, 1 << 8).unwrap();
    write_word(&machine, ROOT_BASE + IDC_BASE, 1).unwrap();
    write_word(&machine, ROOT_BASE + IDC_BASE + 8, 9).unwrap();
    machine.set_external_irq(5, true).unwrap();
    machine.request_quiesce().unwrap();
    let _ = machine.try_drain().unwrap();
    let mut bytes = Vec::new();
    machine.checkpoint(&mut bytes).unwrap();

    let restored = Machine::restore(std::io::Cursor::new(&bytes), RestoreHosts::default()).unwrap();
    assert_eq!(
        restored.architectural_digest().unwrap(),
        machine.architectural_digest().unwrap()
    );
    assert_eq!(read_word(&restored, ROOT_BASE + IDC_BASE).unwrap(), 1);
    assert_eq!(read_word(&restored, ROOT_BASE + IDC_BASE + 8).unwrap(), 9);
    assert_eq!(
        read_word(&restored, ROOT_BASE + IDC_BASE + 0x18).unwrap(),
        (5 << 16) | 3
    );
}
