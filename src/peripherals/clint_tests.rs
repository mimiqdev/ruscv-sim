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
fn test_clint_tlm_read_write() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 测试写入 mtime
    let write_data = vec![0x78, 0x56, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00]; // 0x12345678
    let mut write_trans = TlmGenericPayload::with_data(
        TlmCommand::Write,
        0x0200_0000 + reg_offset::MTIME,
        write_data,
    );
    let mut delay = ScTime::zero();

    assert!(clint.b_transport(&mut write_trans, &mut delay).is_ok());

    // 测试读取 mtime
    let mut read_trans =
        TlmGenericPayload::new(TlmCommand::Read, 0x0200_0000 + reg_offset::MTIME, 4);
    delay = ScTime::zero();

    assert!(clint.b_transport(&mut read_trans, &mut delay).is_ok());

    let read_value = read_trans.data()[0] as u32
        | ((read_trans.data()[1] as u32) << 8)
        | ((read_trans.data()[2] as u32) << 16)
        | ((read_trans.data()[3] as u32) << 24);
    assert_eq!(read_value, 0x12345678);
}

#[test]
fn test_clint_tlm_mtimecmp() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 测试写入 mtimecmp (Hart 1)
    let write_data = vec![0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]; // 0x100
    let mut write_trans = TlmGenericPayload::with_data(
        TlmCommand::Write,
        0x0200_0000 + reg_offset::MTIMECMP_BASE + 8, // Hart 1
        write_data,
    );
    let mut delay = ScTime::zero();

    assert!(clint.b_transport(&mut write_trans, &mut delay).is_ok());
    assert_eq!(clint.read_mtimecmp(1), Some(0x100));
}

#[test]
fn test_clint_address_range() {
    let clint = Clint::new(0x0200_0000, 4, 10_000_000);
    let ranges = clint.get_address_ranges();

    assert_eq!(ranges.len(), 1);
    assert_eq!(ranges[0].start, 0x0200_0000);
    assert_eq!(ranges[0].end, 0x0200_0000 + CLINT_SIZE as u64 - 1);
}

#[test]
fn test_clint_invalid_address() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 访问无效地址
    let mut trans = TlmGenericPayload::new(TlmCommand::Read, 0x0300_0000, 4);
    let mut delay = ScTime::zero();

    assert!(clint.b_transport(&mut trans, &mut delay).is_err());
}

#[test]
fn test_clint_update_mtime() {
    let mut clint = Clint::new(0x0200_0000, 1, 1_000_000); // 1MHz

    // 初始时间
    let start_time = ScTime::from_microseconds(100);
    clint.last_update_time = start_time;

    // 更新 1 毫秒
    let current_time = ScTime::from_milliseconds(1);
    clint.update_mtime(current_time);

    // 1MHz 时钟，实际时间差 = 1ms - 100us = 900us = 900 ticks
    assert_eq!(clint.read_mtime(), 900);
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
fn test_clint_address_out_of_bounds() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 地址刚好在边界内应该成功（CLINT_SIZE = 0xC000）
    let mut trans = TlmGenericPayload::new(
        TlmCommand::Read,
        0x0200_0000 + CLINT_SIZE as u64 - 8, // 读取8字节需要地址在 0xBFF8-0xBFFF
        8,
    );
    let mut delay = ScTime::zero();
    // 读取 mtime 寄存器（边界内）
    assert!(clint.b_transport(&mut trans, &mut delay).is_ok());

    // 地址刚好超出边界应该失败
    let mut trans = TlmGenericPayload::new(TlmCommand::Read, 0x0200_0000 + CLINT_SIZE as u64, 1);
    delay = ScTime::zero();
    assert!(clint.b_transport(&mut trans, &mut delay).is_err());

    // 地址远远超出边界应该失败
    let mut trans = TlmGenericPayload::new(TlmCommand::Read, 0xFFFF_0000, 4);
    delay = ScTime::zero();
    assert!(clint.b_transport(&mut trans, &mut delay).is_err());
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
    clint.write_mtime(u64::MAX - 100);
    clint.write_mtimecmp(0, u64::MAX);

    // 此时 mtime < mtimecmp，无中断
    assert!(!clint.is_timer_interrupt_pending(0));

    // 测试 update_mtime 的 wrapping_add 行为
    clint.last_update_time = ScTime::zero();
    // 模拟大量时间经过，触发 wrapping_add
    let future_time = ScTime::from_seconds(1); // 1秒 = 10,000,000 ticks at 10MHz
    clint.update_mtime(future_time);

    // mtime 应该回绕 (MAX - 100 + 10_000_000) mod 2^64
    let expected = (u64::MAX - 100).wrapping_add(10_000_000);
    assert_eq!(clint.read_mtime(), expected);
}

#[test]
fn test_clint_invalid_data_length() {
    let mut clint = Clint::new(0x0200_0000, 1, 10_000_000);

    // 无效的数据长度应该返回错误
    let mut trans = TlmGenericPayload::new(
        TlmCommand::Read,
        0x0200_0000 + reg_offset::MTIME,
        3, // 既不是 4 也不是 8
    );
    let mut delay = ScTime::zero();

    assert!(clint.b_transport(&mut trans, &mut delay).is_err());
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
    let write_data = vec![0x00, 0x11, 0x22, 0x33];
    let mut write_trans = TlmGenericPayload::with_data(
        TlmCommand::Write,
        0x0200_0000 + reg_offset::MTIME,
        write_data,
    );
    let mut delay = ScTime::zero();
    assert!(clint.b_transport(&mut write_trans, &mut delay).is_ok());

    // 验证只有低 32 位被改变
    let expected = 0x1234_5678_9ABC_DEF0 & !0xFFFF_FFFF | 0x3322_1100;
    assert_eq!(clint.read_mtime(), expected);

    // 写入高 32 位
    let write_data = vec![0x00, 0xAA, 0xBB, 0xCC];
    let mut write_trans = TlmGenericPayload::with_data(
        TlmCommand::Write,
        0x0200_0000 + reg_offset::MTIME + 4,
        write_data,
    );
    delay = ScTime::zero();
    assert!(clint.b_transport(&mut write_trans, &mut delay).is_ok());

    // 验证高 32 位被改变
    let expected = (0xCCBB_AA00u64 << 32) | (expected & 0xFFFF_FFFF);
    assert_eq!(clint.read_mtime(), expected);
}

#[test]
fn test_clint_unaligned_address_access() {
    let mut clint = Clint::new(0x0200_0000, 2, 10_000_000);

    // 未对齐的 MTIMECMP 访问（每个 Hart 8 字节，应该对齐到 8 字节边界）
    // 但我们允许读取任意偏移
    let write_data = vec![0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    let mut write_trans = TlmGenericPayload::with_data(
        TlmCommand::Write,
        0x0200_0000 + reg_offset::MTIMECMP_BASE + 4, // 从第4字节开始
        write_data,
    );
    let mut delay = ScTime::zero();
    assert!(clint.b_transport(&mut write_trans, &mut delay).is_ok());

    // 读取 Hart 0 的 mtimecmp（应该从0开始读8字节）
    let mut read_trans =
        TlmGenericPayload::new(TlmCommand::Read, 0x0200_0000 + reg_offset::MTIMECMP_BASE, 8);
    delay = ScTime::zero();
    assert!(clint.b_transport(&mut read_trans, &mut delay).is_ok());

    // 验证数据（低4字节应该是0，因为我们从偏移4写入了0x100）
    // 实际上这会作为 Hart 0 的高4字节写入
    assert_eq!(clint.read_mtimecmp(0), Some(0x100));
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
