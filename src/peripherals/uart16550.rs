//! UART 16550 实现
//!
//! 实现标准的 NS16550D UART 控制器，提供：
//! - 收发 FIFO
//! - 可编程波特率
//! - 中断支持
//! - 流控支持（RTS/CTS）

use crate::tlm::{
    AddressRange, ScTime, TlmCommand, TlmError, TlmGenericPayload, TlmResponseStatus, TlmTarget,
};

/// UART 寄存器偏移
pub mod reg_offset {
    /// 接收缓冲寄存器（读）/ 发送保持寄存器（写）
    pub const RBR_THR: u64 = 0x00;
    /// 中断使能寄存器
    pub const IER: u64 = 0x01;
    /// 中断标识寄存器（读）/ FIFO 控制寄存器（写）
    pub const IIR_FCR: u64 = 0x02;
    /// 线路控制寄存器
    pub const LCR: u64 = 0x03;
    /// 调制解调器控制寄存器
    pub const MCR: u64 = 0x04;
    /// 线路状态寄存器
    pub const LSR: u64 = 0x05;
    /// 调制解调器状态寄存器
    pub const MSR: u64 = 0x06;
    /// 暂存寄存器
    pub const SCR: u64 = 0x07;
    /// 除数锁存器低字节（DLAB=1）
    pub const DLL: u64 = 0x00;
    /// 除数锁存器高字节（DLAB=1）
    pub const DLM: u64 = 0x01;
}

/// UART 默认内存映射大小
pub const UART_SIZE: usize = 8;

/// FIFO 深度
pub const FIFO_DEPTH: usize = 16;

/// 线路状态寄存器位
pub mod lsr_bits {
    /// 数据就绪
    pub const DR: u8 = 0x01;
    /// 溢出错误
    pub const OE: u8 = 0x02;
    /// 奇偶校验错误
    pub const PE: u8 = 0x04;
    /// 帧错误
    pub const FE: u8 = 0x08;
    /// 间隔信号检测
    pub const BI: u8 = 0x10;
    /// 发送保持寄存器空
    pub const THRE: u8 = 0x20;
    /// 发送器空
    pub const TEMT: u8 = 0x40;
    /// 接收 FIFO 错误
    pub const RFE: u8 = 0x80;
}

/// 中断使能寄存器位
pub mod ier_bits {
    /// 接收数据可用中断
    pub const ERBFI: u8 = 0x01;
    /// 发送保持寄存器空中断
    pub const ETBEI: u8 = 0x02;
    /// 接收线路状态中断
    pub const ELSI: u8 = 0x04;
    /// 调制解调器状态中断
    pub const EDSSI: u8 = 0x08;
}

/// 中断标识寄存器编码
pub mod iir_bits {
    /// 中断挂起（0=有中断，1=无中断）
    pub const NO_INT: u8 = 0x01;
    /// 中断 ID 位
    pub const ID_MASK: u8 = 0x0E;
    /// FIFO 使能位
    pub const FIFO_EN: u8 = 0xC0;

    /// 中断类型
    pub const MODEM_STATUS: u8 = 0x00;
    pub const TRANSMIT_EMPTY: u8 = 0x02;
    pub const RECEIVE_DATA: u8 = 0x04;
    pub const LINE_STATUS: u8 = 0x06;
    pub const CHARACTER_TIMEOUT: u8 = 0x0C;
}

/// FIFO 控制寄存器位
pub mod fcr_bits {
    /// FIFO 使能
    pub const FIFO_ENABLE: u8 = 0x01;
    /// 接收 FIFO 复位
    pub const RCVR_FIFO_RESET: u8 = 0x02;
    /// 发送 FIFO 复位
    pub const XMIT_FIFO_RESET: u8 = 0x04;
    /// DMA 模式选择
    pub const DMA_MODE_SELECT: u8 = 0x08;
    /// 接收触发级别（00=1, 01=4, 10=8, 11=14）
    pub const RCVR_TRIGGER_LSB: u8 = 0x40;
    pub const RCVR_TRIGGER_MSB: u8 = 0x80;
}

/// 线路控制寄存器位
pub mod lcr_bits {
    /// 字长度选择位 0
    pub const WLS0: u8 = 0x01;
    /// 字长度选择位 1
    pub const WLS1: u8 = 0x02;
    /// 停止位数量
    pub const STB: u8 = 0x04;
    /// 奇偶校验使能
    pub const PEN: u8 = 0x08;
    /// 偶校验选择
    pub const EPS: u8 = 0x10;
    /// 强制奇偶校验
    pub const SP: u8 = 0x20;
    /// 设置间隔
    pub const SB: u8 = 0x40;
    /// 除数锁存访问位
    pub const DLAB: u8 = 0x80;
}

/// 调制解调器控制寄存器位
pub mod mcr_bits {
    /// DTR
    pub const DTR: u8 = 0x01;
    /// RTS
    pub const RTS: u8 = 0x02;
    /// OUT1
    pub const OUT1: u8 = 0x04;
    /// OUT2（通常用于中断使能）
    pub const OUT2: u8 = 0x08;
    /// 环回模式
    pub const LOOP: u8 = 0x10;
}

/// Side-effect-free coherent device inspection (not debugger wiring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UartInspection {
    pub base_addr: u64,
    pub rx_fifo: Vec<u8>,
    pub tx_fifo: Vec<u8>,
    /// IER, FCR, LCR, MCR, LSR, MSR, SCR, DLL, DLM and RX trigger.
    pub registers: [u8; 10],
}

/// UART 16550 外设
pub struct Uart16550 {
    /// 基地址
    base_addr: u64,
    /// 接收 FIFO
    pub rx_fifo: Vec<u8>,
    /// 发送 FIFO
    pub tx_fifo: Vec<u8>,
    /// 中断使能寄存器
    ier: u8,
    /// FIFO 控制寄存器
    fcr: u8,
    /// 线路控制寄存器
    lcr: u8,
    /// 调制解调器控制寄存器
    mcr: u8,
    /// 线路状态寄存器
    lsr: u8,
    /// 调制解调器状态寄存器
    msr: u8,
    /// 暂存寄存器
    scr: u8,
    /// 除数锁存器低字节
    dll: u8,
    /// 除数锁存器高字节
    dlm: u8,
    /// 接收触发级别
    rx_trigger: u8,
    /// NS16550A THRE interrupt latch (set on THR empty transition or ETBEI
    /// rising edge while THRE is set; cleared by reading IIR when THRE is the
    /// highest pending interrupt, or when ETBEI is disabled).
    thre_ip: bool,
    /// When true (native Platform console), bytes written to THR leave
    /// immediately to the host sink, so `LSR.THRE | LSR.TEMT` stay ready even
    /// after `tx_fifo` reaches `FIFO_DEPTH`.
    instant_tx_ready: bool,
    /// 字节接收回调
    rx_callback: Option<Box<dyn FnMut(u8) + Send + Sync>>,
    /// 中断回调
    interrupt_callback: Option<Box<dyn FnMut() + Send + Sync>>,
    /// 输出回调（用于发送数据到外部）
    output_callback: Option<Box<dyn FnMut(u8) + Send + Sync>>,
}

impl std::fmt::Debug for Uart16550 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uart16550")
            .field("base_addr", &self.base_addr)
            .field("rx_fifo", &self.rx_fifo)
            .field("tx_fifo", &self.tx_fifo)
            .field("ier", &self.ier)
            .field("fcr", &self.fcr)
            .field("lcr", &self.lcr)
            .field("mcr", &self.mcr)
            .field("lsr", &self.lsr)
            .field("msr", &self.msr)
            .field("scr", &self.scr)
            .field("dll", &self.dll)
            .field("dlm", &self.dlm)
            .field("rx_trigger", &self.rx_trigger)
            .field("rx_callback", &self.rx_callback.is_some())
            .field("interrupt_callback", &self.interrupt_callback.is_some())
            .field("output_callback", &self.output_callback.is_some())
            .finish()
    }
}

impl Uart16550 {
    /// 创建新的 UART 16550 实例
    ///
    /// # 参数
    /// - `base_addr`: UART 基地址
    ///
    /// # 示例
    /// ```
    /// use ruscv_sim::peripherals::Uart16550;
    ///
    /// let uart = Uart16550::new(0x1000_0000);
    /// ```
    pub fn new(base_addr: u64) -> Self {
        let mut uart = Self {
            base_addr,
            rx_fifo: Vec::with_capacity(FIFO_DEPTH),
            tx_fifo: Vec::with_capacity(FIFO_DEPTH),
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            lsr: lsr_bits::THRE | lsr_bits::TEMT, // 初始发送器空
            msr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            rx_trigger: 1,
            thre_ip: true,
            instant_tx_ready: false,
            rx_callback: None,
            interrupt_callback: None,
            output_callback: None,
        };
        uart.update_lsr();
        uart
    }

    /// Enables instantaneous transmit readiness for the Platform console UART
    /// so continuous guest output never stalls on `LSR.THRE`.
    pub(crate) fn set_instant_tx_ready(&mut self, enabled: bool) {
        self.instant_tx_ready = enabled;
        self.update_lsr();
    }

    pub(crate) fn inspect(&self) -> UartInspection {
        UartInspection {
            base_addr: self.base_addr,
            rx_fifo: self.rx_fifo.clone(),
            tx_fifo: self.tx_fifo.clone(),
            registers: [
                self.ier,
                self.fcr,
                self.lcr,
                self.mcr,
                self.lsr,
                self.msr,
                self.scr,
                self.dll,
                self.dlm,
                self.rx_trigger,
            ],
        }
    }

    /// 获取基地址
    pub fn base_addr(&self) -> u64 {
        self.base_addr
    }

    /// 检查是否启用 FIFO
    pub fn fifo_enabled(&self) -> bool {
        (self.fcr & fcr_bits::FIFO_ENABLE) != 0
    }

    /// 检查 DLAB
    pub fn dlab(&self) -> bool {
        (self.lcr & lcr_bits::DLAB) != 0
    }

    /// Returns whether internal loopback (`MCR.LOOP`) is enabled.
    pub fn loopback_enabled(&self) -> bool {
        (self.mcr & mcr_bits::LOOP) != 0
    }

    /// 更新线路状态寄存器
    fn update_lsr(&mut self) {
        // 数据就绪位
        if !self.rx_fifo.is_empty() {
            self.lsr |= lsr_bits::DR;
        } else {
            self.lsr &= !lsr_bits::DR;
        }

        let prev_thre = (self.lsr & lsr_bits::THRE) != 0;

        // 发送器空位 / 发送保持寄存器空位
        if self.tx_fifo.is_empty() || (self.instant_tx_ready && self.fifo_enabled()) {
            self.lsr |= lsr_bits::TEMT;
        } else {
            self.lsr &= !lsr_bits::TEMT;
        }

        if self.instant_tx_ready || self.tx_fifo.len() < FIFO_DEPTH {
            self.lsr |= lsr_bits::THRE;
        } else {
            self.lsr &= !lsr_bits::THRE;
        }

        // Re-arm the NS16550A THRE interrupt latch on a 0 -> 1 THRE edge
        // (e.g., when a full TX FIFO drains via `clear_tx_fifo` or FCR reset).
        let next_thre = (self.lsr & lsr_bits::THRE) != 0;
        if !prev_thre && next_thre {
            self.thre_ip = true;
        }
    }

    /// 检查是否有中断挂起
    pub fn interrupt_pending(&self) -> bool {
        // OUT2 必须置位才允许中断
        if (self.mcr & mcr_bits::OUT2) == 0 {
            return false;
        }

        // 线路状态中断
        if (self.ier & ier_bits::ELSI) != 0 && (self.lsr & 0x1E) != 0 {
            return true;
        }

        // 接收数据可用中断
        if (self.ier & ier_bits::ERBFI) != 0 && (self.lsr & lsr_bits::DR) != 0 {
            return true;
        }

        // 发送保持寄存器空中断
        if (self.ier & ier_bits::ETBEI) != 0 && self.thre_ip && (self.lsr & lsr_bits::THRE) != 0 {
            return true;
        }

        // 调制解调器状态中断
        if (self.ier & ier_bits::EDSSI) != 0 {
            // 简化实现：假设有调制解调器状态变化
            return false;
        }

        false
    }

    /// 获取中断标识
    pub fn interrupt_id(&self) -> u8 {
        let fifo_bits = if self.fifo_enabled() {
            iir_bits::FIFO_EN
        } else {
            0
        };
        if !self.interrupt_pending() {
            return fifo_bits | iir_bits::NO_INT;
        }

        let mut iir = fifo_bits;

        // 优先级：线路状态 > 接收数据 > 发送空 > 调制解调器状态
        if (self.ier & ier_bits::ELSI) != 0 && (self.lsr & 0x1E) != 0 {
            iir |= iir_bits::LINE_STATUS;
        } else if (self.ier & ier_bits::ERBFI) != 0 && (self.lsr & lsr_bits::DR) != 0 {
            if self.fifo_enabled()
                && self.rx_fifo.len() >= self.rx_trigger as usize
                && self.rx_trigger == 14
            {
                iir |= iir_bits::CHARACTER_TIMEOUT;
            } else {
                iir |= iir_bits::RECEIVE_DATA;
            }
        } else if (self.ier & ier_bits::ETBEI) != 0
            && self.thre_ip
            && (self.lsr & lsr_bits::THRE) != 0
        {
            iir |= iir_bits::TRANSMIT_EMPTY;
        } else if (self.ier & ier_bits::EDSSI) != 0 {
            iir |= iir_bits::MODEM_STATUS;
        } else {
            iir |= iir_bits::NO_INT;
        }

        iir
    }

    /// 接收一个字节（外部调用）
    pub fn receive_byte(&mut self, byte: u8) {
        if self.rx_fifo.len() < FIFO_DEPTH {
            self.rx_fifo.push(byte);
            self.update_lsr();
            self.check_interrupt();
        } else {
            // FIFO 溢出
            self.lsr |= lsr_bits::OE;
            if self.fifo_enabled() {
                self.lsr |= lsr_bits::RFE;
            }
            self.check_interrupt();
        }
    }

    /// 读取接收缓冲寄存器
    fn read_rbr(&mut self) -> u8 {
        if !self.rx_fifo.is_empty() {
            let byte = self.rx_fifo.remove(0);
            self.update_lsr();
            self.check_interrupt();
            byte
        } else {
            0
        }
    }

    /// 写入发送保持寄存器
    fn write_thr(&mut self, byte: u8) {
        // Loopback mode (MCR.LOOP) routes transmitted bytes back to RX FIFO.
        if (self.mcr & mcr_bits::LOOP) != 0 {
            self.receive_byte(byte);
            self.thre_ip = (self.lsr & lsr_bits::THRE) != 0;
            self.check_interrupt();
            return;
        }
        // 调用输出回调
        if let Some(ref mut cb) = self.output_callback {
            cb(byte);
        }

        if self.tx_fifo.len() < FIFO_DEPTH {
            self.tx_fifo.push(byte);
        }
        self.update_lsr();
        self.thre_ip = (self.lsr & lsr_bits::THRE) != 0;
        self.check_interrupt();
    }

    /// 检查并触发中断
    fn check_interrupt(&mut self) {
        if self.interrupt_pending() {
            if let Some(ref mut cb) = self.interrupt_callback {
                cb();
            }
        }
    }

    /// 设置字节接收回调
    pub fn set_rx_callback(&mut self, cb: impl FnMut(u8) + Send + Sync + 'static) {
        self.rx_callback = Some(Box::new(cb));
    }

    /// 设置中断回调
    pub fn set_interrupt_callback(&mut self, cb: impl FnMut() + Send + Sync + 'static) {
        self.interrupt_callback = Some(Box::new(cb));
    }

    /// 设置输出回调（发送数据时调用）
    pub fn set_output_callback(&mut self, cb: impl FnMut(u8) + Send + Sync + 'static) {
        self.output_callback = Some(Box::new(cb));
    }

    /// 获取波特率
    pub fn baud_rate(&self) -> u32 {
        let divisor = ((self.dlm as u16) << 8) | (self.dll as u16);
        if divisor == 0 {
            0
        } else {
            // 假设基频 1.8432 MHz
            1_843_200 / (divisor as u32 * 16)
        }
    }

    /// 获取接收 FIFO 数据（用于测试）
    pub fn rx_fifo_data(&self) -> &[u8] {
        &self.rx_fifo
    }

    /// Returns how many additional bytes the RX buffer can accept without
    /// overflowing (`FIFO_DEPTH` when FIFOs are enabled, otherwise 1 byte).
    pub fn rx_available(&self) -> usize {
        let cap = if self.fifo_enabled() { FIFO_DEPTH } else { 1 };
        cap.saturating_sub(self.rx_fifo.len())
    }

    /// 获取发送 FIFO 数据（用于测试）
    pub fn tx_fifo_data(&self) -> &[u8] {
        &self.tx_fifo
    }

    /// 清空接收 FIFO
    pub fn clear_rx_fifo(&mut self) {
        self.rx_fifo.clear();
        self.update_lsr();
    }

    /// 清空发送 FIFO
    pub fn clear_tx_fifo(&mut self) {
        self.tx_fifo.clear();
        self.update_lsr();
        self.check_interrupt();
    }

    /// 读取寄存器
    pub fn read_reg(&mut self, offset: u64) -> u8 {
        match offset {
            reg_offset::RBR_THR => {
                if self.dlab() {
                    self.dll
                } else {
                    self.read_rbr()
                }
            }
            reg_offset::IER => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            reg_offset::IIR_FCR => {
                let iir = self.interrupt_id();
                // NS16550A: reading IIR when TRANSMIT_EMPTY is the reported
                // interrupt clears the THRE interrupt pending latch.
                if (iir & iir_bits::NO_INT) == 0
                    && (iir & iir_bits::ID_MASK) == iir_bits::TRANSMIT_EMPTY
                {
                    self.thre_ip = false;
                }
                iir
            }
            reg_offset::LCR => self.lcr,
            reg_offset::MCR => self.mcr,
            reg_offset::LSR => {
                let lsr = self.lsr;
                // 读取 LSR 清除某些位
                self.lsr &= !(lsr_bits::OE | lsr_bits::PE | lsr_bits::FE | lsr_bits::BI);
                lsr
            }
            reg_offset::MSR => {
                if (self.mcr & mcr_bits::LOOP) != 0 {
                    // NS16550A loopback: RTS->CTS(4), DTR->DSR(5), OUT1->RI(6), OUT2->DCD(7)
                    let mut msr = 0u8;
                    if (self.mcr & mcr_bits::RTS) != 0 {
                        msr |= 0x10;
                    }
                    if (self.mcr & mcr_bits::DTR) != 0 {
                        msr |= 0x20;
                    }
                    if (self.mcr & mcr_bits::OUT1) != 0 {
                        msr |= 0x40;
                    }
                    if (self.mcr & mcr_bits::OUT2) != 0 {
                        msr |= 0x80;
                    }
                    msr
                } else {
                    0x00
                }
            }
            reg_offset::SCR => self.scr,
            _ => 0,
        }
    }

    /// 写入寄存器
    pub fn write_reg(&mut self, offset: u64, value: u8) {
        match offset {
            reg_offset::RBR_THR => {
                if self.dlab() {
                    self.dll = value;
                } else {
                    self.write_thr(value);
                }
            }
            reg_offset::IER => {
                if self.dlab() {
                    self.dlm = value;
                } else {
                    let prev_etbei = (self.ier & ier_bits::ETBEI) != 0;
                    self.ier = value & 0x0F;
                    let next_etbei = (self.ier & ier_bits::ETBEI) != 0;
                    if next_etbei && !prev_etbei && (self.lsr & lsr_bits::THRE) != 0 {
                        self.thre_ip = true;
                    } else if !next_etbei {
                        self.thre_ip = false;
                    }
                    self.check_interrupt();
                }
            }
            reg_offset::IIR_FCR => {
                // FCR 是只写的
                self.fcr = value;

                // 处理 FIFO 复位
                if value & fcr_bits::RCVR_FIFO_RESET != 0 {
                    self.rx_fifo.clear();
                }
                if value & fcr_bits::XMIT_FIFO_RESET != 0 {
                    self.tx_fifo.clear();
                }
                self.update_lsr();
                self.check_interrupt();

                // 接收触发级别
                let trigger =
                    (value & (fcr_bits::RCVR_TRIGGER_MSB | fcr_bits::RCVR_TRIGGER_LSB)) >> 6;
                self.rx_trigger = match trigger {
                    0 => 1,
                    1 => 4,
                    2 => 8,
                    3 => 14,
                    _ => 1,
                };
            }
            reg_offset::LCR => {
                self.lcr = value;
            }
            reg_offset::MCR => {
                self.mcr = value;
                self.check_interrupt(); // OUT2 变化可能影响中断
            }
            reg_offset::LSR => {
                // LSR 是只读的，忽略写入
            }
            reg_offset::MSR => {
                // MSR 是只读的，忽略写入
            }
            reg_offset::SCR => {
                self.scr = value;
            }
            _ => {}
        }
    }

    /// Applies one register write and reports a transmitted byte (device D4).
    ///
    /// The write has exactly the effect of [`Self::write_reg`].  When it
    /// reaches the transmit holding register with DLAB clear and internal
    /// loopback (`MCR.LOOP`) disabled, the written byte is returned so the
    /// Platform's one UART publication site can report it as a
    /// `PlatformEvent::UartTransmit` (under loopback the byte routes to RBR
    /// and `None` is returned).  The transmit FIFO's own capacity does
    /// not change that: the byte left the guest either way, and the native
    /// branch and the in-tree device target both publish it.  A write that
    /// lands in the divisor latch returns `None`.
    pub(crate) fn write_reg_reporting(&mut self, offset: u64, value: u8) -> Option<u8> {
        let transmitted =
            (offset == reg_offset::RBR_THR && !self.dlab() && (self.mcr & mcr_bits::LOOP) == 0)
                .then_some(value);
        self.write_reg(offset, value);
        transmitted
    }
}

impl TlmTarget for Uart16550 {
    fn b_transport(
        &mut self,
        trans: &mut TlmGenericPayload,
        _delay: &mut ScTime,
    ) -> Result<(), TlmError> {
        let addr = trans.address();

        // 检查地址范围
        if addr < self.base_addr || addr >= self.base_addr + UART_SIZE as u64 {
            trans.set_response_status(TlmResponseStatus::InvalidAddress);
            return Err(TlmError::InvalidAddress64(addr));
        }

        let offset = addr - self.base_addr;

        match trans.command() {
            TlmCommand::Read => {
                let value = self.read_reg(offset);
                trans.data_mut()[0] = value;
                trans.set_response_status(TlmResponseStatus::Ok);
            }
            TlmCommand::Write => {
                let value = trans.data().first().copied().unwrap_or(0);
                self.write_reg(offset, value);
                trans.set_response_status(TlmResponseStatus::Ok);
            }
        }

        Ok(())
    }

    fn get_address_ranges(&self) -> Vec<AddressRange> {
        vec![AddressRange::new(
            self.base_addr,
            self.base_addr + UART_SIZE as u64 - 1,
        )]
    }
}

#[cfg(test)]
#[path = "uart16550_tests.rs"]
mod tests;
