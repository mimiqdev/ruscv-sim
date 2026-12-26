use super::*;

#[test]
fn test_plic_creation() {
    let plic = Plic::new(0x0C00_0000, 64, 8);
    assert_eq!(plic.base_addr(), 0x0C00_0000);
    assert_eq!(plic.num_sources(), 64);
    assert_eq!(plic.num_contexts(), 8);
}

#[test]
fn test_plic_priority() {
    let mut plic = Plic::new(0x0C00_0000, 64, 2);

    // 默认优先级为 0
    assert_eq!(plic.read_priority(1), 0);

    // 设置优先级
    plic.write_priority(1, 5);
    assert_eq!(plic.read_priority(1), 5);

    // 优先级被限制在最大值
    plic.write_priority(2, 100);
    assert_eq!(plic.read_priority(2), MAX_PRIORITY);

    // 中断源 0 保留
    plic.write_priority(0, 5);
    assert_eq!(plic.read_priority(0), 0);
}

#[test]
fn test_plic_pending() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 初始无挂起中断
    assert!(!plic.is_pending(1));

    // 触发中断
    plic.trigger_interrupt(1);
    assert!(plic.is_pending(1));

    // 清除挂起
    plic.clear_pending(1);
    assert!(!plic.is_pending(1));
}

#[test]
fn test_plic_enable() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 初始禁用
    assert_eq!(plic.read_enable(0, 0), 0);

    // 使能中断 1
    plic.write_enable(0, 0, 0x2); // bit 1
    assert_eq!(plic.read_enable(0, 0), 0x2);

    // 中断源 0 始终禁用
    plic.write_enable(0, 0, 0x1);
    assert_eq!(plic.read_enable(0, 0), 0);
}

#[test]
fn test_plic_threshold() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 默认阈值为 0
    assert_eq!(plic.read_threshold(0), 0);

    // 设置阈值
    plic.write_threshold(0, 5);
    assert_eq!(plic.read_threshold(0), 5);
}

#[test]
fn test_plic_claim_complete() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 设置优先级和使能
    plic.write_priority(5, 3);
    plic.write_enable(0, 0, 1 << 5);

    // 触发中断
    plic.trigger_interrupt(5);

    // 声明中断
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 5);

    // 声明后挂起位清除
    assert!(!plic.is_pending(5));

    // 完成中断
    plic.complete_interrupt(0, 5);
    assert_eq!(plic.get_claimed(0), None);
}

#[test]
fn test_plic_priority_arbitration() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 设置不同优先级
    plic.write_priority(1, 1);
    plic.write_priority(2, 3);
    plic.write_priority(3, 2);

    // 使能所有中断
    plic.write_enable(0, 0, 0xFF);

    // 触发多个中断
    plic.trigger_interrupt(1);
    plic.trigger_interrupt(2);
    plic.trigger_interrupt(3);

    // 应该返回最高优先级的中断 (ID=2, priority=3)
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 2);
}

#[test]
fn test_plic_threshold_masking() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 设置中断优先级
    plic.write_priority(1, 3);
    plic.write_enable(0, 0, 1 << 1);

    // 设置阈值高于中断优先级
    plic.write_threshold(0, 5);

    // 触发中断
    plic.trigger_interrupt(1);

    // 由于阈值高于优先级，无法声明中断
    let claimed = plic.find_highest_priority_interrupt(0);
    assert_eq!(claimed, 0);

    // 降低阈值
    plic.write_threshold(0, 2);
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 1);
}

#[test]
fn test_plic_interrupt_request_ordering() {
    let req1 = InterruptRequest { id: 1, priority: 5 };
    let req2 = InterruptRequest { id: 2, priority: 3 };
    let req3 = InterruptRequest { id: 3, priority: 5 }; // 相同优先级，ID 更大

    // 按优先级降序：优先级数值越大，优先级越高
    assert!(req1 > req2); // 优先级 5 > 3，所以 req1 > req2

    // 相同优先级时，ID 小的优先级更高（RISC-V PLIC 规范）
    // ID 1 < ID 3，所以 req1 的优先级高于 req3
    assert!(req1 > req3); // 相同优先级，ID 1 < 3，所以 req1 > req3
}

#[test]
fn test_plic_guest_word_read_write() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 写入优先级
    assert!(!plic.write_guest_word(4, 5));
    assert_eq!(plic.read_priority(1), 5);

    // 读取优先级
    assert_eq!(plic.read_guest_word(4), 5);
}

#[test]
fn test_plic_guest_word_claim() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 配置中断
    plic.write_priority(5, 3);
    plic.write_enable(0, 0, 1 << 5);
    plic.trigger_interrupt(5);

    // Claim 中断
    let irq_id = plic.read_guest_word(reg_offset::THRESHOLD_BASE + 4);
    assert_eq!(irq_id, 5);
}

#[test]
fn test_plic_guest_word_complete() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 模拟已声明的中断
    plic.write_priority(3, 2);
    plic.write_enable(0, 0, 1 << 3);
    plic.trigger_interrupt(3);
    plic.claim_interrupt(0);

    // Complete 中断
    assert!(plic.write_guest_word(reg_offset::THRESHOLD_BASE + 4, 3));
    assert_eq!(plic.get_claimed(0), None);
}

// ==================== 边界测试 ====================

#[test]
fn test_plic_invalid_hart_id() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 无效的 Hart/上下文 ID 应该返回 0 或不操作
    assert_eq!(plic.read_enable(100, 0), 0);
    assert_eq!(plic.read_threshold(100), 0);

    // 写入无效上下文不应该 panic
    plic.write_enable(100, 0, 0xFF);
    plic.write_threshold(100, 5);

    // 声明无效上下文应该返回 0
    assert_eq!(plic.claim_interrupt(100), 0);
}

#[test]
fn test_plic_max_interrupt_sources() {
    // 测试超过最大值的限制
    let plic = Plic::new(0x0C00_0000, 2048, 2);
    // 实际应该被限制为 1024
    assert_eq!(plic.num_sources(), 1024);

    // 测试边界值
    let mut plic = Plic::new(0x0C00_0000, 1024, 2);
    assert_eq!(plic.num_sources(), 1024);

    // 中断源 1023 应该有效
    plic.write_priority(1023, 5);
    assert_eq!(plic.read_priority(1023), 5);

    // 触发边界中断
    plic.trigger_interrupt(1023);
    assert!(plic.is_pending(1023));
}

#[test]
fn test_plic_invalid_irq_id() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 中断源 0 保留（无中断）
    plic.write_priority(0, 5);
    assert_eq!(plic.read_priority(0), 0);

    // 触发无效中断 ID 不应该 panic
    plic.trigger_interrupt(0); // 0 被保留
    plic.trigger_interrupt(1000); // 超出范围
    plic.trigger_interrupt(u32::MAX); // 极大值

    // 清除无效中断 ID 不应该 panic
    plic.clear_pending(0);
    plic.clear_pending(1000);

    // 读取无效中断 ID 应该返回 0/false
    assert_eq!(plic.read_priority(1000), 0);
    assert!(!plic.is_pending(1000));
}

#[test]
fn test_plic_priority_boundary() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 设置超过最大值的优先级应该被截断
    plic.write_priority(1, u32::MAX);
    assert_eq!(plic.read_priority(1), MAX_PRIORITY);

    // 设置最大有效优先级
    plic.write_priority(2, MAX_PRIORITY);
    assert_eq!(plic.read_priority(2), MAX_PRIORITY);

    // 优先级为 0 应该被屏蔽
    plic.write_priority(3, 0);
    plic.write_enable(0, 0, 1 << 3);
    plic.write_threshold(0, 0); // 阈值为 0
    plic.trigger_interrupt(3);
    // 优先级等于阈值，应该被屏蔽
    let claimed = plic.find_highest_priority_interrupt(0);
    assert_eq!(claimed, 0);
}

#[test]
fn test_plic_threshold_boundary() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 设置超过最大值的阈值应该被截断
    plic.write_threshold(0, u32::MAX);
    assert_eq!(plic.read_threshold(0), MAX_PRIORITY);

    // 设置最大阈值
    plic.write_priority(1, MAX_PRIORITY);
    plic.write_enable(0, 0, 1 << 1);
    plic.write_threshold(0, MAX_PRIORITY);

    plic.trigger_interrupt(1);
    // 优先级等于阈值，应该被屏蔽
    let claimed = plic.find_highest_priority_interrupt(0);
    assert_eq!(claimed, 0);

    // 降低阈值后应该能声明
    plic.write_threshold(0, MAX_PRIORITY - 1);
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 1);
}

#[test]
fn test_plic_enable_boundary() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 写入超过 32 个 word 的使能寄存器应该被忽略
    plic.write_enable(0, 100, 0xFFFFFFFF);
    // 正常读取应该返回 0
    assert_eq!(plic.read_enable(0, 100), 0);

    // 中断源 0 始终禁用（写操作会被屏蔽）
    plic.write_enable(0, 0, 0xFFFFFFFF);
    assert_eq!(plic.read_enable(0, 0), 0xFFFFFFFE); // bit 0 被清零

    // 使能所有位
    plic.write_enable(0, 0, 0xFFFFFFFE);
    assert_eq!(plic.read_enable(0, 0), 0xFFFFFFFE);
}

#[test]
fn test_plic_enable_masks_unimplemented_sources() {
    let mut one = Plic::new(0x0C00_0000, 1, 1);
    one.write_enable(0, 0, u32::MAX);
    one.write_enable(0, 1, u32::MAX);
    assert_eq!(one.read_enable(0, 0), 0);
    assert_eq!(one.read_enable(0, 1), 0);

    let mut exact = Plic::new(0x0C00_0000, 32, 1);
    for word in 0..32 {
        exact.write_enable(0, word, u32::MAX);
    }
    assert_eq!(exact.read_enable(0, 0), 0xFFFF_FFFE);
    for word in 1..32 {
        assert_eq!(exact.read_enable(0, word), 0, "word {word}");
    }

    let mut partial = Plic::new(0x0C00_0000, 33, 1);
    for word in 0..32 {
        partial.write_enable(0, word, u32::MAX);
    }
    assert_eq!(partial.read_enable(0, 0), 0xFFFF_FFFE);
    assert_eq!(partial.read_enable(0, 1), 0x1);
    for word in 2..32 {
        assert_eq!(partial.read_enable(0, word), 0, "word {word}");
    }
    // Even if backing storage has unimplemented bits set, read_enable masks them.
    partial.contexts[0].enabled[1] = u32::MAX;
    assert_eq!(partial.read_enable(0, 1), 0x1);

    let mut forty = Plic::new(0x0C00_0000, 40, 1);
    forty.write_enable(0, 1, u32::MAX);
    forty.write_enable(0, 2, u32::MAX);
    assert_eq!(forty.read_enable(0, 1), 0xFF);
    assert_eq!(forty.read_enable(0, 2), 0);

    let mut full = Plic::new(0x0C00_0000, 1024, 1);
    full.write_enable(0, 0, u32::MAX);
    full.write_enable(0, 31, u32::MAX);
    full.write_enable(0, 32, u32::MAX);
    assert_eq!(full.read_enable(0, 0), 0xFFFF_FFFE);
    assert_eq!(full.read_enable(0, 31), u32::MAX);
    assert_eq!(full.read_enable(0, 32), 0);
}

#[test]
fn test_plic_complete_invalid_irq() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 完成一个未声明的中断应该被允许（无 panic）
    plic.complete_interrupt(0, 5);

    // 在无效上下文中完成中断
    plic.complete_interrupt(100, 5);
}

#[test]
fn test_plic_claim_clears_pending() {
    let mut plic = Plic::new(0x0C00_0000, 32, 2);

    // 配置中断
    plic.write_priority(5, 3);
    plic.write_enable(0, 0, 1 << 5);
    plic.trigger_interrupt(5);

    // 声明前是挂起状态
    assert!(plic.is_pending(5));

    // 声明中断
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 5);

    // 声明后挂起状态清除
    assert!(!plic.is_pending(5));

    // 再次声明应该返回 0
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 0);
}

#[test]
fn test_plic_zero_sources_contexts() {
    // 0 个中断源应该被调整为至少 1 个
    let plic = Plic::new(0x0C00_0000, 0, 0);
    assert_eq!(plic.num_sources(), 1); // 最小值为 1
    assert_eq!(plic.num_contexts(), 1); // 最小值为 1
}

#[test]
fn test_plic_context_boundary() {
    let mut plic = Plic::new(0x0C00_0000, 32, 4);

    // 配置所有上下文
    for ctx in 0..4 {
        plic.write_threshold(ctx, ctx); // 不同阈值
        plic.write_enable(ctx, 0, 1 << 1);
    }

    // 验证每个上下文配置
    for ctx in 0..4 {
        assert_eq!(plic.read_threshold(ctx), ctx);
        assert_eq!(plic.read_enable(ctx, 0), 1 << 1);
    }

    // 触发中断
    plic.write_priority(1, 5);
    plic.trigger_interrupt(1);

    // 上下文 0 (threshold=0) 应该能声明
    let claimed = plic.claim_interrupt(0);
    assert_eq!(claimed, 1);

    // 重新触发
    plic.trigger_interrupt(1);

    // 上下文 3 (threshold=3) 应该也能声明（优先级 5 > 阈值 3）
    let claimed = plic.claim_interrupt(3);
    assert_eq!(claimed, 1);
}

/// The word-wise scan must pick the same source as a scan of every ID in
/// order: highest priority above the floor, smallest ID on a tie.
#[test]
fn test_plic_scan_matches_per_source_reference() {
    // xorshift64: fixed seed, so a failure reproduces.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for num_sources in [1u32, 2, 31, 32, 33, 64, 100, 1023, 1024] {
        for round in 0..64 {
            let mut plic = Plic::new(0x0C00_0000, num_sources, 1);
            // Alternate sparse and dense pending/enable patterns.
            let sparse = round % 2 == 0;
            for irq in 0..num_sources {
                plic.write_priority(irq, (next() % 8) as u32);
                if next() % if sparse { 40 } else { 2 } == 0 {
                    plic.trigger_interrupt(irq);
                }
            }
            for word in 0..32 {
                plic.write_enable(0, word, next() as u32);
            }
            // Out-of-range and source-0 pending bits must never be selected.
            if let Some(last) = plic.pending.last_mut() {
                if num_sources % 32 != 0 {
                    *last |= u32::MAX << (num_sources % 32);
                }
            }
            plic.pending[0] |= 1;
            plic.contexts[0].enabled[0] |= 1;
            let threshold = (next() % 8) as u32;
            plic.write_threshold(0, threshold);

            let reference = |floor: u32| {
                let (mut best, mut best_priority) = (0, floor);
                for irq in 1..num_sources {
                    let priority = plic.read_priority(irq);
                    if plic.is_pending(irq)
                        && plic.contexts[0].is_enabled(irq)
                        && priority > best_priority
                    {
                        (best, best_priority) = (irq, priority);
                    }
                }
                best
            };
            let label = format!("sources {num_sources} round {round} threshold {threshold}");
            assert_eq!(
                plic.find_highest_priority_interrupt(0),
                reference(threshold),
                "{label}"
            );
            assert_eq!(plic.highest_enabled_pending(0), reference(0), "{label}");
        }
    }
}
