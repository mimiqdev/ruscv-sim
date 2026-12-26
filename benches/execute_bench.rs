//! Execute benchmark suite
//!
//! Measures instruction execution latency for various RISC-V operations

#![allow(clippy::unusual_byte_groupings)]

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};
use ruscv_sim::core::CoreState;
use ruscv_sim::decode::InstructionDecoder;
use ruscv_sim::execute::Executor;
use ruscv_sim::memory::SimpleMemory;

fn reset_core_state(state: &mut CoreState) {
    state.regs[1] = 100;
    state.regs[2] = 200;
    state.regs[3] = 300;
    state.regs[4] = 0x1000;
    state.pc = 0;
}

fn bench_single_ops(c: &mut Criterion, group_name: &str, ops: &[(&str, u32)]) {
    let decoder = InstructionDecoder::new();
    let mut executor = Executor::new();
    let mut mem = SimpleMemory::new(8192);
    let mut state = CoreState::default();

    let mut group = c.benchmark_group(group_name);
    for &(name, raw) in ops {
        let decoded = decoder.decode(raw).unwrap();
        group.bench_function(name, |b| {
            b.iter(|| {
                reset_core_state(&mut state);
                executor
                    .execute(black_box(&decoded), &mut state, &mut mem)
                    .unwrap();
            })
        });
    }
    group.finish();
}

fn execute_arithmetic_ops(c: &mut Criterion) {
    bench_single_ops(
        c,
        "execute_arithmetic",
        &[
            ("ADD", 0b0000000_00010_00001_000_00101_0110011u32), // ADD x5, x1, x2
            ("SUB", 0b0100000_00001_00010_000_00101_0110011u32), // SUB x5, x2, x1
            ("SLL", 0b0000000_00010_00001_001_00101_0110011u32), // SLL x5, x1, x2
        ],
    );
}

fn execute_immediate_ops(c: &mut Criterion) {
    bench_single_ops(
        c,
        "execute_immediate",
        &[
            ("ADDI", 0b000000101010_00001_000_00101_0010011u32), // ADDI x5, x1, 42
            ("SLTI", 0b000010010110_00001_010_00101_0010011u32), // SLTI x5, x1, 150
            ("XORI", 0b000011111111_00001_100_00101_0010011u32), // XORI x5, x1, 0xFF
        ],
    );
}

fn execute_instruction_mix(c: &mut Criterion) {
    let decoder = InstructionDecoder::new();
    let mut executor = Executor::new();
    let mut mem = SimpleMemory::new(8192);
    let mut state = CoreState::default();

    let instructions = [
        0b0000000_00010_00001_000_00101_0110011u32, // ADD
        0b000000101010_00001_000_00101_0010011u32,  // ADDI
        0b0100000_00001_00010_000_00101_0110011u32, // SUB
        0b000011111111_00001_100_00101_0010011u32,  // XORI
        0b0000000_00010_00001_001_00101_0110011u32, // SLL
    ];

    let decoded: Vec<_> = instructions
        .iter()
        .map(|&inst| decoder.decode(inst).unwrap())
        .collect();

    c.bench_function("execute_mixed_sequence", |b| {
        b.iter(|| {
            reset_core_state(&mut state);
            for inst in &decoded {
                executor
                    .execute(black_box(inst), &mut state, &mut mem)
                    .unwrap();
            }
        })
    });
}

fn execute_cpi_simulation(c: &mut Criterion) {
    let decoder = InstructionDecoder::new();
    let mut executor = Executor::new();
    let mut mem = SimpleMemory::new(8192);
    let mut state = CoreState::default();

    let mut group = c.benchmark_group("cpi_simulation");
    group.sample_size(50);

    for inst_count in [100, 1000].iter() {
        let mut instructions = Vec::with_capacity(*inst_count);
        for i in 0..*inst_count {
            let inst = match i % 8 {
                0 => 0b0000000_00010_00001_000_00101_0110011u32, // ADD (25%)
                1 | 2 => 0b000000101010_00001_000_00101_0010011u32, // ADDI (25%)
                3 => 0b0100000_00001_00010_000_00101_0110011u32, // SUB (12.5%)
                4 => 0b000011111111_00001_100_00101_0010011u32,  // XORI (12.5%)
                5 => 0b0000000_00010_00001_001_00101_0110011u32, // SLL (12.5%)
                6 => 0b0000000_00010_00001_111_00101_0110011u32, // AND (12.5%)
                _ => 0b0000000_00010_00001_110_00101_0110011u32, // OR (12.5%)
            };
            instructions.push(inst);
        }

        let decoded: Vec<_> = instructions
            .iter()
            .map(|&inst| decoder.decode(inst).unwrap())
            .collect();

        group.bench_with_input(
            BenchmarkId::new("instructions", inst_count),
            inst_count,
            |b, _| {
                b.iter(|| {
                    reset_core_state(&mut state);
                    for inst in &decoded {
                        executor
                            .execute(black_box(inst), &mut state, &mut mem)
                            .unwrap();
                    }
                })
            },
        );
    }

    group.finish();
}

criterion_group!(
    benches,
    execute_arithmetic_ops,
    execute_immediate_ops,
    execute_instruction_mix,
    execute_cpi_simulation
);
criterion_main!(benches);
