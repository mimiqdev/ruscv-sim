//! Canonical snapshot of NS16550A UART registers and FIFOs.

use super::{Uart16550, FIFO_DEPTH};
use crate::snapshot::{SnapshotError, SnapshotReader, SnapshotWriter};

pub(crate) const UART_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

fn validate_non_fifo_rx_depth(fcr: u8, rx_len: usize) -> Result<(), SnapshotError> {
    if (fcr & super::fcr_bits::FIFO_ENABLE) == 0 && rx_len > 1 {
        return Err(SnapshotError::malformed(
            "UART snapshot RX FIFO holds more than 1 byte with FIFO mode disabled",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UartSnapshot {
    pub(crate) rx_fifo: Vec<u8>,
    pub(crate) tx_fifo: Vec<u8>,
    pub(crate) ier: u8,
    pub(crate) fcr: u8,
    pub(crate) lcr: u8,
    pub(crate) mcr: u8,
    pub(crate) lsr: u8,
    pub(crate) msr: u8,
    pub(crate) scr: u8,
    pub(crate) dll: u8,
    pub(crate) dlm: u8,
    pub(crate) rx_trigger: u8,
    pub(crate) thre_ip: bool,
}

impl UartSnapshot {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut w = SnapshotWriter::new();
        w.write_u32(UART_SNAPSHOT_SCHEMA_VERSION);
        w.write_len_prefixed(&self.rx_fifo);
        w.write_len_prefixed(&self.tx_fifo);
        w.write_u8(self.ier);
        w.write_u8(self.fcr);
        w.write_u8(self.lcr);
        w.write_u8(self.mcr);
        w.write_u8(self.lsr);
        w.write_u8(self.msr);
        w.write_u8(self.scr);
        w.write_u8(self.dll);
        w.write_u8(self.dlm);
        w.write_u8(self.rx_trigger);
        w.write_bool(self.thre_ip);
        w.into_bytes()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut r = SnapshotReader::new(bytes);
        let version = r.read_u32()?;
        if version != UART_SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                expected: UART_SNAPSHOT_SCHEMA_VERSION,
                found: version,
            });
        }
        let rx_fifo = r.read_len_prefixed()?.to_vec();
        let tx_fifo = r.read_len_prefixed()?.to_vec();
        if rx_fifo.len() > FIFO_DEPTH || tx_fifo.len() > FIFO_DEPTH {
            return Err(SnapshotError::malformed(
                "UART snapshot FIFO exceeds hardware depth",
            ));
        }
        let ier = r.read_u8()?;
        let fcr = r.read_u8()?;
        validate_non_fifo_rx_depth(fcr, rx_fifo.len())?;
        let lcr = r.read_u8()?;
        let mcr = r.read_u8()?;
        let lsr = r.read_u8()?;
        let msr = r.read_u8()?;
        let scr = r.read_u8()?;
        let dll = r.read_u8()?;
        let dlm = r.read_u8()?;
        let rx_trigger = r.read_u8()?;
        if !matches!(rx_trigger, 1 | 4 | 8 | 14) {
            return Err(SnapshotError::malformed(format!(
                "UART snapshot RX trigger {rx_trigger} is invalid"
            )));
        }
        let thre_ip = r.read_bool()?;
        r.finish()?;
        Ok(Self {
            rx_fifo,
            tx_fifo,
            ier,
            fcr,
            lcr,
            mcr,
            lsr,
            msr,
            scr,
            dll,
            dlm,
            rx_trigger,
            thre_ip,
        })
    }
}

impl Uart16550 {
    pub(crate) fn snapshot_state(&self) -> UartSnapshot {
        // Exhaustive classification of every Uart16550 field without `..`.
        let Uart16550 {
            base_addr,
            rx_fifo,
            tx_fifo,
            ier,
            fcr,
            lcr,
            mcr,
            lsr,
            msr,
            scr,
            dll,
            dlm,
            rx_trigger,
            thre_ip,
            instant_tx_ready,
            rx_callback,
            interrupt_callback,
            output_callback,
        } = self;
        let _ = (
            base_addr,
            instant_tx_ready,
            rx_callback,
            interrupt_callback,
            output_callback,
        );
        UartSnapshot {
            rx_fifo: rx_fifo.clone(),
            tx_fifo: tx_fifo.clone(),
            ier: *ier,
            fcr: *fcr,
            lcr: *lcr,
            mcr: *mcr,
            lsr: *lsr,
            msr: *msr,
            scr: *scr,
            dll: *dll,
            dlm: *dlm,
            rx_trigger: *rx_trigger,
            thre_ip: *thre_ip,
        }
    }

    pub(crate) fn restore_state(&mut self, snapshot: &UartSnapshot) -> Result<(), SnapshotError> {
        if snapshot.rx_fifo.len() > FIFO_DEPTH || snapshot.tx_fifo.len() > FIFO_DEPTH {
            return Err(SnapshotError::malformed(
                "UART snapshot FIFO exceeds hardware depth",
            ));
        }
        validate_non_fifo_rx_depth(snapshot.fcr, snapshot.rx_fifo.len())?;
        if !matches!(snapshot.rx_trigger, 1 | 4 | 8 | 14) {
            return Err(SnapshotError::malformed(format!(
                "UART RX trigger {} is invalid",
                snapshot.rx_trigger
            )));
        }
        let Uart16550 {
            base_addr: _,
            rx_fifo,
            tx_fifo,
            ier,
            fcr,
            lcr,
            mcr,
            lsr,
            msr,
            scr,
            dll,
            dlm,
            rx_trigger,
            thre_ip,
            instant_tx_ready: _,
            rx_callback: _,
            interrupt_callback: _,
            output_callback: _,
        } = self;
        rx_fifo.clone_from(&snapshot.rx_fifo);
        tx_fifo.clone_from(&snapshot.tx_fifo);
        *ier = snapshot.ier;
        *fcr = snapshot.fcr;
        *lcr = snapshot.lcr;
        *mcr = snapshot.mcr;
        *lsr = snapshot.lsr;
        *msr = snapshot.msr;
        *scr = snapshot.scr;
        *dll = snapshot.dll;
        *dlm = snapshot.dlm;
        *rx_trigger = snapshot.rx_trigger;
        *thre_ip = snapshot.thre_ip;
        self.reconcile_lsr();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uart_snapshot_round_trips_registers_fifos_and_interrupt_state() {
        let mut uart = Uart16550::new(0x1000_0000);
        uart.set_instant_tx_ready(true);
        uart.write_reg(super::super::reg_offset::MCR, super::super::mcr_bits::OUT2);
        uart.write_reg(
            super::super::reg_offset::IER,
            super::super::ier_bits::ERBFI | super::super::ier_bits::ETBEI,
        );
        uart.receive_byte(b'A');
        uart.write_reg(super::super::reg_offset::RBR_THR, b'B');
        uart.write_reg(super::super::reg_offset::LCR, 0x80);
        uart.write_reg(super::super::reg_offset::DLL, 0x34);
        let snapshot = uart.snapshot_state();
        let encoded = snapshot.encode();
        let decoded = UartSnapshot::decode(&encoded).unwrap();
        assert_eq!(decoded, snapshot);

        let mut fresh = Uart16550::new(0x1000_0000);
        fresh.set_instant_tx_ready(true);
        fresh.restore_state(&decoded).unwrap();
        assert_eq!(fresh.snapshot_state(), snapshot);
        assert_eq!(fresh.rx_fifo_data(), b"A");
        assert_eq!(fresh.tx_fifo_data(), b"B");
        assert!(fresh.interrupt_pending());

        let mut bad = encoded.clone();
        bad.push(0);
        assert!(UartSnapshot::decode(&bad).is_err());
    }

    #[test]
    fn uart_snapshot_restore_reconciles_lsr_and_preserves_sticky_errors() {
        use super::super::lsr_bits;

        let sticky = lsr_bits::OE | lsr_bits::PE | lsr_bits::FE | lsr_bits::BI | lsr_bits::RFE;
        let empty_stale = UartSnapshot {
            rx_fifo: Vec::new(),
            tx_fifo: Vec::new(),
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            lsr: lsr_bits::DR | sticky,
            msr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            rx_trigger: 1,
            thre_ip: false,
        };
        let mut uart = Uart16550::new(0x1000_0000);
        uart.restore_state(&empty_stale).unwrap();
        assert_eq!(
            uart.inspect().registers[4],
            lsr_bits::THRE | lsr_bits::TEMT | sticky
        );

        let full_stale = UartSnapshot {
            rx_fifo: vec![0x41],
            tx_fifo: vec![0x42; FIFO_DEPTH],
            ier: 0,
            fcr: super::super::fcr_bits::FIFO_ENABLE,
            lcr: 0,
            mcr: 0,
            lsr: lsr_bits::THRE | lsr_bits::TEMT | lsr_bits::OE,
            msr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            rx_trigger: 1,
            thre_ip: true,
        };
        let mut non_instant = Uart16550::new(0x1000_0000);
        non_instant.restore_state(&full_stale).unwrap();
        assert_eq!(
            non_instant.inspect().registers[4],
            lsr_bits::DR | lsr_bits::OE
        );

        let no_thre_irq_stale = UartSnapshot {
            rx_fifo: Vec::new(),
            tx_fifo: Vec::new(),
            ier: super::super::ier_bits::ETBEI,
            fcr: 0,
            lcr: 0,
            mcr: super::super::mcr_bits::OUT2,
            lsr: 0,
            msr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            rx_trigger: 1,
            thre_ip: false,
        };
        let mut quiet = Uart16550::new(0x1000_0000);
        quiet.restore_state(&no_thre_irq_stale).unwrap();
        assert_ne!(quiet.inspect().registers[4] & lsr_bits::THRE, 0);
        assert!(!quiet.interrupt_pending());
        assert_eq!(
            quiet.read_reg(super::super::reg_offset::IIR_FCR) & super::super::iir_bits::NO_INT,
            super::super::iir_bits::NO_INT
        );
    }

    #[test]
    fn uart_snapshot_rejects_non_fifo_multi_byte_rx_without_mutating_state() {
        let invalid = UartSnapshot {
            rx_fifo: vec![b'A', b'B'],
            tx_fifo: Vec::new(),
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            lsr: super::super::lsr_bits::DR
                | super::super::lsr_bits::THRE
                | super::super::lsr_bits::TEMT,
            msr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            rx_trigger: 1,
            thre_ip: true,
        };
        let encoded_invalid = invalid.encode();
        assert!(matches!(
            UartSnapshot::decode(&encoded_invalid),
            Err(SnapshotError::Malformed(_))
        ));

        let mut target = Uart16550::new(0x1000_0000);
        target.receive_byte(b'Z');
        let before = target.snapshot_state();
        assert!(matches!(
            target.restore_state(&invalid),
            Err(SnapshotError::Malformed(_))
        ));
        assert_eq!(target.snapshot_state(), before);

        let valid_fifo = UartSnapshot {
            fcr: super::super::fcr_bits::FIFO_ENABLE,
            ..invalid.clone()
        };
        let decoded_fifo = UartSnapshot::decode(&valid_fifo.encode()).unwrap();
        let mut fifo_target = Uart16550::new(0x1000_0000);
        fifo_target.restore_state(&decoded_fifo).unwrap();
        assert_eq!(fifo_target.rx_fifo_data(), b"AB");

        let valid_non_fifo = UartSnapshot {
            rx_fifo: vec![b'A'],
            ..invalid
        };
        let decoded_non_fifo = UartSnapshot::decode(&valid_non_fifo.encode()).unwrap();
        let mut non_fifo_target = Uart16550::new(0x1000_0000);
        non_fifo_target.restore_state(&decoded_non_fifo).unwrap();
        assert_eq!(non_fifo_target.rx_fifo_data(), b"A");
    }
}
