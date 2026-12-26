use super::*;
use std::cell::RefCell;

struct VecDma {
    base: u64,
    mem: RefCell<Vec<u8>>,
}

impl VecDma {
    fn new(base: u64, size: usize) -> Self {
        Self {
            base,
            mem: RefCell::new(vec![0u8; size]),
        }
    }

    fn write_u16(&self, addr: u64, val: u16) {
        self.write_guest(addr, &val.to_le_bytes()).unwrap();
    }

    fn write_u32(&self, addr: u64, val: u32) {
        self.write_guest(addr, &val.to_le_bytes()).unwrap();
    }

    fn write_u64(&self, addr: u64, val: u64) {
        self.write_guest(addr, &val.to_le_bytes()).unwrap();
    }

    fn read_u16(&self, addr: u64) -> u16 {
        let b = self.read_guest(addr, 2).unwrap();
        u16::from_le_bytes([b[0], b[1]])
    }

    fn read_u32(&self, addr: u64) -> u32 {
        let b = self.read_guest(addr, 4).unwrap();
        u32::from_le_bytes(b.try_into().unwrap())
    }

    fn write_desc(&self, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let off = table + u64::from(idx) * 16;
        self.write_u64(off, addr);
        self.write_u32(off + 8, len);
        self.write_u16(off + 12, flags);
        self.write_u16(off + 14, next);
    }
}

impl VirtioDma for VecDma {
    fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        let mem = self.mem.borrow();
        let off = usize::try_from(
            paddr
                .checked_sub(self.base)
                .ok_or(MemoryError::InvalidAddress(paddr))?,
        )
        .map_err(|_| MemoryError::InvalidAddress(paddr))?;
        let end = off
            .checked_add(len)
            .ok_or(MemoryError::InvalidAddress(paddr))?;
        if end > mem.len() {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        Ok(mem[off..end].to_vec())
    }

    fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        let mut mem = self.mem.borrow_mut();
        let off = usize::try_from(
            paddr
                .checked_sub(self.base)
                .ok_or(MemoryError::InvalidAddress(paddr))?,
        )
        .map_err(|_| MemoryError::InvalidAddress(paddr))?;
        let end = off
            .checked_add(bytes.len())
            .ok_or(MemoryError::InvalidAddress(paddr))?;
        if end > mem.len() {
            return Err(MemoryError::InvalidAddress(paddr));
        }
        mem[off..end].copy_from_slice(bytes);
        Ok(())
    }
}

const RAM_BASE: u64 = 0x8000_0000;
const DESC_BASE: u64 = RAM_BASE + 0x1000;
const AVAIL_BASE: u64 = RAM_BASE + 0x2000;
const USED_BASE: u64 = RAM_BASE + 0x3000;

fn init_device_with_features(dev: &mut VirtioMmioBlk, dma: &dyn VirtioDma, features: u64) {
    dev.write_control_u32(reg_offset::STATUS, 0, dma).unwrap();
    dev.write_control_u32(reg_offset::STATUS, status_bits::ACKNOWLEDGE, dma)
        .unwrap();
    dev.write_control_u32(
        reg_offset::STATUS,
        status_bits::ACKNOWLEDGE | status_bits::DRIVER,
        dma,
    )
    .unwrap();
    dev.write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 0, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::DRIVER_FEATURES, features as u32, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 1, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::DRIVER_FEATURES, (features >> 32) as u32, dma)
        .unwrap();
    dev.write_control_u32(
        reg_offset::STATUS,
        status_bits::ACKNOWLEDGE | status_bits::DRIVER | status_bits::FEATURES_OK,
        dma,
    )
    .unwrap();
    assert_ne!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::FEATURES_OK,
        0
    );
    dev.write_control_u32(reg_offset::QUEUE_SEL, 0, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_NUM, 16, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_DESC_LOW, DESC_BASE as u32, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_DESC_HIGH, (DESC_BASE >> 32) as u32, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_DRIVER_LOW, AVAIL_BASE as u32, dma)
        .unwrap();
    dev.write_control_u32(
        reg_offset::QUEUE_DRIVER_HIGH,
        (AVAIL_BASE >> 32) as u32,
        dma,
    )
    .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_DEVICE_LOW, USED_BASE as u32, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_DEVICE_HIGH, (USED_BASE >> 32) as u32, dma)
        .unwrap();
    dev.write_control_u32(reg_offset::QUEUE_READY, 1, dma)
        .unwrap();
    dev.write_control_u32(
        reg_offset::STATUS,
        status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK,
        dma,
    )
    .unwrap();
}

fn init_device(dev: &mut VirtioMmioBlk, dma: &dyn VirtioDma) {
    init_device_with_features(dev, dma, feature_bits::VIRTIO_F_VERSION_1);
}

#[test]
fn validates_disk_sizes_and_modern_version_1_feature_gating() {
    assert!(VirtioMmioBlk::from_memory(vec![], false).is_err());
    assert!(VirtioMmioBlk::from_memory(vec![0u8; 511], false).is_err());
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(vec![0u8; 4096], true).unwrap();
    assert_eq!(
        dev.read_control_u32(reg_offset::MAGIC_VALUE),
        VIRTIO_MMIO_MAGIC
    );
    assert_eq!(dev.read_control_u32(reg_offset::VERSION), 2);
    assert_eq!(dev.read_control_u32(reg_offset::DEVICE_ID), 2);
    assert_eq!(dev.capacity_sectors(), 8);
    let cap_bytes = dev.read_config(reg_offset::CONFIG_BASE, 8);
    assert_eq!(u64::from_le_bytes(cap_bytes.try_into().unwrap()), 8);
    let blk_size = dev.read_config(reg_offset::CONFIG_BASE + 20, 4);
    assert_eq!(u32::from_le_bytes(blk_size.try_into().unwrap()), 512);
    // RO feature bit advertised when read_only == true
    dev.write_control_u32(reg_offset::DEVICE_FEATURES_SEL, 0, &dma)
        .unwrap();
    assert_ne!(
        dev.read_control_u32(reg_offset::DEVICE_FEATURES) & (feature_bits::VIRTIO_BLK_F_RO as u32),
        0
    );
    // Reject FEATURES_OK if VIRTIO_F_VERSION_1 was not negotiated, and refuse
    // QueueNotify even if DRIVER_OK was written alongside FEATURES_OK.
    let mut rw_disk = vec![0u8; SECTOR_SIZE];
    rw_disk[..4].copy_from_slice(b"SAFE");
    let mut rw_dev = VirtioMmioBlk::from_memory(rw_disk, false).unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_SEL, 0, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_NUM, 16, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_DESC_LOW, DESC_BASE as u32, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_DESC_HIGH, (DESC_BASE >> 32) as u32, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_DRIVER_LOW, AVAIL_BASE as u32, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(
            reg_offset::QUEUE_DRIVER_HIGH,
            (AVAIL_BASE >> 32) as u32,
            &dma,
        )
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_DEVICE_LOW, USED_BASE as u32, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(
            reg_offset::QUEUE_DEVICE_HIGH,
            (USED_BASE >> 32) as u32,
            &dma,
        )
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::QUEUE_READY, 1, &dma)
        .unwrap();

    let hdr_addr = RAM_BASE + 0x4000;
    let payload = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_guest(payload, b"EVIL").unwrap();
    dma.write_guest(st_addr, &[0xEE]).unwrap();
    dma.write_u32(hdr_addr, req_type::OUT);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
    dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);

    rw_dev
        .write_control_u32(
            reg_offset::STATUS,
            status_bits::ACKNOWLEDGE
                | status_bits::DRIVER
                | status_bits::FEATURES_OK
                | status_bits::DRIVER_OK,
            &dma,
        )
        .unwrap();
    assert_eq!(
        rw_dev.read_control_u32(reg_offset::STATUS) & status_bits::FEATURES_OK,
        0
    );
    rw_dev
        .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_u16(USED_BASE + 2), 0);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], 0xEE);
    assert!(!rw_dev.interrupt_pending());

    // Reset, negotiate VERSION_1 properly, verify disk stayed "SAFE" and features freeze.
    init_device(&mut rw_dev, &dma);
    // Attempt to mutate DRIVER_FEATURES after FEATURES_OK -> must be ignored.
    rw_dev
        .write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 0, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(
            reg_offset::DRIVER_FEATURES,
            feature_bits::VIRTIO_BLK_F_FLUSH as u32,
            &dma,
        )
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::DRIVER_FEATURES_SEL, 1, &dma)
        .unwrap();
    rw_dev
        .write_control_u32(reg_offset::DRIVER_FEATURES, 0, &dma)
        .unwrap();
    assert_eq!(rw_dev.driver_features, feature_bits::VIRTIO_F_VERSION_1);

    // Read sector 0 to confirm rejected handshake never modified the disk.
    dma.write_u32(hdr_addr, req_type::IN);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(
        DESC_BASE,
        1,
        payload,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    rw_dev
        .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(&dma.read_guest(payload, 4).unwrap(), b"SAFE");
}

#[test]
fn scatter_gather_read_write_flush_get_id_and_error_handling() {
    let mut disk = vec![0u8; 4 * SECTOR_SIZE];
    disk[SECTOR_SIZE..SECTOR_SIZE + 8].copy_from_slice(b"SECTOR_1");
    disk[2 * SECTOR_SIZE..2 * SECTOR_SIZE + 8].copy_from_slice(b"SECTOR_2");
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(disk, false).unwrap();
    init_device(&mut dev, &dma);

    // 1. Scatter-gather IN read of sectors 1 and 2 into two separate 512-byte buffers
    let hdr_addr = RAM_BASE + 0x4000;
    let buf1 = RAM_BASE + 0x5000;
    let buf2 = RAM_BASE + 0x6000;
    let st_addr = RAM_BASE + 0x7000;
    dma.write_u32(hdr_addr, req_type::IN);
    dma.write_u32(hdr_addr + 4, 0);
    dma.write_u64(hdr_addr + 8, 1); // start sector 1
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(
        DESC_BASE,
        1,
        buf1,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    dma.write_desc(
        DESC_BASE,
        2,
        buf2,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        3,
    );
    dma.write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert!(dev.interrupt_pending());
    assert_eq!(dma.read_u16(USED_BASE + 2), 1);
    assert_eq!(dma.read_u32(USED_BASE + 8), 1025);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(&dma.read_guest(buf1, 8).unwrap(), b"SECTOR_1");
    assert_eq!(&dma.read_guest(buf2, 8).unwrap(), b"SECTOR_2");
    dev.write_control_u32(
        reg_offset::INTERRUPT_ACK,
        irq_bits::USED_BUFFER_NOTIFICATION,
        &dma,
    )
    .unwrap();
    assert!(!dev.interrupt_pending());

    // 2. OUT write to sector 3, then FLUSH, then read back
    let write_buf = RAM_BASE + 0x8000;
    dma.write_guest(write_buf, b"WRITTEN!").unwrap();
    dma.write_u32(hdr_addr, req_type::OUT);
    dma.write_u64(hdr_addr + 8, 3);
    dma.write_desc(DESC_BASE, 4, hdr_addr, 16, desc_flags::NEXT, 5);
    dma.write_desc(DESC_BASE, 5, write_buf, 512, desc_flags::NEXT, 6);
    dma.write_desc(DESC_BASE, 6, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 2, 4);
    dma.write_u16(AVAIL_BASE + 2, 2);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(dma.read_u32(USED_BASE + 4 + 8 + 4), 1);

    // 3. GET_ID
    let id_buf = RAM_BASE + 0x9000;
    dma.write_u32(hdr_addr, req_type::GET_ID);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 7, hdr_addr, 16, desc_flags::NEXT, 8);
    dma.write_desc(
        DESC_BASE,
        8,
        id_buf,
        20,
        desc_flags::WRITE | desc_flags::NEXT,
        9,
    );
    dma.write_desc(DESC_BASE, 9, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 4, 7);
    dma.write_u16(AVAIL_BASE + 2, 3);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(&dma.read_guest(id_buf, 20).unwrap(), DEVICE_SERIAL_ID);

    // 4. Unsupported request type -> UNSUPP
    dma.write_u32(hdr_addr, 99);
    dma.write_desc(DESC_BASE, 10, hdr_addr, 16, desc_flags::NEXT, 11);
    dma.write_desc(DESC_BASE, 11, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 6, 10);
    dma.write_u16(AVAIL_BASE + 2, 4);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::UNSUPP);

    // 5. Out-of-bounds sector -> IOERR, data buffer untouched, used.len == 0
    dma.write_guest(buf1, &[0xA5; 512]).unwrap();
    dma.write_guest(st_addr, &[0xFF]).unwrap();
    dma.write_u32(hdr_addr, req_type::IN);
    dma.write_u64(hdr_addr + 8, 99);
    dma.write_desc(DESC_BASE, 12, hdr_addr, 16, desc_flags::NEXT, 13);
    dma.write_desc(
        DESC_BASE,
        13,
        buf1,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        14,
    );
    dma.write_desc(DESC_BASE, 14, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 8, 12);
    dma.write_u16(AVAIL_BASE + 2, 5);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_u16(USED_BASE + 2), 5);
    assert_eq!(dma.read_u32(USED_BASE + 4 + 4 * 8), 12);
    assert_eq!(dma.read_u32(USED_BASE + 4 + 4 * 8 + 4), 0);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
    assert!(dma
        .read_guest(buf1, 512)
        .unwrap()
        .iter()
        .all(|&b| b == 0xA5));

    // 6. Circular descriptor chain terminates cleanly with IOERR and advances used.idx
    dma.write_guest(st_addr, &[0xFF]).unwrap();
    dma.write_desc(
        DESC_BASE,
        15,
        st_addr,
        1,
        desc_flags::WRITE | desc_flags::NEXT,
        15,
    );
    dma.write_u16(AVAIL_BASE + 4 + 10, 15);
    dma.write_u16(AVAIL_BASE + 2, 6);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_u16(USED_BASE + 2), 6);
    assert_eq!(dma.read_u32(USED_BASE + 4 + 5 * 8), 15);
    // The loop pushed 16 writable 1-byte entries before halting; only the trailing
    // status byte was written, so the contiguous initialized prefix length is 0.
    assert_eq!(dma.read_u32(USED_BASE + 4 + 5 * 8 + 4), 0);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
}

#[test]
fn read_only_device_rejects_out_writes_and_preserves_contents() {
    let mut disk = vec![0u8; SECTOR_SIZE];
    disk[..5].copy_from_slice(b"CONST");
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(disk, true).unwrap();
    init_device(&mut dev, &dma);

    let hdr_addr = RAM_BASE + 0x4000;
    let payload = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_guest(payload, b"DIRTY").unwrap();
    dma.write_u32(hdr_addr, req_type::OUT);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
    dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);

    // Verify sector 0 is still "CONST"
    dma.write_u32(hdr_addr, req_type::IN);
    dma.write_desc(DESC_BASE, 3, hdr_addr, 16, desc_flags::NEXT, 4);
    dma.write_desc(
        DESC_BASE,
        4,
        payload,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        5,
    );
    dma.write_desc(DESC_BASE, 5, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 2, 3);
    dma.write_u16(AVAIL_BASE + 2, 2);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(&dma.read_guest(payload, 5).unwrap(), b"CONST");
}

#[derive(Debug)]
struct RecordingBackendState {
    data: Vec<u8>,
    write_calls: usize,
    flush_calls: usize,
    fail_flush: bool,
}

#[derive(Debug, Clone)]
struct RecordingBackend {
    state: std::sync::Arc<std::sync::Mutex<RecordingBackendState>>,
}

impl RecordingBackend {
    fn new(size: usize) -> Self {
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(RecordingBackendState {
                data: vec![0u8; size],
                write_calls: 0,
                flush_calls: 0,
                fail_flush: false,
            })),
        }
    }
}

impl MockBlockBackend for RecordingBackend {
    fn len(&self) -> u64 {
        self.state.lock().unwrap().data.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), std::io::Error> {
        let st = self.state.lock().unwrap();
        let start = offset as usize;
        buf.copy_from_slice(&st.data[start..start + buf.len()]);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), std::io::Error> {
        let mut st = self.state.lock().unwrap();
        st.write_calls += 1;
        let start = offset as usize;
        st.data[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), std::io::Error> {
        let mut st = self.state.lock().unwrap();
        st.flush_calls += 1;
        if st.fail_flush {
            return Err(std::io::Error::other("injected sync_data error"));
        }
        Ok(())
    }
}

struct RecordingDma {
    inner: VecDma,
    max_read_len: RefCell<usize>,
    max_write_len: RefCell<usize>,
}

impl RecordingDma {
    fn new(base: u64, size: usize) -> Self {
        Self {
            inner: VecDma::new(base, size),
            max_read_len: RefCell::new(0),
            max_write_len: RefCell::new(0),
        }
    }

    fn reset_stats(&self) {
        *self.max_read_len.borrow_mut() = 0;
        *self.max_write_len.borrow_mut() = 0;
    }
}

impl VirtioDma for RecordingDma {
    fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
        let mut max = self.max_read_len.borrow_mut();
        if len > *max {
            *max = len;
        }
        self.inner.read_guest(paddr, len)
    }

    fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        let mut max = self.max_write_len.borrow_mut();
        if bytes.len() > *max {
            *max = bytes.len();
        }
        self.inner.write_guest(paddr, bytes)
    }
}

#[test]
fn out_syncs_when_flush_not_negotiated_and_reports_sync_failure() {
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let hdr_addr = RAM_BASE + 0x4000;
    let payload = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;

    // Mode 1: Driver declines VIRTIO_BLK_F_FLUSH -> OUT must sync before OK,
    // and sync failure must complete with IOERR.
    let backend = RecordingBackend::new(2 * SECTOR_SIZE);
    let state = backend.state.clone();
    let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
    init_device_with_features(&mut dev, &dma, feature_bits::VIRTIO_F_VERSION_1);

    dma.write_guest(payload, b"SYNCED").unwrap();
    dma.write_u32(hdr_addr, req_type::OUT);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
    dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(state.lock().unwrap().flush_calls, 1);

    state.lock().unwrap().fail_flush = true;
    dma.write_u16(AVAIL_BASE + 4 + 2, 0);
    dma.write_u16(AVAIL_BASE + 2, 2);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
    assert_eq!(state.lock().unwrap().flush_calls, 2);

    // Mode 2: Driver negotiates VIRTIO_BLK_F_FLUSH -> OUT does not sync,
    // explicit FLUSH does.
    let backend2 = RecordingBackend::new(2 * SECTOR_SIZE);
    let state2 = backend2.state.clone();
    let mut dev2 = VirtioMmioBlk::from_mock(Box::new(backend2), false).unwrap();
    init_device_with_features(
        &mut dev2,
        &dma,
        feature_bits::VIRTIO_F_VERSION_1 | feature_bits::VIRTIO_BLK_F_FLUSH,
    );
    dma.write_u16(AVAIL_BASE + 2, 0);
    dma.write_u16(USED_BASE + 2, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev2.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(state2.lock().unwrap().write_calls, 1);
    assert_eq!(state2.lock().unwrap().flush_calls, 0);

    dma.write_u32(hdr_addr, req_type::FLUSH);
    dma.write_desc(DESC_BASE, 3, hdr_addr, 16, desc_flags::NEXT, 4);
    dma.write_desc(DESC_BASE, 4, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4 + 2, 3);
    dma.write_u16(AVAIL_BASE + 2, 2);
    dev2.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(state2.lock().unwrap().flush_calls, 1);
}

#[test]
fn oversized_or_invalid_requests_avoid_payload_allocation_and_disk_mutation() {
    let dma = RecordingDma::new(RAM_BASE, 0x40000);
    let backend = RecordingBackend::new(4 * SECTOR_SIZE);
    let state = backend.state.clone();
    let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
    init_device(&mut dev, &dma);

    let hdr_addr = RAM_BASE + 0x4000;
    let data_addr = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;

    // 1. Oversized OUT: 14 repeated references to a 1 MiB descriptor (> disk size).
    dma.inner.write_u32(hdr_addr, req_type::OUT);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    for idx in 1..15u16 {
        dma.inner.write_desc(
            DESC_BASE,
            idx,
            data_addr,
            1024 * 1024,
            desc_flags::NEXT,
            idx + 1,
        );
    }
    dma.inner
        .write_desc(DESC_BASE, 15, st_addr, 1, desc_flags::WRITE, 0);
    dma.inner.write_u16(AVAIL_BASE + 4, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 1);
    dma.reset_stats();
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(
        dma.inner.read_guest(st_addr, 1).unwrap()[0],
        req_status::IOERR
    );
    assert_eq!(state.lock().unwrap().write_calls, 0);
    assert!(
        *dma.max_read_len.borrow() <= 16,
        "oversized OUT must not read payload before validation"
    );

    // 2. Oversized IN: 1 MiB writable descriptor on a 2 KiB disk.
    dma.inner.write_u32(hdr_addr, req_type::IN);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.inner.write_desc(
        DESC_BASE,
        1,
        data_addr,
        1024 * 1024,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    dma.inner
        .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.inner.write_u16(AVAIL_BASE + 4 + 2, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 2);
    dma.reset_stats();
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(
        dma.inner.read_guest(st_addr, 1).unwrap()[0],
        req_status::IOERR
    );
    assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 8 + 4), 0);
    assert!(
        *dma.max_write_len.borrow() <= 8,
        "oversized IN must not allocate or write payload"
    );

    // 3. Valid-sized 2-sector OUT where second scatter segment is unmapped:
    //    must reject before mutating disk!
    dma.inner.write_u32(hdr_addr, req_type::OUT);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.inner
        .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
    dma.inner.write_desc(
        DESC_BASE,
        2,
        RAM_BASE + 0x9000_0000,
        512,
        desc_flags::NEXT,
        3,
    );
    dma.inner
        .write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
    dma.inner.write_u16(AVAIL_BASE + 4 + 4, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 3);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(
        dma.inner.read_guest(st_addr, 1).unwrap()[0],
        req_status::IOERR
    );
    assert_eq!(
        state.lock().unwrap().write_calls,
        0,
        "OUT with invalid second segment must not partially mutate disk"
    );

    // 4. Valid-sized OUT whose trailing status byte lies outside guest RAM:
    //    must reject BEFORE writing or syncing backing storage!
    dma.inner.write_u32(hdr_addr, req_type::OUT);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.inner
        .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
    dma.inner.write_desc(
        DESC_BASE,
        2,
        RAM_BASE + 0x9000_0000, // unmapped status destination
        1,
        desc_flags::WRITE,
        0,
    );
    dma.inner.write_u16(AVAIL_BASE + 4 + 6, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 4);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.inner.read_u16(USED_BASE + 2), 4);
    assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 3 * 8 + 4), 0);
    assert_eq!(
        state.lock().unwrap().write_calls,
        0,
        "OUT with unmapped status destination must not mutate disk"
    );
    assert_eq!(
        state.lock().unwrap().flush_calls,
        0,
        "OUT with unmapped status destination must not sync disk"
    );

    // 4b. Valid-sized OUT whose status address is READABLE but rejects WRITES:
    //     must reject BEFORE mutating or syncing backing storage!
    struct ReadOnlyStatusDma<'a> {
        inner: &'a VecDma,
        ro_addr: u64,
    }
    impl VirtioDma for ReadOnlyStatusDma<'_> {
        fn read_guest(&self, paddr: u64, len: usize) -> Result<Vec<u8>, MemoryError> {
            self.inner.read_guest(paddr, len)
        }
        fn write_guest(&self, paddr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            if paddr == self.ro_addr {
                return Err(MemoryError::InvalidAddress(paddr));
            }
            self.inner.write_guest(paddr, bytes)
        }
    }
    let ro_dma = ReadOnlyStatusDma {
        inner: &dma.inner,
        ro_addr: st_addr,
    };
    dma.inner.write_guest(st_addr, &[0xCC]).unwrap();
    dma.inner.write_u32(hdr_addr, req_type::OUT);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.inner
        .write_desc(DESC_BASE, 1, data_addr, 512, desc_flags::NEXT, 2);
    dma.inner
        .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.inner.write_u16(AVAIL_BASE + 4 + 8, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 5);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &ro_dma)
        .unwrap();
    assert_eq!(dma.inner.read_u16(USED_BASE + 2), 5);
    assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 4 * 8 + 4), 0);
    assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], 0xCC);
    assert_eq!(
        state.lock().unwrap().write_calls,
        0,
        "OUT with readable-but-unwritable status destination must not mutate disk"
    );
    assert_eq!(
        state.lock().unwrap().flush_calls,
        0,
        "OUT with readable-but-unwritable status destination must not sync disk"
    );

    // 5. Valid 128 KiB OUT and IN stream in chunks <= DMA_CHUNK_BYTES (64 KiB).
    let big_backend = RecordingBackend::new(128 * 1024);
    let mut big_dev = VirtioMmioBlk::from_mock(Box::new(big_backend), false).unwrap();
    init_device(&mut big_dev, &dma);
    dma.inner.write_u16(AVAIL_BASE + 2, 0);
    dma.inner.write_u16(USED_BASE + 2, 0);
    let big_buf = RAM_BASE + 0x10000;
    dma.inner.write_guest(big_buf, b"CHUNK_START").unwrap();
    dma.inner
        .write_guest(big_buf + 128 * 1024 - 9, b"CHUNK_END")
        .unwrap();
    dma.inner.write_u32(hdr_addr, req_type::OUT);
    dma.inner.write_u64(hdr_addr + 8, 0);
    dma.inner
        .write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.inner
        .write_desc(DESC_BASE, 1, big_buf, 128 * 1024, desc_flags::NEXT, 2);
    dma.inner
        .write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.inner.write_u16(AVAIL_BASE + 4, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 1);
    dma.reset_stats();
    big_dev
        .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert!(*dma.max_read_len.borrow() <= DMA_CHUNK_BYTES);

    // Poison the entire 128 KiB destination buffer before IN so neither head nor tail
    // marker can pass from stale RAM.
    dma.inner
        .write_guest(big_buf, &vec![0x55u8; 128 * 1024])
        .unwrap();
    dma.inner.write_u32(hdr_addr, req_type::IN);
    dma.inner.write_desc(
        DESC_BASE,
        1,
        big_buf,
        128 * 1024,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    dma.inner.write_u16(AVAIL_BASE + 4 + 2, 0);
    dma.inner.write_u16(AVAIL_BASE + 2, 2);
    dma.reset_stats();
    big_dev
        .write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.inner.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(dma.inner.read_u32(USED_BASE + 4 + 8 + 4), (128 * 1024) + 1);
    assert!(*dma.max_write_len.borrow() <= DMA_CHUNK_BYTES);
    assert_eq!(&dma.inner.read_guest(big_buf, 11).unwrap(), b"CHUNK_START");
    assert_eq!(
        &dma.inner.read_guest(big_buf + 128 * 1024 - 9, 9).unwrap(),
        b"CHUNK_END"
    );
}

#[test]
fn failed_in_second_scatter_segment_reports_contiguous_prefix_len() {
    let mut disk = vec![0u8; 2 * SECTOR_SIZE];
    disk[..8].copy_from_slice(b"FIRSTSEG");
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(disk, false).unwrap();
    init_device(&mut dev, &dma);

    let hdr_addr = RAM_BASE + 0x4000;
    let seg1 = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_guest(st_addr, &[0xFF]).unwrap();
    dma.write_u32(hdr_addr, req_type::IN);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(
        DESC_BASE,
        1,
        seg1,
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    dma.write_desc(
        DESC_BASE,
        2,
        RAM_BASE + 0x9000_0000, // unmapped second scatter segment
        512,
        desc_flags::WRITE | desc_flags::NEXT,
        3,
    );
    dma.write_desc(DESC_BASE, 3, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_u16(USED_BASE + 2), 1);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::IOERR);
    assert_eq!(&dma.read_guest(seg1, 8).unwrap(), b"FIRSTSEG");
    assert_eq!(
        dma.read_u32(USED_BASE + 8),
        512,
        "used.len must report only the contiguous initialized prefix (excluding unmapped gap and trailing status)"
    );
}

#[test]
fn queue_error_sets_device_needs_reset_and_config_change_irq_ignoring_no_interrupt() {
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
    init_device(&mut dev, &dma);

    // Suppress used-buffer notifications via VIRTQ_AVAIL_F_NO_INTERRUPT (bit 0).
    dma.write_u16(AVAIL_BASE, 1);
    // Point used ring at an unmapped address so completing the request fails at ring write.
    dev.write_control_u32(reg_offset::QUEUE_SEL, 0, &dma)
        .unwrap();
    dev.write_control_u32(
        reg_offset::QUEUE_DEVICE_LOW,
        (RAM_BASE + 0x9000_0000) as u32,
        &dma,
    )
    .unwrap();
    dev.write_control_u32(
        reg_offset::QUEUE_DEVICE_HIGH,
        ((RAM_BASE + 0x9000_0000) >> 32) as u32,
        &dma,
    )
    .unwrap();

    let hdr_addr = RAM_BASE + 0x4000;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_u32(hdr_addr, req_type::FLUSH);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();

    assert_ne!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );
    assert_eq!(
        dev.read_control_u32(reg_offset::INTERRUPT_STATUS),
        irq_bits::CONFIG_CHANGE_NOTIFICATION
    );
    assert!(dev.interrupt_pending());

    // Non-zero STATUS write must not clear DEVICE_NEEDS_RESET.
    dev.write_control_u32(
        reg_offset::STATUS,
        status_bits::ACKNOWLEDGE
            | status_bits::DRIVER
            | status_bits::FEATURES_OK
            | status_bits::DRIVER_OK,
        &dma,
    )
    .unwrap();
    assert_ne!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );

    // Ack config-change IRQ clears interrupt line while DEVICE_NEEDS_RESET stays set.
    dev.write_control_u32(
        reg_offset::INTERRUPT_ACK,
        irq_bits::CONFIG_CHANGE_NOTIFICATION,
        &dma,
    )
    .unwrap();
    assert!(!dev.interrupt_pending());
    assert_ne!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );

    // STATUS = 0 resets the device and clears DEVICE_NEEDS_RESET.
    dev.write_control_u32(reg_offset::STATUS, 0, &dma).unwrap();
    assert_eq!(dev.read_control_u32(reg_offset::STATUS), 0);
}

#[test]
fn avail_idx_overrun_errors_without_side_effects_and_valid_u16_wrap_succeeds() {
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let backend = RecordingBackend::new(SECTOR_SIZE);
    let state = backend.state.clone();
    let mut dev = VirtioMmioBlk::from_mock(Box::new(backend), false).unwrap();
    init_device(&mut dev, &dma);

    let hdr_addr = RAM_BASE + 0x4000;
    let payload = RAM_BASE + 0x5000;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_guest(payload, b"OVER").unwrap();
    dma.write_u32(hdr_addr, req_type::OUT);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, payload, 512, desc_flags::NEXT, 2);
    dma.write_desc(DESC_BASE, 2, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    // Queue depth is 16; advancing avail.idx by 17 must enter DEVICE_NEEDS_RESET
    // without consuming slot 0 or mutating the disk.
    dma.write_u16(AVAIL_BASE + 2, 17);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_ne!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );
    assert_eq!(
        dev.read_control_u32(reg_offset::INTERRUPT_STATUS),
        irq_bits::CONFIG_CHANGE_NOTIFICATION
    );
    assert_eq!(dma.read_u16(USED_BASE + 2), 0);
    assert_eq!(state.lock().unwrap().write_calls, 0);

    // Reset and test a legitimate u16 wrap across 0xFFFF -> 0x0004.
    init_device(&mut dev, &dma);
    dma.write_u16(AVAIL_BASE, 1); // suppress IRQ during bulk wrap loop
    dma.write_u32(hdr_addr, req_type::FLUSH);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(DESC_BASE, 1, st_addr, 1, desc_flags::WRITE, 0);
    for slot in 0..16u64 {
        dma.write_u16(AVAIL_BASE + 4 + slot * 2, 0);
    }
    let mut avail: u16 = 0;
    for _ in 0..4096 {
        avail = avail.wrapping_add(16);
        dma.write_u16(AVAIL_BASE + 2, avail);
        dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
            .unwrap();
    }
    // Now avail wrapped cleanly back to 0 after 65536 completions; submit 4 more.
    assert_eq!(avail, 0);
    assert_eq!(dma.read_u16(USED_BASE + 2), 0);
    assert_eq!(
        dev.read_control_u32(reg_offset::STATUS) & status_bits::DEVICE_NEEDS_RESET,
        0
    );
    dma.write_u16(AVAIL_BASE + 2, 4);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_u16(USED_BASE + 2), 4);
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
}

#[test]
fn get_id_skips_empty_scatter_segments() {
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
    init_device(&mut dev, &dma);

    let hdr_addr = RAM_BASE + 0x4000;
    let part_a = RAM_BASE + 0x5000;
    let part_b = RAM_BASE + 0x5100;
    let st_addr = RAM_BASE + 0x6000;
    dma.write_u32(hdr_addr, req_type::GET_ID);
    dma.write_u64(hdr_addr + 8, 0);
    dma.write_desc(DESC_BASE, 0, hdr_addr, 16, desc_flags::NEXT, 1);
    dma.write_desc(
        DESC_BASE,
        1,
        part_a,
        8,
        desc_flags::WRITE | desc_flags::NEXT,
        2,
    );
    // Empty segment in the middle must be skipped, not terminate copy.
    dma.write_desc(DESC_BASE, 2, 0, 0, desc_flags::WRITE | desc_flags::NEXT, 3);
    dma.write_desc(
        DESC_BASE,
        3,
        part_b,
        12,
        desc_flags::WRITE | desc_flags::NEXT,
        4,
    );
    dma.write_desc(DESC_BASE, 4, st_addr, 1, desc_flags::WRITE, 0);
    dma.write_u16(AVAIL_BASE + 4, 0);
    dma.write_u16(AVAIL_BASE + 2, 1);
    dev.write_control_u32(reg_offset::QUEUE_NOTIFY, 0, &dma)
        .unwrap();
    assert_eq!(dma.read_guest(st_addr, 1).unwrap()[0], req_status::OK);
    assert_eq!(dma.read_u32(USED_BASE + 8), 21);
    let mut got = dma.read_guest(part_a, 8).unwrap();
    got.extend_from_slice(&dma.read_guest(part_b, 12).unwrap());
    assert_eq!(got.as_slice(), DEVICE_SERIAL_ID);
}

#[test]
fn shm_registers_return_absent_sentinel_for_all_selectors() {
    let dma = VecDma::new(RAM_BASE, 0x10000);
    let mut dev = VirtioMmioBlk::from_memory(vec![0u8; SECTOR_SIZE], false).unwrap();
    for sel in [0u32, 1, 7, u32::MAX] {
        dev.write_control_u32(reg_offset::SHM_SEL, sel, &dma)
            .unwrap();
        assert_eq!(dev.read_control_u32(reg_offset::SHM_LEN_LOW), u32::MAX);
        assert_eq!(dev.read_control_u32(reg_offset::SHM_LEN_HIGH), u32::MAX);
        assert_eq!(dev.read_control_u32(reg_offset::SHM_BASE_LOW), u32::MAX);
        assert_eq!(dev.read_control_u32(reg_offset::SHM_BASE_HIGH), u32::MAX);
    }
}

#[test]
fn snapshot_rejects_ready_queue_with_zero_size_and_oversized_queue_num() {
    let disk = vec![0u8; 4096];
    let dev = VirtioMmioBlk::from_memory(disk.clone(), false).unwrap();
    let mut ready_zero = dev.snapshot_state().unwrap();
    ready_zero.queue_ready = true;
    ready_zero.queue_num = 0;
    let encoded_ready_zero = ready_zero.encode();
    assert!(snapshot::VirtioBlkSnapshot::decode(&encoded_ready_zero).is_err());

    let mut fresh = VirtioMmioBlk::from_memory(disk.clone(), false).unwrap();
    assert!(fresh.restore_state(&ready_zero).is_err());

    let mut oversized = dev.snapshot_state().unwrap();
    oversized.queue_num = QUEUE_NUM_MAX.checked_mul(2).unwrap();
    oversized.queue_ready = true;
    assert!(fresh.restore_state(&oversized).is_err());
}
