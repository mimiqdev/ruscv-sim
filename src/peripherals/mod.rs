//! 外设模块
//!
//! 实现 RISC-V 平台常用的外设：
//!
//! - [`clint`]: Core Local Interruptor (本地定时器和软件中断)
//! - [`plic`]: Platform-Level Interrupt Controller (平台级中断控制器)
//! - [`uart16550`]: UART 16550 串口控制器
//!
//! # 示例
//!
//! ```
//! use ruscv_sim::peripherals::{Clint, Plic, Uart16550};
//!
//! // 创建外设
//! let clint = Clint::new(0x0200_0000, 4, 10_000_000);
//! let plic = Plic::new(0x0C00_0000, 32, 8);
//! let uart = Uart16550::new(0x1000_0000);
//! assert_eq!(clint.base_addr(), 0x0200_0000);
//! assert_eq!(plic.base_addr(), 0x0C00_0000);
//! assert_eq!(uart.base_addr(), 0x1000_0000);
//! ```

// 子模块声明
pub mod aplic;
pub mod clint;
pub mod plic;
pub mod uart16550;
pub mod virtio_blk;

// 公开导出
pub use aplic::{APLIC_DOMAIN_SIZE, APLIC_NUM_SOURCES, APLIC_ROOT_BASE, APLIC_S_BASE};
pub use clint::{Clint, CLINT_SIZE};
pub use plic::{Plic, MAX_INTERRUPT_SOURCES, MAX_PRIORITY, PLIC_SIZE};
pub use uart16550::{Uart16550, FIFO_DEPTH, UART_SIZE};
pub use virtio_blk::{
    VirtioDma, VirtioMmioBlk, QUEUE_NUM_MAX as VIRTIO_QUEUE_NUM_MAX,
    SECTOR_SIZE as VIRTIO_SECTOR_SIZE, VIRTIO_MMIO_SIZE,
};

/// 外设错误类型
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeripheralError {
    /// 无效地址
    InvalidAddress(u64),
    /// 无效参数
    InvalidParameter(String),
    /// 访问权限错误
    AccessDenied,
    /// 未实现的功能
    NotImplemented,
    /// 设备忙
    Busy,
    /// 超时
    Timeout,
}

impl std::fmt::Display for PeripheralError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeripheralError::InvalidAddress(addr) => {
                write!(f, "Invalid peripheral address: 0x{:016x}", addr)
            }
            PeripheralError::InvalidParameter(param) => {
                write!(f, "Invalid parameter: {}", param)
            }
            PeripheralError::AccessDenied => write!(f, "Access denied"),
            PeripheralError::NotImplemented => write!(f, "Feature not implemented"),
            PeripheralError::Busy => write!(f, "Peripheral busy"),
            PeripheralError::Timeout => write!(f, "Operation timeout"),
        }
    }
}

impl std::error::Error for PeripheralError {}

/// 外设 trait
///
/// 定义外设的通用接口
pub trait Peripheral: Send {
    /// 获取外设名称
    fn name(&self) -> &str;
    /// 获取基地址
    fn base_addr(&self) -> u64;
    /// 获取内存映射大小
    fn size(&self) -> usize;
    /// 复位外设
    fn reset(&mut self);
    /// 检查是否产生中断
    fn interrupt_pending(&self) -> bool;
    /// 获取中断号（如果有）
    fn interrupt_id(&self) -> Option<u32>;
}

/// 标准 RISC-V 平台外设配置
///
/// 提供常见 RISC-V 平台的默认外设配置
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    /// CLINT 基地址
    pub clint_base: u64,
    /// PLIC 基地址
    pub plic_base: u64,
    /// UART 基地址
    pub uart_base: u64,
    /// Hart 数量
    pub num_harts: u32,
    /// PLIC 中断源数量
    pub plic_sources: u32,
}

impl PlatformConfig {
    /// SiFive HiFive1 配置
    pub fn hifive1() -> Self {
        Self {
            clint_base: 0x0200_0000,
            plic_base: 0x0C00_0000,
            uart_base: 0x1001_3000,
            num_harts: 1,
            plic_sources: 52,
        }
    }

    /// QEMU Virt 配置
    pub fn qemu_virt() -> Self {
        Self {
            clint_base: 0x0200_0000,
            plic_base: 0x0C00_0000,
            uart_base: 0x1000_0000,
            num_harts: 4,
            plic_sources: 96,
        }
    }

    /// 创建默认配置（单核）
    pub fn default_single_hart() -> Self {
        Self {
            clint_base: 0x0200_0000,
            plic_base: 0x0C00_0000,
            uart_base: 0x1000_0000,
            num_harts: 1,
            plic_sources: 32,
        }
    }
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self::default_single_hart()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 测试平台配置
    #[test]
    fn test_platform_config() {
        let hifive1 = PlatformConfig::hifive1();
        assert_eq!(hifive1.clint_base, 0x0200_0000);
        assert_eq!(hifive1.plic_base, 0x0C00_0000);
        assert_eq!(hifive1.num_harts, 1);

        let qemu = PlatformConfig::qemu_virt();
        assert_eq!(qemu.num_harts, 4);
        assert_eq!(qemu.plic_sources, 96);
    }

    /// 测试完整外设系统集成
    #[test]
    fn test_peripheral_integration() {
        let config = PlatformConfig::default_single_hart();

        let mut clint = Clint::new(config.clint_base, config.num_harts, 10_000_000);
        let mut plic = Plic::new(
            config.plic_base,
            config.plic_sources,
            config.num_harts * 2, // M-mode + S-mode
        );
        let mut uart = Uart16550::new(config.uart_base);

        // 测试 CLINT 访问
        assert!(clint.write_mapped(0x4000, 0x0100, 8).is_ok());
        assert_eq!(clint.read_mtimecmp(0), Some(0x0100));

        // 测试 PLIC 访问
        assert!(!plic.write_guest_word(4, 0x05));
        assert_eq!(plic.read_guest_word(4), 0x05);

        // 测试 UART 访问
        uart.write_reg(1, 0x01);
        assert_eq!(uart.read_reg(1), 0x01);
    }

    /// 测试 CLINT 和 PLIC 中断交互
    #[test]
    fn test_interrupt_integration() {
        use crate::peripherals::clint::reg_offset as clint_offset;
        use crate::peripherals::plic::reg_offset as plic_offset;

        let config = PlatformConfig::default_single_hart();

        let mut clint = Clint::new(config.clint_base, config.num_harts, 10_000_000);
        let mut plic = Plic::new(config.plic_base, 32, 2);

        // 配置 CLINT 定时器中断
        clint
            .write_mapped(clint_offset::MTIMECMP_BASE, 100, 8)
            .unwrap();

        // 设置 mtime 触发中断
        clint.write_mapped(clint_offset::MTIME, 100, 8).unwrap();

        // 验证 CLINT 中断
        assert!(clint.is_timer_interrupt_pending(0));

        // 配置 PLIC 中断
        plic.write_priority(10, 5);
        plic.write_enable(0, 0, 1 << 10);
        plic.trigger_interrupt(10);

        // 声明 PLIC 中断（读取上下文 0 的 claim/complete 寄存器）
        let irq_id = plic.read_guest_word(plic_offset::CLAIM_COMPLETE_BASE);
        assert_eq!(irq_id, 10);
    }

    /// 测试 UART 通过 PLIC 产生中断
    #[test]
    fn test_uart_plic_integration() {
        let config = PlatformConfig::default_single_hart();

        let uart = Arc::new(Mutex::new(Uart16550::new(config.uart_base)));
        let plic = Arc::new(Mutex::new(Plic::new(config.plic_base, 32, 2)));

        // 设置 UART 中断回调，触发 PLIC 中断
        {
            let plic_clone = plic.clone();
            let mut uart_guard = uart.lock().unwrap();
            uart_guard.set_interrupt_callback(move || {
                let mut plic_guard = plic_clone.lock().unwrap();
                plic_guard.trigger_interrupt(10); // UART 中断源 ID
            });
        }

        // 配置 UART 产生中断
        {
            let mut uart_guard = uart.lock().unwrap();
            uart_guard.write_reg(uart16550::reg_offset::MCR, uart16550::mcr_bits::OUT2);
            uart_guard.write_reg(uart16550::reg_offset::IER, uart16550::ier_bits::ERBFI);
        }

        // 配置 PLIC
        {
            let mut plic_guard = plic.lock().unwrap();
            plic_guard.write_priority(10, 5);
            plic_guard.write_enable(0, 0, 1 << 10);
        }

        // UART 接收数据，应该触发 PLIC 中断
        {
            let mut uart_guard = uart.lock().unwrap();
            uart_guard.receive_byte(0x41);
        }

        // 验证 PLIC 中有挂起的中断
        let plic_guard = plic.lock().unwrap();
        assert!(plic_guard.is_pending(10));
    }

    /// 测试外设错误类型
    #[test]
    fn test_peripheral_error() {
        let err = PeripheralError::InvalidAddress(0x1234);
        assert!(err.to_string().contains("0x0000000000001234"));

        let err = PeripheralError::InvalidParameter("test".to_string());
        assert!(err.to_string().contains("test"));

        let err = PeripheralError::AccessDenied;
        assert!(err.to_string().contains("Access denied"));
    }
}
