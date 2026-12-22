# Milestone 9 golden fixtures (M10-A2)

Produced by a release build of `58c2def` in a separate `git archive` checkout
(`cargo build --release --offline`), using the RISC-V GNU toolchain assembler
and the repository linker script for `tests/bare-metal-riscv-test/rv64i/add.S`
and a one-instruction `j _start` loop source.

- `checkpoint.bin`:
  `ruscv-sim run loop.elf --max-cycles 200 --checkpoint-out checkpoint.bin --checkpoint-at-vtime 10`
- `replay.jsonl`:
  `ruscv-sim run add.elf --max-cycles 100000 --record-inputs replay.jsonl`

Repeated runs of the same old binary produced byte-identical files
(`checkpoint.bin` SHA-256
`278ecd03617de685c4b5ec464f46b4149478a37da6c3fba9c59a09eaf8076bcd`,
`replay.jsonl` SHA-256
`222c79caf563b94c9df19bc63c10aa68fcbd37fc8a895734b82e8f324fd9c6ee`).
`tests/m10a2_golden.rs` re-runs the AIA-off build with the same commands,
compares the bytes, and restores `checkpoint.bin`.
