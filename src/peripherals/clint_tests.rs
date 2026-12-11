use super::*;
use std::sync::atomic::Ordering;

#[test]
fn test_clint_creation() {
    let clint = Clint::new(0x0200_0000, 4, 10_000_000);
    assert_eq!(clint.base_addr(), 0x0200_0000);
    assert_eq!(clint.num_harts(), 4);
    assert_eq!(clint.read_mtime(), 0);
}

#[test]
fn test_clint_mtime() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 测试 mtime 读写
    clint.write_mtime(0x1234_5678_9ABC_DEF0);
    assert_eq!(clint.read_mtime(), 0x1234_5678_9ABC_DEF0);
}

#[test]
fn test_clint_mtimecmp() {
    let mut clint = Clint::new(0x0200_0000, 4, 10_000_000);

    // 测试 mtimecmp 读写
    clint.write_mtimecmp(0, 0x1000);
    assert_eq!(clint.read_mtimecmp(0), Some(0x1000));

    clint.write_mtimecmp(3, 0x2000);
    assert_eq!(clint.read_mtimecmp(3), Some(0x2000));

    // 无效的 Hart ID
    assert_eq!(clint.read_mtimecmp(10), None);
}

#[test]
fn test_clint_msip() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 测试 msip 读写（只有第0位有效）
    clint.write_msip(0, 0xFFFFFFFF);
    assert_eq!(clint.read_msip(0), Some(0x1)); // 只有 bit 0

    clint.write_msip(0, 0);
    assert_eq!(clint.read_msip(0), Some(0));
}

#[test]
fn test_clint_timer_interrupt() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 设置 mtimecmp
    clint.write_mtimecmp(0, 100);

    // mtime < mtimecmp，无中断
    clint.write_mtime(50);
    assert!(!clint.is_timer_interrupt_pending(0));

    // mtime >= mtimecmp，有中断
    clint.write_mtime(100);
    assert!(clint.is_timer_interrupt_pending(0));

    // 清除中断
    clint.clear_timer_interrupt(0);
    assert!(!clint.is_timer_interrupt_pending(0));
}

#[test]
fn test_clint_software_interrupt() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 初始无中断
    assert!(!clint.is_software_interrupt_pending(0));

    // 设置 MSIP
    clint.write_msip(0, 1);
    assert!(clint.is_software_interrupt_pending(0));

    // 清除中断
    clint.clear_software_interrupt(0);
    assert!(!clint.is_software_interrupt_pending(0));
    assert_eq!(clint.read_msip(0), Some(0));
}

#[test]
fn test_clint_mapped_read_write() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 测试写入 mtime
    assert!(clint
        .write_mapped(reg_offset::MTIME, 0x1234_5678, 8)
        .is_ok());

    // 测试读取 mtime 低 32 位
    let read_value = clint.read_mapped(reg_offset::MTIME, 4).unwrap();
    assert_eq!(read_value, 0x1234_5678);
}

#[test]
fn test_clint_mapped_mtimecmp() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 测试写入 mtimecmp (Hart 1)
    assert!(clint
        .write_mapped(reg_offset::MTIMECMP_BASE + 8, 0x100, 8)
        .is_ok());
    assert_eq!(clint.read_mtimecmp(1), Some(0x100));
}

// ==================== 边界测试 ====================

#[test]
fn test_clint_invalid_hart_id() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 无效的 Hart ID 应该返回 None
    assert_eq!(clint.read_mtimecmp(100), None);
    assert_eq!(clint.read_msip(100), None);

    // 写入无效 Hart ID 不应该 panic
    clint.write_mtimecmp(100, 0x1234);
    clint.write_msip(100, 0x1);

    // 状态不应该改变
    assert_eq!(clint.read_mtimecmp(0), Some(u64::MAX));
    assert_eq!(clint.read_mtimecmp(1), Some(u64::MAX));
}

#[test]
fn test_clint_max_mtime_value() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 测试最大值 u64::MAX
    clint.write_mtime(u64::MAX);
    assert_eq!(clint.read_mtime(), u64::MAX);

    // mtimecmp = 0, mtime = MAX 应该产生中断
    clint.write_mtimecmp(0, 0);
    assert!(clint.is_timer_interrupt_pending(0));

    // 测试 mtimecmp = MAX
    clint.clear_timer_interrupt(0);
    clint.write_mtimecmp(0, u64::MAX);
    // mtime = MAX >= mtimecmp = MAX，应该产生中断
    assert!(clint.is_timer_interrupt_pending(0));

    // 测试 mtime = 0, mtimecmp = MAX，无中断
    clint.clear_timer_interrupt(0);
    clint.write_mtime(0);
    assert!(!clint.is_timer_interrupt_pending(0));
}

#[test]
fn test_clint_mtime_rollover() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 设置 mtime 接近最大值
    clint.write_mtime(u64::MAX);
    clint.write_mtimecmp(0, u64::MAX);
    assert!(clint.is_timer_interrupt_pending(0));

    // 回绕到 0 后 mtime < mtimecmp
    clint.advance_one_tick();
    assert_eq!(clint.read_mtime(), 0);
    assert!(!clint.is_timer_interrupt_pending(0));
}

#[test]
fn test_clint_invalid_data_length() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 无效的数据长度应该返回错误
    assert!(clint.read_mapped(reg_offset::MTIME, 3).is_err());
    assert!(clint.write_mapped(reg_offset::MTIME, 0, 3).is_err());
}

#[test]
fn test_clint_max_harts_boundary() {
    // 测试较大 Hart 数量边界
    // 注意：u32::MAX 会导致内存分配失败，测试合理的较大值即可
    let clint = Clint::new(0x0200_0000, 4096, 10_000_000);
    assert_eq!(clint.num_harts(), 4096);

    // 访问最后一个有效 Hart
    assert_eq!(clint.read_mtimecmp(4095), Some(u64::MAX));
    assert_eq!(clint.read_msip(4095), Some(0));

    // 访问超出范围
    assert_eq!(clint.read_mtimecmp(4096), None);
    assert_eq!(clint.read_msip(4096), None);
}

#[test]
fn test_clint_atomic_mtime_operations() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 测试原子写入
    clint.write_mtime_atomic(0x1234_5678_9ABC_DEF0, Ordering::SeqCst);
    assert_eq!(
        clint.read_mtime_atomic(Ordering::SeqCst),
        0x1234_5678_9ABC_DEF0
    );

    // 测试多线程安全（概念性测试）
    clint.write_mtime(0);
    for i in 0..1000 {
        clint.write_mtime(i);
        assert_eq!(clint.read_mtime(), i);
    }
}

#[test]
fn test_clint_partial_mtime_write() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 先设置完整 64 位值
    clint.write_mtime(0x1234_5678_9ABC_DEF0);

    // 写入低 32 位
    assert!(clint
        .write_mapped(reg_offset::MTIME, 0x3322_1100, 4)
        .is_ok());

    // 验证只有低 32 位被改变
    let expected = 0x1234_5678_9ABC_DEF0 & !0xFFFF_FFFF | 0x3322_1100;
    assert_eq!(clint.read_mtime(), expected);

    // 写入高 32 位
    assert!(clint
        .write_mapped(reg_offset::MTIME + 4, 0xCCBB_AA00, 4)
        .is_ok());

    // 验证高 32 位被改变
    let expected = (0xCCBB_AA00u64 << 32) | (expected & 0xFFFF_FFFF);
    assert_eq!(clint.read_mtime(), expected);
}

#[test]
fn test_clint_mtimecmp_word_halves() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);
    assert_eq!(
        clint.read_mapped(reg_offset::MTIMECMP_BASE, 4).unwrap(),
        0xFFFF_FFFF
    );
    assert_eq!(
        clint.read_mapped(reg_offset::MTIMECMP_BASE + 4, 4).unwrap(),
        0xFFFF_FFFF
    );
    clint
        .write_mapped(reg_offset::MTIMECMP_BASE, 0x89AB_CDEF, 4)
        .unwrap();
    clint
        .write_mapped(reg_offset::MTIMECMP_BASE + 4, 0x0123_4567, 4)
        .unwrap();
    assert_eq!(clint.read_mtimecmp(0), Some(0x0123_4567_89AB_CDEF));
}

#[test]
fn test_clint_msip_boundary_bits() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 测试 MSIP 只有 bit 0 有效
    clint.write_msip(0, 0xFFFFFFFF);
    assert_eq!(clint.read_msip(0), Some(0x1));

    // 写入各种边界值
    clint.write_msip(0, 0xFFFFFFFE);
    assert_eq!(clint.read_msip(0), Some(0x0));

    clint.write_msip(0, 0x1);
    assert_eq!(clint.read_msip(0), Some(0x1));
}

#[test]
fn test_clint_zero_harts() {
    // 创建 0 个 Hart 的 CLINT
    let clint = Clint::new(0x0200_0000, 0, 10_000_000);
    assert_eq!(clint.num_harts(), 0);

    // 任何 Hart ID 都应该是无效的
    assert_eq!(clint.read_mtimecmp(0), None);
    assert_eq!(clint.read_msip(0), None);
    assert!(!clint.is_timer_interrupt_pending(0));
    assert!(!clint.is_software_interrupt_pending(0));
}
